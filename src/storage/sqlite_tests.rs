//! Unit tests for SQLite storage adapter and migration logic.

use super::sqlite::{SqliteStorage, PLAINTEXT_CLEANUP_MARKER};
use super::{DatabaseEngine, StorageError, StorageRepository, StoredAccount};
use crate::gateway::modules::PersonalManifest;
use std::fs;
use std::path::PathBuf;

#[test]
fn test_sqlite_storage_lifecycle_and_migration() {
    let temp_dir = std::env::temp_dir().join(format!("test_sqlite_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&temp_dir).unwrap();

    // 1. Create a legacy accounts.json file
    let legacy_accounts = temp_dir.join("accounts.json");
    fs::write(
        &legacy_accounts,
        r#"{"accounts": [{"id": "acc_1", "provider": "openrouter", "key": "sk-or-v1-test", "label": "Dev"}]}"#,
    )
    .unwrap();

    // 2. Open SQLite storage
    let storage =
        SqliteStorage::open(DatabaseEngine::Sqlite(PathBuf::from(":memory:")), &temp_dir).unwrap();

    // 3. Test settings roundtrip
    storage
        .set_setting("gateway_config", r#"{"listen_port": 8080}"#)
        .unwrap();
    let cfg = storage.get_setting("gateway_config").unwrap();
    assert_eq!(cfg.as_deref(), Some(r#"{"listen_port": 8080}"#));

    // 4. Test module storage
    let manifest = PersonalManifest {
        id: "my-tool".into(),
        name: "My Tool".into(),
        short_name: None,
        version: "1.0.0".into(),
        namespace: "/custom/tool".into(),
        entrypoint: "/bin/echo".into(),
        protocol: "stdio-stream".into(),
        capabilities: vec!["chat".into()],
        icon: None,
        config_schema: None,
        permissions: vec![],
        group: None,
        source: None,
        tools: None,
        doc_url: None,
        doc_content: None,
        database: None,
        preserve_paths: Vec::new(),
    };
    storage.save_module(&manifest).unwrap();
    let modules = storage.get_modules().unwrap();
    assert_eq!(modules.len(), 1);
    assert_eq!(modules[0].id, "my-tool");

    // 5. Test module removal
    storage.remove_module("my-tool").unwrap();
    assert!(storage.get_modules().unwrap().is_empty());

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_sqlite_account_credential_encryption_and_decryption() {
    let temp_dir = std::env::temp_dir().join(format!("test_sqlite_enc_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&temp_dir).unwrap();

    let master_key = "test-master-encryption-key-999".to_string();
    let storage = SqliteStorage::open_with_key(
        DatabaseEngine::Sqlite(PathBuf::from(":memory:")),
        &temp_dir,
        master_key,
    )
    .unwrap();

    let acc = StoredAccount {
        id: "acc_enc_1".into(),
        provider: "openrouter".into(),
        key: "sk-or-v1-my-secret-credential".into(),
        label: Some("Encrypted Account".into()),
        is_active: true,
    };

    storage.save_accounts(&[acc]).unwrap();

    // Verify stored in DB as enc:v1:
    {
        let conn = storage.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT key FROM accounts WHERE id = 'acc_enc_1'")
            .unwrap();
        let raw_key: String = stmt.query_row([], |row| row.get(0)).unwrap();
        assert!(raw_key.starts_with("enc:v1:"));
        assert!(!raw_key.contains("sk-or-v1-my-secret-credential"));
    }

    // Verify decrypted in memory via get_accounts()
    let retrieved = storage.get_accounts().unwrap();
    assert_eq!(retrieved.len(), 1);
    assert_eq!(retrieved[0].key, "sk-or-v1-my-secret-credential");

    // Verify legacy unencrypted row compatibility
    {
        let conn = storage.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO accounts (id, provider, key, label, is_active)
             VALUES ('legacy_acc', 'jev', 'sk-jev-legacy-plain', 'Legacy Plain', 1)",
            [],
        )
        .unwrap();
    }

    let all_accs = storage.get_accounts().unwrap();
    assert_eq!(all_accs.len(), 2);
    let legacy = all_accs.iter().find(|a| a.id == "legacy_acc").unwrap();
    assert_eq!(legacy.key, "sk-jev-legacy-plain");

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_sqlite_module_enabled_status_lifecycle() {
    let temp_dir = std::env::temp_dir().join(format!("test_sqlite_mod_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&temp_dir).unwrap();

    let storage =
        SqliteStorage::open(DatabaseEngine::Sqlite(PathBuf::from(":memory:")), &temp_dir).unwrap();

    let manifest = PersonalManifest {
        id: "video-generator".into(),
        name: "Video Generator".into(),
        short_name: None,
        version: "1.0.0".into(),
        namespace: "/custom/video".into(),
        entrypoint: "/bin/video".into(),
        protocol: "stdio-stream".into(),
        capabilities: vec!["video".into()],
        icon: None,
        config_schema: None,
        permissions: vec![],
        group: None,
        source: None,
        tools: None,
        doc_url: None,
        doc_content: None,
        database: None,
        preserve_paths: Vec::new(),
    };

    // 1. Save module with status false (disabled)
    storage.save_module_with_status(&manifest, false).unwrap();

    let stored = storage.get_stored_modules().unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].manifest.id, "video-generator");
    assert!(!stored[0].enabled);

    // 2. Toggle module to true (enabled)
    storage.set_module_enabled("video-generator", true).unwrap();
    let stored_after_enable = storage.get_stored_modules().unwrap();
    assert_eq!(stored_after_enable.len(), 1);
    assert!(stored_after_enable[0].enabled);

    // 3. Toggle back to false (disabled)
    storage
        .set_module_enabled("video-generator", false)
        .unwrap();
    let stored_after_disable = storage.get_stored_modules().unwrap();
    assert!(!stored_after_disable[0].enabled);

    // 4. Update manifest using save_module (conflict update); verify disabled status is preserved!
    let mut updated_manifest = manifest.clone();
    updated_manifest.name = "Video Generator Pro".into();
    storage.save_module(&updated_manifest).unwrap();

    let stored_after_update = storage.get_stored_modules().unwrap();
    assert_eq!(stored_after_update[0].manifest.name, "Video Generator Pro");
    assert!(
        !stored_after_update[0].enabled,
        "save_module must preserve existing enabled=false flag on conflict update"
    );

    // 5. Toggle non-existent module returns NotFound
    let res = storage.set_module_enabled("non-existent-module", true);
    assert!(matches!(res, Err(StorageError::NotFound(_))));

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_sqlite_legacy_modules_migration_from_gateway_config() {
    let temp_dir = std::env::temp_dir().join(format!("test_sqlite_mig_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&temp_dir).unwrap();

    let config_content = r#"{
        "personal_modules": [
            {
                "id": "migrated-mod-1",
                "name": "Migrated Module 1",
                "version": "1.0.0",
                "namespace": "/custom/migrated1",
                "entrypoint": "python3 main.py",
                "protocol": "stdio-stream",
                "capabilities": ["chat"]
            },
            {
                "id": "migrated-mod-2",
                "name": "Migrated Module 2",
                "version": "2.0.0",
                "namespace": "/custom/migrated2",
                "entrypoint": "python3 main2.py",
                "protocol": "stdio-stream",
                "capabilities": ["tools"]
            }
        ],
        "enabled_modules": {
            "migrated-mod-1": true,
            "migrated-mod-2": false
        }
    }"#;
    fs::write(temp_dir.join("gateway_config.json"), config_content).unwrap();

    let storage =
        SqliteStorage::open(DatabaseEngine::Sqlite(PathBuf::from(":memory:")), &temp_dir).unwrap();

    let stored = storage.get_stored_modules().unwrap();
    assert_eq!(stored.len(), 2);

    let m1 = stored
        .iter()
        .find(|m| m.manifest.id == "migrated-mod-1")
        .expect("migrated-mod-1 should exist");
    assert!(m1.enabled);
    assert_eq!(m1.manifest.namespace, "/custom/migrated1");

    let m2 = stored
        .iter()
        .find(|m| m.manifest.id == "migrated-mod-2")
        .expect("migrated-mod-2 should exist");
    assert!(!m2.enabled);
    assert_eq!(m2.manifest.namespace, "/custom/migrated2");

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_startup_reencrypts_legacy_plaintext_credentials() {
    let temp_dir = std::env::temp_dir().join(format!("test_sqlite_reenc_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&temp_dir).unwrap();

    let master_key = "startup-reencryption-key-123".to_string();
    let storage = SqliteStorage::open_with_key(
        DatabaseEngine::Sqlite(PathBuf::from(":memory:")),
        &temp_dir,
        master_key,
    )
    .unwrap();

    {
        let conn = storage.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO accounts (id, provider, key, label, is_active)
             VALUES ('legacy_one', 'openrouter', 'sk-legacy-plain-one', 'Legacy One', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts (id, provider, key, label, is_active)
             VALUES ('legacy_empty', 'openrouter', '', 'Legacy Empty', 1)",
            [],
        )
        .unwrap();
    }

    assert_eq!(
        storage.encrypt_plaintext_credentials().unwrap(),
        1,
        "only non-empty plaintext credentials are migrated"
    );

    {
        let conn = storage.conn.lock().unwrap();
        let raw_key: String = conn
            .query_row(
                "SELECT key FROM accounts WHERE id = 'legacy_one'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(super::crypto::is_protected_secret(&raw_key));
        let empty_key: String = conn
            .query_row(
                "SELECT key FROM accounts WHERE id = 'legacy_empty'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(empty_key.is_empty());
    }

    let accounts = storage.get_accounts().unwrap();
    let migrated = accounts
        .iter()
        .find(|account| account.id == "legacy_one")
        .expect("migrated account must remain readable");
    assert_eq!(migrated.key, "sk-legacy-plain-one");

    assert_eq!(
        storage.encrypt_plaintext_credentials().unwrap(),
        0,
        "migration is idempotent"
    );

    let _ = fs::remove_dir_all(&temp_dir);
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

#[test]
fn test_startup_migration_scrubs_plaintext_from_disk() {
    let temp_dir = std::env::temp_dir().join(format!("test_sqlite_scrub_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&temp_dir).unwrap();
    let db_path = temp_dir.join("gateway.db");
    let secret = "sk-file-legacy-plaintext-42";

    {
        let legacy = SqliteStorage::open_with_key(
            DatabaseEngine::Sqlite(db_path.clone()),
            &temp_dir,
            String::new(),
        )
        .unwrap();
        legacy
            .save_accounts(&[StoredAccount {
                id: "file_legacy".into(),
                provider: "openrouter".into(),
                key: secret.into(),
                label: Some("Legacy File".into()),
                is_active: true,
            }])
            .unwrap();
    }

    let storage = SqliteStorage::open_with_key(
        DatabaseEngine::Sqlite(db_path.clone()),
        &temp_dir,
        "disk-scrub-master-key-77".to_string(),
    )
    .unwrap();

    let database_bytes = fs::read(&db_path).unwrap();
    assert!(
        !contains_subslice(&database_bytes, secret.as_bytes()),
        "plaintext credential must not remain in the database file"
    );
    let wal_path = temp_dir.join("gateway.db-wal");
    if wal_path.exists() {
        let wal_bytes = fs::read(&wal_path).unwrap();
        assert!(
            !contains_subslice(&wal_bytes, secret.as_bytes()),
            "plaintext credential must not remain in the WAL file"
        );
    }

    let accounts = storage.get_accounts().unwrap();
    let migrated = accounts
        .iter()
        .find(|account| account.id == "file_legacy")
        .expect("migrated account must remain readable");
    assert_eq!(migrated.key, secret);

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_pending_cleanup_marker_resumes_scrub_without_new_rows() {
    let temp_dir =
        std::env::temp_dir().join(format!("test_sqlite_marker_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&temp_dir).unwrap();
    let db_path = temp_dir.join("gateway.db");

    {
        let legacy = SqliteStorage::open_with_key(
            DatabaseEngine::Sqlite(db_path.clone()),
            &temp_dir,
            String::new(),
        )
        .unwrap();
        legacy
            .save_accounts(&[StoredAccount {
                id: "marker_acc".into(),
                provider: "openrouter".into(),
                key: "sk-marker-secret".into(),
                label: None,
                is_active: true,
            }])
            .unwrap();
    }

    let storage = SqliteStorage::open_with_key(
        DatabaseEngine::Sqlite(db_path.clone()),
        &temp_dir,
        "marker-master-key-99".to_string(),
    )
    .unwrap();

    // Simulate a crash after the rows were encrypted but before the scrub ran.
    storage.set_setting(PLAINTEXT_CLEANUP_MARKER, "1").unwrap();
    assert_eq!(
        storage.encrypt_plaintext_credentials().unwrap(),
        0,
        "no row needs re-encryption"
    );
    assert_eq!(
        storage.get_setting(PLAINTEXT_CLEANUP_MARKER).unwrap(),
        None,
        "the pending marker must be cleared after a completed scrub"
    );
    let accounts = storage.get_accounts().unwrap();
    let account = accounts
        .iter()
        .find(|account| account.id == "marker_acc")
        .expect("account must remain readable");
    assert_eq!(account.key, "sk-marker-secret");

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_blocked_checkpoint_keeps_cleanup_pending() {
    let temp_dir =
        std::env::temp_dir().join(format!("test_sqlite_blocked_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&temp_dir).unwrap();
    let db_path = temp_dir.join("gateway.db");

    {
        let legacy = SqliteStorage::open_with_key(
            DatabaseEngine::Sqlite(db_path.clone()),
            &temp_dir,
            String::new(),
        )
        .unwrap();
        legacy
            .save_accounts(&[StoredAccount {
                id: "blocked_acc".into(),
                provider: "openrouter".into(),
                key: "sk-blocked-secret".into(),
                label: None,
                is_active: true,
            }])
            .unwrap();
    }

    let reader = rusqlite::Connection::open(&db_path).unwrap();
    reader
        .execute_batch("BEGIN; SELECT COUNT(*) FROM accounts;")
        .unwrap();

    let open_result = SqliteStorage::open_with_key(
        DatabaseEngine::Sqlite(db_path.clone()),
        &temp_dir,
        "blocked-master-key-55".to_string(),
    );
    assert!(
        open_result.is_err(),
        "startup must not succeed while the plaintext scrub is blocked"
    );
    drop(reader);

    let storage = SqliteStorage::open_with_key(
        DatabaseEngine::Sqlite(db_path.clone()),
        &temp_dir,
        "blocked-master-key-55".to_string(),
    )
    .unwrap();
    assert_eq!(
        storage.get_setting(PLAINTEXT_CLEANUP_MARKER).unwrap(),
        None,
        "the resumed startup clears the marker after the scrub completes"
    );
    let accounts = storage.get_accounts().unwrap();
    let account = accounts
        .iter()
        .find(|account| account.id == "blocked_acc")
        .expect("account must remain readable");
    assert_eq!(account.key, "sk-blocked-secret");

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_module_tables_create_upsert_query_delete_and_manifest_provisioning() {
    use crate::gateway::modules::{ModuleDatabaseSchema, ModuleTableColumn, ModuleTableDefinition};

    let temp_dir = std::env::temp_dir().join(format!("test_mod_tables_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&temp_dir).unwrap();
    let db_path = temp_dir.join("gateway.db");
    let storage = SqliteStorage::open(DatabaseEngine::Sqlite(db_path), &temp_dir).unwrap();

    // 1. Declarative module.json database provisioning via save_module
    let manifest = PersonalManifest {
        id: "proxy-guard".into(),
        name: "Proxy Guard".into(),
        short_name: None,
        version: "1.20.0".into(),
        namespace: "/custom/proxy-guard".into(),
        entrypoint: "run.sh".into(),
        protocol: "stdio-stream".into(),
        capabilities: vec!["traffic_optimization".into()],
        icon: None,
        config_schema: None,
        permissions: vec![],
        group: None,
        source: None,
        tools: None,
        doc_url: None,
        doc_content: None,
        database: Some(ModuleDatabaseSchema {
            tables: vec![ModuleTableDefinition {
                name: "metrics".into(),
                columns: vec![
                    ModuleTableColumn {
                        name: "id".into(),
                        col_type: "TEXT".into(),
                        primary_key: true,
                        not_null: true,
                    },
                    ModuleTableColumn {
                        name: "total_requests".into(),
                        col_type: "INTEGER".into(),
                        primary_key: false,
                        not_null: false,
                    },
                    ModuleTableColumn {
                        name: "payload_json".into(),
                        col_type: "TEXT".into(),
                        primary_key: false,
                        not_null: true,
                    },
                ],
            }],
        }),
        preserve_paths: Vec::new(),
    };
    storage.save_module(&manifest).unwrap();

    let tables = storage.list_module_tables(Some("proxy-guard")).unwrap();
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0].physical_table, "mod_proxy_guard__metrics");
    assert_eq!(tables[0].row_count, 0);

    // 2. Save & update data via upsert_module_row + query_module_rows
    storage
        .upsert_module_row(
            "proxy-guard",
            "metrics",
            &serde_json::json!({
                "id": "current",
                "total_requests": 42,
                "payload_json": "{\"blocked\":30}"
            }),
        )
        .unwrap();
    storage
        .upsert_module_row(
            "proxy-guard",
            "metrics",
            &serde_json::json!({
                "id": "current",
                "total_requests": 99,
                "payload_json": "{\"blocked\":75}"
            }),
        )
        .unwrap();

    let rows = storage
        .query_module_rows("proxy-guard", "metrics", 10)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["total_requests"], 99);

    // 3. Reject invalid SQL identifier / injection attempts fail-closed
    let bad_tbl = ModuleTableDefinition {
        name: "users; DROP TABLE modules;--".into(),
        columns: vec![],
    };
    assert!(storage
        .ensure_module_table("proxy-guard", &bad_tbl)
        .is_err());
    assert!(storage
        .upsert_module_row(
            "proxy-guard",
            "metrics",
            &serde_json::json!({ "id": "x", "nonexistent_col": 1 }),
        )
        .is_err());

    // 4. Delete row cleanly
    let deleted = storage
        .delete_module_rows("proxy-guard", "metrics", Some("id"), Some("current"))
        .unwrap();
    assert_eq!(deleted, 1);
    assert!(storage
        .query_module_rows("proxy-guard", "metrics", 10)
        .unwrap()
        .is_empty());

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_sqlite_wal_reader_pool_reads_concurrently_while_writer_locked() {
    let temp_dir = std::env::temp_dir().join(format!("test_sqlite_wal_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&temp_dir).unwrap();
    let db_file = temp_dir.join("gateway.db");

    let storage = SqliteStorage::open(DatabaseEngine::Sqlite(db_file), &temp_dir).unwrap();
    storage
        .set_setting("wal_probe_key", "wal_probe_value")
        .unwrap();

    // Hold the primary writer connection mutex to prove reads use the WAL reader pool
    // instead of serializing behind the writer lock.
    let _writer_guard = storage.conn.lock().unwrap();
    for _ in 0..8 {
        assert_eq!(
            storage.get_setting("wal_probe_key").unwrap().as_deref(),
            Some("wal_probe_value")
        );
    }
    drop(_writer_guard);

    let _ = fs::remove_dir_all(&temp_dir);
}
