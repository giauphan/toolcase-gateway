//! SQLite adapter implementing the `StorageRepository` port.

use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use super::module_tables::{
    delete_module_rows_conn, ensure_module_table_conn, init_module_tables_schema,
    list_module_tables_conn, provision_declared_tables_conn, query_module_rows_conn,
    upsert_module_row_conn, ModuleTableInfo,
};
use super::{DatabaseEngine, StorageError, StorageRepository, StoredAccount, StoredModule};
use crate::gateway::modules::{ModuleTableDefinition, PersonalManifest};

impl From<rusqlite::Error> for StorageError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Database(err.to_string())
    }
}

/// Settings key recording that the plaintext-credential scrub is still owed.
pub(crate) const PLAINTEXT_CLEANUP_MARKER: &str = "storage_plaintext_cleanup_pending";

/// Number of read-only WAL connections opened for file-backed SQLite databases.
const WAL_READER_POOL_SIZE: usize = 4;

#[cfg(unix)]
fn enforce_sqlite_file_permissions(db_path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let path_str = db_path.to_string_lossy();
    if path_str.is_empty() || path_str == ":memory:" {
        return;
    }
    if let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    for suffix in ["", "-wal", "-shm"] {
        let candidate = if suffix.is_empty() {
            db_path.to_path_buf()
        } else {
            PathBuf::from(format!("{}{suffix}", db_path.display()))
        };
        if candidate.exists() {
            let _ = fs::set_permissions(&candidate, fs::Permissions::from_mode(0o600));
        }
    }
}

#[cfg(not(unix))]
fn enforce_sqlite_file_permissions(_db_path: &Path) {}

/// Embedded SQLite storage implementation.
pub struct SqliteStorage {
    pub(crate) conn: Mutex<Connection>,
    readers: Vec<Mutex<Connection>>,
    next_reader: AtomicUsize,
    db_path: PathBuf,
    encryption_key: String,
}

impl SqliteStorage {
    /// Opens or creates an embedded SQLite database, initializing schema and migrating legacy files.
    pub fn open(engine: DatabaseEngine, state_dir: &Path) -> Result<Self, StorageError> {
        let key = std::env::var("GW_ENCRYPTION_KEY").unwrap_or_default();
        Self::open_with_key(engine, state_dir, key)
    }

    /// Opens or creates an embedded SQLite database with an explicit master encryption key.
    pub fn open_with_key(
        engine: DatabaseEngine,
        state_dir: &Path,
        encryption_key: String,
    ) -> Result<Self, StorageError> {
        let db_path = match engine {
            DatabaseEngine::Sqlite(path) => {
                if path.to_string_lossy() == ":memory:" {
                    path
                } else {
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    path
                }
            }
            other => {
                return Err(StorageError::UnsupportedEngine(format!(
                    "Cannot initialize embedded SQLite with non-sqlite engine: {other:?}"
                )))
            }
        };

        let conn = if db_path.to_string_lossy() == ":memory:" {
            Connection::open_in_memory()?
        } else {
            Connection::open(&db_path)?
        };

        // Enable WAL mode, busy_timeout, and foreign keys for durability and concurrent performance
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA cache_size = -16000;
             PRAGMA temp_store = MEMORY;",
        )?;
        enforce_sqlite_file_permissions(&db_path);

        let mut storage = Self {
            conn: Mutex::new(conn),
            readers: Vec::new(),
            next_reader: AtomicUsize::new(0),
            db_path,
            encryption_key,
        };

        storage.init_schema()?;
        storage.migrate_legacy_json_files(state_dir)?;
        storage.encrypt_plaintext_credentials()?;
        storage.init_wal_readers();
        enforce_sqlite_file_permissions(&storage.db_path);

