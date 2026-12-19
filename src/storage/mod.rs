//! Clean Architecture Storage Repository Port & Pluggable Database Abstraction.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

pub mod crypto;
mod db_migration;
pub mod migration;
pub mod module_tables;
pub mod sqlite;
#[cfg(test)]
mod sqlite_tests;

pub(crate) use db_migration::resolve_database_engine;
pub use migration::migrate_legacy_json_files;
pub use module_tables::{physical_module_table_name, ModuleTableInfo};
pub use sqlite::SqliteStorage;

/// Domain error occurring during storage repository operations.
#[derive(Debug)]
pub enum StorageError {
    Database(String),
    NotFound(String),
    Serialization(String),
    Io(std::io::Error),
    UnsupportedEngine(String),
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Database(msg) => write!(f, "Storage database error: {msg}"),
            Self::NotFound(key) => write!(f, "Storage record not found: {key}"),
            Self::Serialization(msg) => write!(f, "Storage serialization error: {msg}"),
            Self::Io(e) => write!(f, "Storage I/O error: {e}"),
            Self::UnsupportedEngine(e) => write!(f, "Unsupported database engine: {e}"),
        }
    }
}

impl std::error::Error for StorageError {}

impl From<serde_json::Error> for StorageError {
    fn from(err: serde_json::Error) -> Self {
        Self::Serialization(err.to_string())
    }
}

impl From<std::io::Error> for StorageError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// Pluggable database engine configuration.
#[derive(Clone, PartialEq, Eq)]
pub enum DatabaseEngine {
    /// Local zero-configuration embedded SQLite database.
    Sqlite(PathBuf),
    /// PostgreSQL connection URL string for enterprise deployments.
    Postgres(String),
    /// MySQL connection URL string for enterprise deployments.
    Mysql(String),
}

impl std::fmt::Debug for DatabaseEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sqlite(path) => f.debug_tuple("Sqlite").field(path).finish(),
            Self::Postgres(_) => write!(f, "Postgres([REDACTED])"),
            Self::Mysql(_) => write!(f, "Mysql([REDACTED])"),
        }
    }
}

fn normalize_relative_db_path(raw: &str) -> PathBuf {
    let mut parts: Vec<&str> = raw
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.first() == Some(&".gw_state") {
        parts.remove(0);
    }
    parts.into_iter().collect()
}

/// Parses a database connection URL or falls back to local SQLite in `state_dir`.
pub fn parse_database_url(
    url: Option<&str>,
    state_dir: &Path,
) -> Result<DatabaseEngine, StorageError> {
    match url {
        Some(u) if u.starts_with("sqlite://") || u.starts_with("sqlite:") => {
            let path_part = u
                .strip_prefix("sqlite://")
                .or_else(|| u.strip_prefix("sqlite:"))
                .unwrap_or(u);
            let path = if path_part.is_empty() || path_part == ":memory:" {
                PathBuf::from(":memory:")
            } else {
                let p = PathBuf::from(path_part);
                if p.is_absolute() {
                    p
                } else {
                    state_dir.join(normalize_relative_db_path(path_part))
                }
            };
            Ok(DatabaseEngine::Sqlite(path))
        }
        Some(u) if u.starts_with("postgres://") || u.starts_with("postgresql://") => {
            Ok(DatabaseEngine::Postgres(u.to_string()))
        }
        Some(u) if u.starts_with("mysql://") => Ok(DatabaseEngine::Mysql(u.to_string())),
        Some(other) if !other.trim().is_empty() => {
            let scheme = other
                .split("://")
                .next()
                .unwrap_or("")
                .chars()
                .take(32)
                .collect::<String>();
            Err(StorageError::UnsupportedEngine(format!(
                "Scheme '{scheme}' not recognized. Supported: sqlite://, postgres://, mysql://"
            )))
        }
        _ => {
            let default_sqlite_path = state_dir.join("gateway.db");
            Ok(DatabaseEngine::Sqlite(default_sqlite_path))
        }
    }
}

/// Generic account record stored in the repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAccount {
    pub id: String,
    pub provider: String,
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub is_active: bool,
}

/// Installed personal module record stored in repository, including its enabled/disabled status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredModule {
    pub manifest: crate::gateway::modules::PersonalManifest,
    pub enabled: bool,
}

/// Outward Port declaring abstract repository persistence operations.
/// Domain services interact solely with this trait, decoupling all database engines.
pub trait StorageRepository: Send + Sync {
    /// Gets a generic configuration or state string by key.
    fn get_setting(&self, key: &str) -> Result<Option<String>, StorageError>;

