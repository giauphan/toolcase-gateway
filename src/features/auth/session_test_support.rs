//! Shared fault-injecting storage fakes for UI auth session unit tests.

use super::{StorageRepository, SETTING_UI_REVOKED_SESSIONS, SETTING_UI_SESSIONS};
use crate::storage::{DatabaseEngine, SqliteStorage, StorageError};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

pub(super) struct FlakyStorage {
    pub(super) inner: SqliteStorage,
    pub(super) fail_sessions_read: AtomicBool,
    pub(super) fail_sessions_write: AtomicBool,
    pub(super) fail_revoked_write: AtomicBool,
    pub(super) sessions_write_attempts: AtomicUsize,
}

impl StorageRepository for FlakyStorage {
    fn get_setting(&self, key: &str) -> Result<Option<String>, StorageError> {
        if key == SETTING_UI_SESSIONS && self.fail_sessions_read.load(Ordering::SeqCst) {
            return Err(StorageError::Database("read i/o error".into()));
        }
        self.inner.get_setting(key)
    }
    fn set_setting(&self, key: &str, value: &str) -> Result<(), StorageError> {
        if key == SETTING_UI_SESSIONS {
            self.sessions_write_attempts.fetch_add(1, Ordering::SeqCst);
            if self.fail_sessions_write.load(Ordering::SeqCst) {
                return Err(StorageError::Database("disk full".into()));
            }
        }
        if key == SETTING_UI_REVOKED_SESSIONS && self.fail_revoked_write.load(Ordering::SeqCst) {
            return Err(StorageError::Database("ledger disk full".into()));
        }
        self.inner.set_setting(key, value)
    }
    fn set_settings_atomic(&self, entries: &[(&str, &str)]) -> Result<(), StorageError> {
        for (key, _) in entries {
            if *key == SETTING_UI_SESSIONS {
                self.sessions_write_attempts.fetch_add(1, Ordering::SeqCst);
                if self.fail_sessions_write.load(Ordering::SeqCst) {
                    return Err(StorageError::Database("disk full".into()));
                }
            }
            if *key == SETTING_UI_REVOKED_SESSIONS && self.fail_revoked_write.load(Ordering::SeqCst)
            {
                return Err(StorageError::Database("ledger disk full".into()));
            }
        }
        self.inner.set_settings_atomic(entries)
    }
    fn get_accounts(&self) -> Result<Vec<crate::storage::StoredAccount>, StorageError> {
        self.inner.get_accounts()
    }
    fn save_accounts(
        &self,
        accounts: &[crate::storage::StoredAccount],
    ) -> Result<(), StorageError> {
        self.inner.save_accounts(accounts)
    }
    fn save_accounts_for_provider(
        &self,
        provider: &str,
        accounts: &[crate::storage::StoredAccount],
    ) -> Result<(), StorageError> {
        self.inner.save_accounts_for_provider(provider, accounts)
    }
    fn get_stored_modules(&self) -> Result<Vec<crate::storage::StoredModule>, StorageError> {
        self.inner.get_stored_modules()
    }
    fn save_module(
        &self,
        manifest: &crate::gateway::modules::PersonalManifest,
    ) -> Result<(), StorageError> {
        self.inner.save_module(manifest)
    }
    fn save_module_with_status(
        &self,
        manifest: &crate::gateway::modules::PersonalManifest,
        enabled: bool,
    ) -> Result<(), StorageError> {
        self.inner.save_module_with_status(manifest, enabled)
    }
    fn set_module_enabled(&self, id: &str, enabled: bool) -> Result<(), StorageError> {
        self.inner.set_module_enabled(id, enabled)
    }
    fn remove_module(&self, id: &str) -> Result<(), StorageError> {
        self.inner.remove_module(id)
    }
}

pub(super) fn new_flaky_storage() -> Arc<FlakyStorage> {
    let inner = SqliteStorage::open(
        DatabaseEngine::Sqlite(PathBuf::from(":memory:")),
        PathBuf::from(".").as_path(),
    )
    .unwrap();
    Arc::new(FlakyStorage {
        inner,
        fail_sessions_read: AtomicBool::new(false),
        fail_sessions_write: AtomicBool::new(false),
        fail_revoked_write: AtomicBool::new(false),
        sessions_write_attempts: AtomicUsize::new(0),
    })
}