        Ok(storage)
    }

    /// Opens a pool of read-only WAL connections for file-backed databases so
    /// concurrent reads never block behind active writers.
    fn init_wal_readers(&mut self) {
        let path_str = self.db_path.to_string_lossy();
        if path_str.is_empty() || path_str == ":memory:" {
            return;
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut readers = Vec::with_capacity(WAL_READER_POOL_SIZE);
        for _ in 0..WAL_READER_POOL_SIZE {
            match Connection::open_with_flags(&self.db_path, flags) {
                Ok(reader) => {
                    if let Err(err) = reader.execute_batch(
                        "PRAGMA busy_timeout = 5000;
                         PRAGMA query_only = ON;
                         PRAGMA cache_size = -8000;
                         PRAGMA temp_store = MEMORY;",
                    ) {
                        eprintln!("warning: failed to configure SQLite WAL reader pragma: {err}");
                    }
                    readers.push(Mutex::new(reader));
                }
                Err(err) => {
                    eprintln!("warning: failed to open SQLite WAL reader connection: {err}");
                    break;
                }
            }
        }
        self.readers = readers;
    }

    /// Acquires a round-robin read-only WAL connection, falling back to the primary
    /// connection for `:memory:` databases or if no readers were opened.
    fn read_conn(&self) -> Result<MutexGuard<'_, Connection>, StorageError> {
        if self.readers.is_empty() {
            return self
                .conn
                .lock()
                .map_err(|e| StorageError::Database(e.to_string()));
        }
        let idx = self.next_reader.fetch_add(1, Ordering::Relaxed) % self.readers.len();
        self.readers[idx]
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))
    }

    /// Initializes tables and indexes if they do not exist.
    fn init_schema(&self) -> Result<(), StorageError> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
            );

            CREATE TABLE IF NOT EXISTS accounts (
                id TEXT PRIMARY KEY,
                provider TEXT NOT NULL,
                key TEXT NOT NULL,
                label TEXT,
                is_active INTEGER NOT NULL DEFAULT 1,
                updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
            );

            CREATE TABLE IF NOT EXISTS modules (
                id TEXT PRIMARY KEY,
                namespace TEXT NOT NULL UNIQUE,
                name TEXT NOT NULL,
                manifest_json TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
            );

            CREATE TABLE IF NOT EXISTS uninstalled_modules (
                id TEXT PRIMARY KEY,
                uninstalled_at DATETIME DEFAULT CURRENT_TIMESTAMP
            );

            CREATE INDEX IF NOT EXISTS idx_accounts_provider ON accounts(provider);
            CREATE INDEX IF NOT EXISTS idx_modules_namespace ON modules(namespace);",
        )?;
        init_module_tables_schema(&conn)?;
        Ok(())
    }

    /// Automatically migrates accounts, modules, and settings from legacy JSON files into SQLite on first run.
    fn migrate_legacy_json_files(&self, state_dir: &Path) -> Result<(), StorageError> {
        super::migration::migrate_legacy_json_files(self, state_dir)
    }

    /// Encrypts credentials that older builds stored as plaintext.
    pub fn encrypt_plaintext_credentials(&self) -> Result<usize, StorageError> {
        if self.encryption_key.trim().is_empty() {
            return Ok(0);
        }

        let cleanup_pending = self.get_setting(PLAINTEXT_CLEANUP_MARKER)?.as_deref() == Some("1");

        let mut conn = self
            .conn
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pending = {
            let mut stmt = tx.prepare("SELECT id, key FROM accounts")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        let mut migrated = 0usize;
        for (id, stored) in pending {
            if stored.is_empty() || super::crypto::is_protected_secret(&stored) {
                continue;
            }
            let protected = super::crypto::protect_secret(&stored, &self.encryption_key);
            if protected == stored {
                continue;
            }
            tx.execute(
                "UPDATE accounts SET key = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
                params![protected, id],
            )?;
            migrated += 1;
        }
        if migrated > 0 {
            tx.execute(
                "INSERT INTO settings (key, value, updated_at)
                 VALUES (?1, '1', CURRENT_TIMESTAMP)
                 ON CONFLICT(key) DO UPDATE SET value = '1', updated_at = CURRENT_TIMESTAMP",
                params![PLAINTEXT_CLEANUP_MARKER],
            )?;
        }
        tx.commit()?;

        if migrated > 0 || cleanup_pending {
            Self::scrub_plaintext_pages(&conn)?;
            conn.execute(
                "DELETE FROM settings WHERE key = ?1",
                params![PLAINTEXT_CLEANUP_MARKER],
            )?;
            enforce_sqlite_file_permissions(&self.db_path);
        }
        Ok(migrated)
    }

    fn scrub_plaintext_pages(conn: &Connection) -> Result<(), StorageError> {
        Self::checkpoint_truncate(conn)?;
        conn.execute_batch("VACUUM;")?;
        Self::checkpoint_truncate(conn)
    }

    fn checkpoint_truncate(conn: &Connection) -> Result<(), StorageError> {
        for attempt in 0..5 {
            let busy = {
                let mut stmt = conn.prepare("PRAGMA wal_checkpoint(TRUNCATE)")?;
                stmt.query_row([], |row| row.get::<_, i64>(0))?
            };
            if busy == 0 {
                return Ok(());
            }
            if attempt < 4 {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        Err(StorageError::Database(
            "wal_checkpoint(TRUNCATE) was blocked; plaintext cleanup remains pending".to_string(),
        ))
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }
}

impl StorageRepository for SqliteStorage {
    fn get_setting(&self, key: &str) -> Result<Option<String>, StorageError> {
        let conn = self.read_conn()?;
        let mut stmt = conn.prepare("SELECT value FROM settings WHERE key = ?1")?;
        let mut rows = stmt.query(params![key])?;
        if let Some(row) = rows.next()? {
            let val: String = row.get(0)?;
            Ok(Some(val))
        } else {
            Ok(None)
        }
    }

    fn set_setting(&self, key: &str, value: &str) -> Result<(), StorageError> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))?;
        let durable = key.starts_with("ui_auth_");
        if durable {
            conn.execute_batch("PRAGMA synchronous = FULL;")?;
        }
        let write_res = conn
            .execute(
                "INSERT INTO settings (key, value, updated_at) VALUES (?1, ?2, CURRENT_TIMESTAMP)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = CURRENT_TIMESTAMP",
                params![key, value],
            )
            .map(|_| ())
            .map_err(StorageError::from);
        if durable {
            if let Err(err) = conn.execute_batch("PRAGMA synchronous = NORMAL;") {
                eprintln!("warning: failed to restore SQLite synchronous=NORMAL: {err}");
            }
        }
        write_res
    }

    fn set_settings_atomic(&self, entries: &[(&str, &str)]) -> Result<(), StorageError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))?;
        conn.execute_batch("PRAGMA synchronous = FULL;")?;
        let commit_res = (|| -> Result<(), StorageError> {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for (key, value) in entries {
                tx.execute(
                    "INSERT INTO settings (key, value, updated_at) VALUES (?1, ?2, CURRENT_TIMESTAMP)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = CURRENT_TIMESTAMP",
                    params![key, value],
                )?;
            }
            tx.commit()?;
            Ok(())
        })();
        if let Err(err) = conn.execute_batch("PRAGMA synchronous = NORMAL;") {
            eprintln!("warning: failed to restore SQLite synchronous=NORMAL: {err}");
        }
        commit_res
    }

    fn get_accounts(&self) -> Result<Vec<StoredAccount>, StorageError> {
        let conn = self.read_conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, provider, key, label, is_active FROM accounts ORDER BY updated_at ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let is_active_int: i32 = row.get(4)?;
            let raw_key: String = row.get(2)?;
            let decrypted_key =
                crate::storage::crypto::unprotect_secret(&raw_key, &self.encryption_key);
            Ok(StoredAccount {
                id: row.get(0)?,
                provider: row.get(1)?,
                key: decrypted_key,
                label: row.get(3)?,
                is_active: is_active_int != 0,
            })
        })?;

        let mut list = Vec::new();
        for r in rows {
            list.push(r?);
        }
        Ok(list)
    }

    fn save_accounts(&self, accounts: &[StoredAccount]) -> Result<(), StorageError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM accounts", [])?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO accounts (id, provider, key, label, is_active, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, CURRENT_TIMESTAMP)",
            )?;
            for acc in accounts {
                let stored_key =
                    crate::storage::crypto::protect_secret(&acc.key, &self.encryption_key);
                stmt.execute(params![
                    acc.id,
                    acc.provider,
                    stored_key,
                    acc.label,
                    if acc.is_active { 1 } else { 0 }
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn save_accounts_for_provider(
        &self,
        provider: &str,
        accounts: &[StoredAccount],
    ) -> Result<(), StorageError> {
        if let Some(mismatched) = accounts
            .iter()
            .find(|acc| !acc.provider.is_empty() && acc.provider != provider)
        {
            return Err(StorageError::Database(format!(
                "account '{}' has provider '{}' which does not match requested provider '{provider}'",
                mismatched.id, mismatched.provider
            )));
        }
        let mut conn = self
            .conn
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM accounts WHERE provider = ?1",
            params![provider],
        )?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO accounts (id, provider, key, label, is_active, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, CURRENT_TIMESTAMP)",
            )?;
            for acc in accounts {
                let stored_key =
                    crate::storage::crypto::protect_secret(&acc.key, &self.encryption_key);
                stmt.execute(params![
                    acc.id,
                    provider,
                    stored_key,
                    acc.label,
                    if acc.is_active { 1 } else { 0 }
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn get_stored_modules(&self) -> Result<Vec<StoredModule>, StorageError> {
        let conn = self.read_conn()?;
        let mut stmt =
            conn.prepare("SELECT manifest_json, enabled FROM modules ORDER BY id ASC")?;
        let rows = stmt.query_map([], |row| {
            let json_str: String = row.get(0)?;
            let enabled_int: i32 = row.get(1)?;
            Ok((json_str, enabled_int != 0))
        })?;

        let mut list = Vec::new();
        for r in rows {
            let (json_str, enabled) = r?;
            if let Ok(manifest) = serde_json::from_str::<PersonalManifest>(&json_str) {
                list.push(StoredModule { manifest, enabled });
            }
        }
        Ok(list)
    }

    fn save_module(&self, manifest: &PersonalManifest) -> Result<(), StorageError> {
        let json_str = serde_json::to_string(manifest)?;
        let conn = self
            .conn
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))?;
        conn.execute(
            "INSERT INTO modules (id, namespace, name, manifest_json, enabled, updated_at)
             VALUES (?1, ?2, ?3, ?4, 1, CURRENT_TIMESTAMP)
             ON CONFLICT(id) DO UPDATE SET
                namespace = excluded.namespace,
                name = excluded.name,
                manifest_json = excluded.manifest_json,
                updated_at = CURRENT_TIMESTAMP",
            params![manifest.id, manifest.namespace, manifest.name, json_str],
        )?;
        let _ = conn.execute(
            "DELETE FROM uninstalled_modules WHERE id = ?1",
            params![manifest.id],
        );
        provision_declared_tables_conn(&conn, manifest)?;
        Ok(())
    }

    fn save_module_with_status(
        &self,
        manifest: &PersonalManifest,
        enabled: bool,
    ) -> Result<(), StorageError> {
        let json_str = serde_json::to_string(manifest)?;
        let conn = self
            .conn
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))?;
        conn.execute(
            "INSERT INTO modules (id, namespace, name, manifest_json, enabled, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, CURRENT_TIMESTAMP)
             ON CONFLICT(id) DO UPDATE SET
                namespace = excluded.namespace,
                name = excluded.name,
                manifest_json = excluded.manifest_json,
                enabled = excluded.enabled,
                updated_at = CURRENT_TIMESTAMP",
            params![
                manifest.id,
                manifest.namespace,
                manifest.name,
                json_str,
                if enabled { 1 } else { 0 }
            ],
        )?;
        let _ = conn.execute(
            "DELETE FROM uninstalled_modules WHERE id = ?1",
            params![manifest.id],
        );
        provision_declared_tables_conn(&conn, manifest)?;
        Ok(())
    }

    fn set_module_enabled(&self, id: &str, enabled: bool) -> Result<(), StorageError> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))?;
        let affected = conn.execute(
            "UPDATE modules SET enabled = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
            params![if enabled { 1 } else { 0 }, id],
        )?;
        if affected == 0 {
            Err(StorageError::NotFound(id.to_string()))
        } else {
            Ok(())
        }
    }

    fn remove_module(&self, id: &str) -> Result<(), StorageError> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))?;
        let _ = conn.execute(
            "INSERT OR REPLACE INTO uninstalled_modules (id) VALUES (?1)",
            params![id],
        );
        let affected = conn.execute("DELETE FROM modules WHERE id = ?1", params![id])?;
        if affected == 0 {
            Err(StorageError::NotFound(id.to_string()))
        } else {
            Ok(())
        }
    }

    fn get_uninstalled_modules(&self) -> Result<Vec<String>, StorageError> {
        let conn = self.read_conn()?;
        let mut stmt = conn.prepare("SELECT id FROM uninstalled_modules")?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    fn clear_module_uninstalled(&self, id: &str) -> Result<(), StorageError> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))?;
        let _ = conn.execute("DELETE FROM uninstalled_modules WHERE id = ?1", params![id]);
        Ok(())
    }

    fn ensure_module_table(
        &self,
        module_id: &str,
        table: &ModuleTableDefinition,
    ) -> Result<String, StorageError> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))?;
        ensure_module_table_conn(&conn, module_id, table)
    }

    fn list_module_tables(
        &self,
        module_id: Option<&str>,
    ) -> Result<Vec<ModuleTableInfo>, StorageError> {
        let conn = self.read_conn()?;
        list_module_tables_conn(&conn, module_id)
    }

    fn upsert_module_row(
        &self,
        module_id: &str,
        table_name: &str,
        row: &serde_json::Value,
    ) -> Result<(), StorageError> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))?;
        upsert_module_row_conn(&conn, module_id, table_name, row)
    }

    fn query_module_rows(
        &self,
        module_id: &str,
        table_name: &str,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>, StorageError> {
        let conn = self.read_conn()?;
        query_module_rows_conn(&conn, module_id, table_name, limit)
    }

    fn delete_module_rows(
        &self,
        module_id: &str,
        table_name: &str,
        key_col: Option<&str>,
        key_val: Option<&str>,
    ) -> Result<usize, StorageError> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))?;
        delete_module_rows_conn(&conn, module_id, table_name, key_col, key_val)
    }

    fn sqlite_db_path(&self) -> Option<PathBuf> {
        let s = self.db_path.to_string_lossy();
        if s == ":memory:" || s.is_empty() {
            None
        } else {
            Some(self.db_path.clone())
        }
    }
}

#[cfg(test)]
mod perm_tests {
    #[cfg(unix)]
    #[test]
    fn sqlite_open_enforces_0600_on_db_and_wal_sidecars() {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("gw_sqlite_perm_{}", uuid::Uuid::new_v4()));
        let db_file = dir.join("gateway.db");
        let storage = SqliteStorage::open_with_key(
            DatabaseEngine::Sqlite(db_file.clone()),
            &dir,
            "test-master-key".to_string(),
        )
        .expect("open sqlite storage");
        storage.set_setting("k", "v").expect("write setting");
        enforce_sqlite_file_permissions(&db_file);

        let mode = fs::metadata(&db_file)
            .expect("db meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let wal = PathBuf::from(format!("{}-wal", db_file.display()));
        if wal.exists() {
            let wal_mode = fs::metadata(&wal).expect("wal meta").permissions().mode() & 0o777;
            assert_eq!(wal_mode, 0o600);
        }
        drop(storage);
        let _ = fs::remove_dir_all(&dir);
    }
}