    /// Sets or updates a generic configuration or state string by key.
    fn set_setting(&self, key: &str, value: &str) -> Result<(), StorageError>;

    /// Atomically persists multiple settings in a single storage transaction.
    fn set_settings_atomic(&self, _entries: &[(&str, &str)]) -> Result<(), StorageError> {
        Err(StorageError::UnsupportedEngine(
            "Atomic multi-setting transactions are not supported by this storage backend".into(),
        ))
    }

    /// Retrieves all persisted accounts.
    fn get_accounts(&self) -> Result<Vec<StoredAccount>, StorageError>;

    /// Saves or updates the account collection atomically.
    fn save_accounts(&self, accounts: &[StoredAccount]) -> Result<(), StorageError>;

    /// Retrieves persisted accounts scoped to a single provider.
    fn get_accounts_by_provider(&self, provider: &str) -> Result<Vec<StoredAccount>, StorageError> {
        Ok(self
            .get_accounts()?
            .into_iter()
            .filter(|a| a.provider == provider)
            .collect())
    }

    /// Atomically replaces persisted accounts scoped to a single provider without touching other providers.
    fn save_accounts_for_provider(
        &self,
        provider: &str,
        accounts: &[StoredAccount],
    ) -> Result<(), StorageError>;

    /// Retrieves all installed personal module manifests with their enabled/disabled status.
    fn get_stored_modules(&self) -> Result<Vec<StoredModule>, StorageError>;

    /// Retrieves all installed personal module manifests.
    fn get_modules(&self) -> Result<Vec<crate::gateway::modules::PersonalManifest>, StorageError> {
        self.get_stored_modules()
            .map(|mods| mods.into_iter().map(|m| m.manifest).collect())
    }

    /// Persists or updates a personal module manifest. Preserves existing enabled status on update.
    fn save_module(
        &self,
        manifest: &crate::gateway::modules::PersonalManifest,
    ) -> Result<(), StorageError>;

    /// Persists or updates a personal module manifest with an explicit enabled status.
    fn save_module_with_status(
        &self,
        manifest: &crate::gateway::modules::PersonalManifest,
        enabled: bool,
    ) -> Result<(), StorageError>;

    /// Updates the enabled/disabled status of an installed personal module by id.
    fn set_module_enabled(&self, id: &str, enabled: bool) -> Result<(), StorageError>;

    /// Removes an installed personal module by id.
    fn remove_module(&self, id: &str) -> Result<(), StorageError>;

    /// Returns all module IDs marked as explicitly uninstalled.
    fn get_uninstalled_modules(&self) -> Result<Vec<String>, StorageError> {
        Ok(Vec::new())
    }

    /// Clears the uninstalled tombstone when explicitly reinstalled.
    fn clear_module_uninstalled(&self, _id: &str) -> Result<(), StorageError> {
        Ok(())
    }

    /// Creates or registers a module-scoped table inside `gateway.db`.
    fn ensure_module_table(
        &self,
        _module_id: &str,
        _table: &crate::gateway::modules::ModuleTableDefinition,
    ) -> Result<String, StorageError> {
        Err(StorageError::UnsupportedEngine(
            "Module tables are not supported by this storage backend".into(),
        ))
    }

    /// Lists module-scoped tables registered in `gateway.db`.
    fn list_module_tables(
        &self,
        _module_id: Option<&str>,
    ) -> Result<Vec<ModuleTableInfo>, StorageError> {
        Ok(Vec::new())
    }

    /// Inserts or updates a JSON row inside a module-scoped table in `gateway.db`.
    fn upsert_module_row(
        &self,
        _module_id: &str,
        _table_name: &str,
        _row: &serde_json::Value,
    ) -> Result<(), StorageError> {
        Err(StorageError::UnsupportedEngine(
            "Module tables are not supported by this storage backend".into(),
        ))
    }

    /// Queries rows from a module-scoped table in `gateway.db`.
    fn query_module_rows(
        &self,
        _module_id: &str,
        _table_name: &str,
        _limit: usize,
    ) -> Result<Vec<serde_json::Value>, StorageError> {
        Ok(Vec::new())
    }

    /// Deletes matching rows (or clears table if key is None) from a module-scoped table.
    fn delete_module_rows(
        &self,
        _module_id: &str,
        _table_name: &str,
        _key_col: Option<&str>,
        _key_val: Option<&str>,
    ) -> Result<usize, StorageError> {
        Ok(0)
    }

