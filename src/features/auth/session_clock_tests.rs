//! Wall-clock rollback, delayed-commit, and capacity-eviction regression tests for UI sessions.

use super::test_support::new_flaky_storage;
use super::{
    RevokeOutcome, SessionCreateError, StorageRepository, UiAuthState, UiSession,
    MAX_ACTIVE_SESSIONS, SETTING_UI_SESSIONS,
};
use crate::storage::{DatabaseEngine, SqliteStorage, StorageError};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

struct DelayedCommitStorage {
    inner: SqliteStorage,
    unix_clock: Arc<AtomicU64>,
    advance_on_next_sessions_write: AtomicU64,
}

impl StorageRepository for DelayedCommitStorage {
    fn get_setting(&self, key: &str) -> Result<Option<String>, StorageError> {
        self.inner.get_setting(key)
    }
    fn set_setting(&self, key: &str, value: &str) -> Result<(), StorageError> {
        self.inner.set_setting(key, value)?;
        if key == SETTING_UI_SESSIONS {
            let delta = self
                .advance_on_next_sessions_write
                .swap(0, Ordering::SeqCst);
            if delta > 0 {
                self.unix_clock.fetch_add(delta, Ordering::SeqCst);
            }
        }
        Ok(())
    }
    fn set_settings_atomic(&self, entries: &[(&str, &str)]) -> Result<(), StorageError> {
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

#[test]
fn delayed_session_commit_at_capacity_distinguishes_committed_expired_and_eviction() {
    let inner = SqliteStorage::open(
        DatabaseEngine::Sqlite(PathBuf::from(":memory:")),
        PathBuf::from(".").as_path(),
    )
    .unwrap();
    let t0: u64 = 1_700_000_000;
    let mut initial_sessions = HashMap::with_capacity(MAX_ACTIVE_SESSIONS);
    for idx in 0..MAX_ACTIVE_SESSIONS {
        initial_sessions.insert(
            format!("sess_hash_{idx}"),
            UiSession {
                username: format!("user_{idx}"),
                created_at: t0 - 1000 + idx as u64,
                expires_at: t0 + 7200,
                revoked: false,
            },
        );
    }
    inner
        .set_setting(
            SETTING_UI_SESSIONS,
            &serde_json::to_string(&initial_sessions).unwrap(),
        )
        .unwrap();

    let clock_secs = Arc::new(AtomicU64::new(t0));
    let storage = Arc::new(DelayedCommitStorage {
        inner,
        unix_clock: Arc::clone(&clock_secs),
        advance_on_next_sessions_write: AtomicU64::new(120),
    });
    let unix_ref = Arc::clone(&clock_secs);
    let auth = UiAuthState::new_with_clocks(
        storage.clone(),
        Arc::new(Instant::now),
        Arc::new(move || unix_ref.load(Ordering::SeqCst)),
    );

    // Delayed commit exceeds ttl=60s: write committed (evicting oldest session), result must be CommittedExpired.
    let err = auth
        .create_session_for_version("late_user", 60, 0)
        .expect_err("delayed commit past expiry must return CommittedExpired");
    assert_eq!(
        err,
        SessionCreateError::CommittedExpired {
            evicted_session: true
        }
    );

    let raw_persisted = storage
        .get_setting(SETTING_UI_SESSIONS)
        .unwrap()
        .expect("persisted session snapshot");
    let persisted: HashMap<String, UiSession> = serde_json::from_str(&raw_persisted).unwrap();
    assert!(
        !persisted.contains_key("sess_hash_0"),
        "oldest active session must have been evicted by the committed snapshot"
    );
    for idx in 1..MAX_ACTIVE_SESSIONS {
        assert!(
            persisted.contains_key(&format!("sess_hash_{idx}")),
            "remaining active session sess_hash_{idx} must be preserved"
        );
    }
    // The committed-but-unissued (expired) replacement is durably excluded; the eviction stands.
    assert!(
        persisted.values().all(|s| s.username != "late_user"),
        "unissued expired replacement must be durably excluded from the snapshot"
    );
    assert_eq!(persisted.len(), MAX_ACTIVE_SESSIONS - 1);

    // A subsequent timely sign-in still succeeds and returns a valid session token.
    let fresh_token = auth
        .create_session_for_version("fresh_user", 3600, 0)
        .expect("timely sign-in must succeed");
    let sess = auth
        .validate_session(&fresh_token)
        .expect("fresh token must validate");
    assert_eq!(sess.username, "fresh_user");
}

#[test]
fn revocation_tombstone_survives_wall_clock_rollback_when_snapshot_write_failed() {
    let storage = new_flaky_storage();
    let t0: u64 = 1_700_000_000;
    let clock_secs = Arc::new(AtomicU64::new(t0));
    let clock_ref = Arc::clone(&clock_secs);
    let auth = UiAuthState::new_with_clocks(
        storage.clone(),
        Arc::new(Instant::now),
        Arc::new(move || clock_ref.load(Ordering::SeqCst)),
    );

    let tok = auth.create_session("alice", 60).expect("create session");
    // Advance wall clock past expires_at right before logout while snapshot writes fail.
    clock_secs.store(t0 + 120, Ordering::SeqCst);
    storage.fail_sessions_write.store(true, Ordering::SeqCst);
    assert_eq!(
        auth.revoke_session(&tok).expect("ledger records tombstone"),
        RevokeOutcome::DurableWithPendingCleanup
    );

    // Wall clock steps backward before restart: the tombstone must STILL block restore!
    clock_secs.store(t0 + 10, Ordering::SeqCst);
    let clock_ref2 = Arc::clone(&clock_secs);
    let restarted = UiAuthState::new_with_clocks(
        storage,
        Arc::new(Instant::now),
        Arc::new(move || clock_ref2.load(Ordering::SeqCst)),
    );
    assert!(
        restarted.validate_session(&tok).is_none(),
        "revoked token must not be reactivated by wall-clock rollback before snapshot cleanup"
    );
}

#[test]
fn expired_session_after_restart_stays_revocable_against_clock_rollback() {
    let storage = new_flaky_storage();
    let t0: u64 = 1_700_000_000;
    let clock = Arc::new(AtomicU64::new(t0));
    let mk = |clk: &Arc<AtomicU64>| {
        let c = Arc::clone(clk);
        UiAuthState::new_with_clocks(
            storage.clone(),
            Arc::new(Instant::now),
            Arc::new(move || c.load(Ordering::SeqCst)),
        )
    };
    let tok = mk(&clock).create_session("alice", 60).expect("create");
    clock.store(t0 + 120, Ordering::SeqCst);
    let restarted = mk(&clock);
    assert!(restarted.validate_session(&tok).is_none());
    assert_eq!(
        restarted.revoke_session(&tok).expect("revoke"),
        RevokeOutcome::Durable
    );
    clock.store(t0 + 10, Ordering::SeqCst);
    assert!(
        mk(&clock).validate_session(&tok).is_none(),
        "expired token revoked after restart must not reactivate on wall-clock rollback"
    );
}