    /// Returns the filesystem path of the SQLite `gateway.db` if backed by an on-disk SQLite file.
    fn sqlite_db_path(&self) -> Option<PathBuf> {
        None
    }
}

#[derive(Default)]
struct InMemoryState {
    settings: HashMap<String, String>,
    accounts: Vec<StoredAccount>,
    modules: Vec<StoredModule>,
    uninstalled_modules: HashSet<String>,
}

/// Pure-Rust zero-panic in-memory fallback implementing [`StorageRepository`]
/// if both on-disk and `:memory:` SQLite initialization fail under extreme OS/FD exhaustion.
#[derive(Default)]
pub struct InMemoryFallbackStorage {
    state: RwLock<InMemoryState>,
}

impl InMemoryFallbackStorage {
    pub fn new() -> Self {
        Self::default()
    }
}

impl StorageRepository for InMemoryFallbackStorage {
    fn get_setting(&self, key: &str) -> Result<Option<String>, StorageError> {
        let guard = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard.settings.get(key).cloned())
    }

    fn set_setting(&self, key: &str, value: &str) -> Result<(), StorageError> {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.settings.insert(key.to_string(), value.to_string());
        Ok(())
    }

    fn set_settings_atomic(&self, entries: &[(&str, &str)]) -> Result<(), StorageError> {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (key, val) in entries {
            guard
                .settings
                .insert((*key).to_string(), (*val).to_string());
        }
        Ok(())
    }

    fn get_accounts(&self) -> Result<Vec<StoredAccount>, StorageError> {
        let guard = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard.accounts.clone())
    }

    fn save_accounts(&self, accounts: &[StoredAccount]) -> Result<(), StorageError> {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.accounts = accounts.to_vec();
        Ok(())
    }

    fn save_accounts_for_provider(
        &self,
        provider: &str,
        accounts: &[StoredAccount],
    ) -> Result<(), StorageError> {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.accounts.retain(|acc| acc.provider != provider);
        guard.accounts.extend(accounts.iter().cloned());
        Ok(())
    }

    fn get_stored_modules(&self) -> Result<Vec<StoredModule>, StorageError> {
        let guard = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard.modules.clone())
    }

    fn save_module(
        &self,
        manifest: &crate::gateway::modules::PersonalManifest,
    ) -> Result<(), StorageError> {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.uninstalled_modules.remove(&manifest.id);
        if let Some(existing) = guard
            .modules
            .iter_mut()
            .find(|m| m.manifest.id == manifest.id)
        {
            existing.manifest = manifest.clone();
        } else {
            guard.modules.push(StoredModule {
                manifest: manifest.clone(),
                enabled: true,
            });
        }
        Ok(())
    }

    fn save_module_with_status(
        &self,
        manifest: &crate::gateway::modules::PersonalManifest,
        enabled: bool,
    ) -> Result<(), StorageError> {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.uninstalled_modules.remove(&manifest.id);
        if let Some(existing) = guard
            .modules
            .iter_mut()
            .find(|m| m.manifest.id == manifest.id)
        {
            existing.manifest = manifest.clone();
            existing.enabled = enabled;
        } else {
            guard.modules.push(StoredModule {
                manifest: manifest.clone(),
                enabled,
            });
        }
        Ok(())
    }

    fn set_module_enabled(&self, id: &str, enabled: bool) -> Result<(), StorageError> {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = guard.modules.iter_mut().find(|m| m.manifest.id == id) {
            existing.enabled = enabled;
            Ok(())
        } else {
            Err(StorageError::NotFound(id.to_string()))
        }
    }

    fn remove_module(&self, id: &str) -> Result<(), StorageError> {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.modules.retain(|m| m.manifest.id != id);
        guard.uninstalled_modules.insert(id.to_string());
        Ok(())
    }

    fn get_uninstalled_modules(&self) -> Result<Vec<String>, StorageError> {
        let guard = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out: Vec<String> = guard.uninstalled_modules.iter().cloned().collect();
        out.sort();
        Ok(out)
    }

    fn clear_module_uninstalled(&self, id: &str) -> Result<(), StorageError> {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.uninstalled_modules.remove(id);
        Ok(())
    }
}

/// Atomically writes content to a temporary file in the target directory and renames it into place
/// with 0o600 (owner-only read/write) permissions.
pub fn write_atomic_0600(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    if !parent.exists() {
        std::fs::create_dir_all(parent).ok();
    }
    let tmp = parent.join(format!(
        ".{}~tmp",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    std::fs::write(&tmp, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}
