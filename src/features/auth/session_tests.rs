use super::*;
use crate::storage::{DatabaseEngine, SqliteStorage, StorageError};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

fn mem_auth() -> (UiAuthState, Config) {
    let storage = Arc::new(
        SqliteStorage::open(
            DatabaseEngine::Sqlite(PathBuf::from(":memory:")),
            PathBuf::from(".").as_path(),
        )
        .unwrap(),
    );
    (UiAuthState::new(storage), Config::default())
}

#[test]
fn setup_login_validate_and_logout_lifecycle() {
    let (auth, cfg) = mem_auth();
    assert!(auth.needs_setup(&cfg));

    auth.setup_initial_admin(&cfg, "alice", "super-secret-123")
        .unwrap();
    assert!(!auth.needs_setup(&cfg));
    assert!(auth
        .setup_initial_admin(&cfg, "bob", "another-secret-123")
        .is_err());

    assert!(auth.verify_credentials(&cfg, "alice", "super-secret-123"));
    assert!(!auth.verify_credentials(&cfg, "alice", "wrong-pass"));
    assert!(!auth.verify_credentials(&cfg, "bob", "super-secret-123"));

    let token = auth
        .create_session("alice", 3600)
        .expect("create_session should succeed");
    let sess = auth.validate_session(&token).expect("session valid");
    assert_eq!(sess.username, "alice");

    auth.revoke_session(&token).unwrap();
    assert!(auth.validate_session(&token).is_none());
}

#[test]
fn credential_limits_count_unicode_characters_consistently() {
    let (auth, _) = mem_auth();
    assert!(auth.save_credentials("alice", "éééé").is_err());
    assert!(auth.save_credentials("alice", "éééééééé").is_ok());
    let user_64 = "é".repeat(64);
    assert!(auth.save_credentials(&user_64, "valid-pass-123").is_ok());
    let user_65 = "a".repeat(65);
    assert!(auth.save_credentials(&user_65, "valid-pass-123").is_err());
    assert!(auth.save_credentials("alice", "alpha\nbravo").is_err());
    assert!(auth.save_credentials("alice", "alpha\rbravo").is_err());
}

#[test]
fn corrupt_storage_does_not_fall_back_to_env_credentials() {
    let storage = Arc::new(
        SqliteStorage::open(
            DatabaseEngine::Sqlite(PathBuf::from(":memory:")),
            PathBuf::from(".").as_path(),
        )
        .unwrap(),
    );
    storage
        .set_setting(SETTING_UI_CREDENTIALS, "{corrupt-json")
        .unwrap();
    let auth = UiAuthState::new(storage.clone());
    let cfg = Config {
        ui_auth_password_hash: hash_password("EnvFallbackPassword!"),
        ..Config::default()
    };

    assert!(!auth.needs_setup(&cfg));
    assert!(auth.has_storage_error(&cfg));
    assert!(!auth.verify_credentials(&cfg, "admin", "EnvFallbackPassword!"));
    assert!(auth
        .setup_initial_admin(&cfg, "admin", "NewPassword123!")
        .is_err());

    // Valid JSON with truncated/malformed verifier must also report StorageError (not Invalid / env fallback).
    storage
        .set_setting(
            SETTING_UI_CREDENTIALS,
            r#"{"username":"admin","password_hash":"pbkdf2_sha256$600000$abc$truncated"}"#,
        )
        .unwrap();
    assert!(auth.has_storage_error(&cfg));
    assert!(matches!(
        auth.verify_credentials_checked(&cfg, "admin", "EnvFallbackPassword!"),
        CredentialCheck::StorageError(_)
    ));
}

struct FlakyStorage {
    inner: SqliteStorage,
    fail_sessions_read: AtomicBool,
    fail_sessions_write: AtomicBool,
    fail_revoked_write: AtomicBool,
    sessions_write_attempts: AtomicUsize,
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

fn new_flaky_storage() -> Arc<FlakyStorage> {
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

#[test]
fn revocation_retries_cleanly_after_transient_storage_failure() {
    let storage = new_flaky_storage();
    let auth = UiAuthState::new(storage.clone());
    let tok = auth
        .create_session("alice", 3600)
        .expect("create_session should succeed");
    assert!(auth.validate_session(&tok).is_some());

    storage.fail_sessions_write.store(true, Ordering::SeqCst);
    storage.fail_revoked_write.store(true, Ordering::SeqCst);
    assert!(auth.create_session("alice", 3600).is_err());
    assert!(auth.revoke_session(&tok).is_err());
    assert!(auth.validate_session(&tok).is_none());

    storage.fail_sessions_write.store(false, Ordering::SeqCst);
    storage.fail_revoked_write.store(false, Ordering::SeqCst);
    assert_eq!(auth.revoke_session(&tok), Ok(RevokeOutcome::Durable));

    let reloaded = UiAuthState::new(storage);
    assert!(reloaded.validate_session(&tok).is_none());
}

#[test]
fn revoked_session_tombstone_blocks_restore_when_snapshot_write_failed_before_restart() {
    let storage = new_flaky_storage();
    let auth = UiAuthState::new(storage.clone());
    let alice_tok = auth
        .create_session("alice", 3600)
        .expect("alice create_session");
    let bob_tok = auth
        .create_session("bob", 3600)
        .expect("bob create_session");

    // Snapshot write fails while revocation ledger succeeds -> durable with pending cleanup
    storage.fail_sessions_write.store(true, Ordering::SeqCst);
    assert_eq!(
        auth.revoke_session(&alice_tok),
        Ok(RevokeOutcome::DurableWithPendingCleanup)
    );

    // Simulate immediate process restart before any snapshot write retry runs:
    // alice stays revoked while unrelated valid bob session still restores cleanly.
    let restarted = UiAuthState::new(storage.clone());
    assert!(restarted.validate_session(&alice_tok).is_none());
    assert!(restarted.validate_session(&bob_tok).is_some());

    // Session-only rotation is atomic: snapshot failure preserves bob's active session while keeping alice revoked.
    assert!(restarted
        .rotate_sessions_for_password_change("bob", 3600)
        .is_err());
    assert!(restarted.validate_session(&bob_tok).is_some());

    storage.fail_sessions_write.store(false, Ordering::SeqCst);
    assert!(restarted.revoke_session(&alice_tok).is_ok());
    let after_recover = UiAuthState::new(storage);
    assert!(after_recover.validate_session(&alice_tok).is_none());
    assert!(after_recover.validate_session(&bob_tok).is_some());
}

#[test]
fn dual_write_revocation_failure_reports_error_and_repairs_on_recovery() {
    let storage = new_flaky_storage();
    let mock_now = Arc::new(Mutex::new(Instant::now()));
    let clock_ref = mock_now.clone();
    let auth = UiAuthState::new_with_mono_clock(
        storage.clone(),
        Arc::new(move || *clock_ref.lock().unwrap()),
    );
    let alice_tok = auth
        .create_session("alice", 3600)
        .expect("alice create_session");
    let bob_tok = auth
        .create_session("bob", 3600)
        .expect("bob create_session");

    // Fail BOTH durable writes (snapshot + revocation ledger)
    storage.fail_sessions_write.store(true, Ordering::SeqCst);
    storage.fail_revoked_write.store(true, Ordering::SeqCst);
    let err = auth
        .revoke_session(&alice_tok)
        .expect_err("dual-write failure must return Err loudly");
    assert!(err.contains("did not reach durable storage"));

    // Deterministic coalescing check using controllable monotonic clock:
    // First validation triggers 1 retry; before deadline (+4s) no extra write occurs; at deadline (+5s) 1 retry occurs.
    let attempts_before = storage.sessions_write_attempts.load(Ordering::SeqCst);
    assert!(auth.validate_session(&alice_tok).is_none());
    assert_eq!(
        storage.sessions_write_attempts.load(Ordering::SeqCst),
        attempts_before + 1
    );
    *mock_now.lock().unwrap() += Duration::from_secs(4);
    for _ in 0..5 {
        assert!(auth.validate_session(&bob_tok).is_some());
        assert!(auth.validate_session(&alice_tok).is_none());
    }
    assert_eq!(
        storage.sessions_write_attempts.load(Ordering::SeqCst),
        attempts_before + 1
    );
    *mock_now.lock().unwrap() += Duration::from_secs(1);
    assert!(auth.validate_session(&bob_tok).is_some());
    assert_eq!(
        storage.sessions_write_attempts.load(Ordering::SeqCst),
        attempts_before + 2
    );

    // Once storage recovers cleanly, explicit revoke_session repairs durable snapshot before restart.
    storage.fail_sessions_write.store(false, Ordering::SeqCst);
    storage.fail_revoked_write.store(false, Ordering::SeqCst);
    assert_eq!(auth.revoke_session(&alice_tok), Ok(RevokeOutcome::Durable));

    let restarted = UiAuthState::new(storage);
    assert!(restarted.validate_session(&alice_tok).is_none());
    assert!(restarted.validate_session(&bob_tok).is_some());
}

#[test]
fn password_change_rolls_back_atomically_when_storage_transaction_fails() {
    let storage = new_flaky_storage();
    let cfg = Config::default();
    let auth = UiAuthState::new(storage.clone());
    auth.setup_initial_admin(&cfg, "alice", "InitialSecret123!")
        .expect("setup");
    let orig_tok = auth.create_session("alice", 3600).expect("orig session");

    storage.fail_sessions_write.store(true, Ordering::SeqCst);
    assert!(auth
        .save_credentials_and_rotate_sessions("alice", "RotatedSecret123!", 3600)
        .is_err());

    // Neither credentials nor active sessions mutated on disk or in memory.
    assert!(auth.verify_credentials(&cfg, "alice", "InitialSecret123!"));
    assert!(!auth.verify_credentials(&cfg, "alice", "RotatedSecret123!"));
    assert!(auth.validate_session(&orig_tok).is_some());

    let restarted = UiAuthState::new(storage);
    assert!(restarted.verify_credentials(&cfg, "alice", "InitialSecret123!"));
    assert!(restarted.validate_session(&orig_tok).is_some());
}

#[test]
fn failed_session_restore_does_not_overwrite_existing_sessions_on_recovery() {
    let storage = new_flaky_storage();
    let initial = UiAuthState::new(storage.clone());
    let alice_tok = initial
        .create_session("alice", 3600)
        .expect("initial create_session should succeed");

    // Simulate failed startup restore: validation stays closed and writes are refused
    storage.fail_sessions_read.store(true, Ordering::SeqCst);
    let recovered = UiAuthState::new(storage.clone());
    assert!(recovered.validate_session(&alice_tok).is_none());
    assert!(recovered.create_session("bob", 3600).is_err());

    // Once storage read recovers, both existing alice session and new bob session persist
    storage.fail_sessions_read.store(false, Ordering::SeqCst);
    assert!(recovered.validate_session(&alice_tok).is_some());
    let bob_tok = recovered
        .create_session("bob", 3600)
        .expect("recovered create_session succeeds");

    let reloaded = UiAuthState::new(storage);
    assert!(reloaded.validate_session(&alice_tok).is_some());
    assert!(reloaded.validate_session(&bob_tok).is_some());
}

#[test]
fn rate_limit_blocks_sequential_and_concurrent_attempts() {
    let (auth, _) = mem_auth();
    for _ in 0..MAX_LOGIN_FAILURES {
        let g = auth.acquire_login_attempt("127.0.0.1").expect("allowed");
        g.commit_failure();
    }
    assert!(auth.acquire_login_attempt("127.0.0.1").is_err());

    // Flooding distinct peers at table capacity must not evict an active lockout OR partial failure count,
    // while still admitting untracked legitimate new peers under the global concurrency budget.
    let partial_guard = auth
        .acquire_login_attempt("192.0.2.50")
        .expect("partial failure peer allowed");
    partial_guard.commit_failure();
    for idx in 0..MAX_RATE_LIMIT_IPS {
        let ip = format!("10.1.{}.{}", idx / 256, idx % 256);
        let _ = auth.acquire_login_attempt(&ip).map(|g| g.commit_failure());
    }
    let new_peer = auth
        .acquire_login_attempt("198.51.100.7")
        .expect("new peer still admitted when idle failure history fills table");
    new_peer.commit_success();
    // Neutral release (used when credential storage errors) does not charge failure quota.
    for _ in 0..(MAX_LOGIN_FAILURES + 2) {
        let g = auth
            .acquire_login_attempt("198.51.100.8")
            .expect("neutral releases must not lock out peer");
        g.release_neutral();
    }
    assert!(auth.acquire_login_attempt("127.0.0.1").is_err());
    for _ in 1..MAX_LOGIN_FAILURES {
        let g = auth
            .acquire_login_attempt("192.0.2.50")
            .expect("remaining partial budget allowed");
        g.commit_failure();
    }
    assert!(
        auth.acquire_login_attempt("192.0.2.50").is_err(),
        "partial failure count must survive peer table saturation"
    );

    let (auth_concurrent, _) = mem_auth();
    let mut guards = Vec::with_capacity(MAX_LOGIN_FAILURES as usize);
    for _ in 0..MAX_LOGIN_FAILURES {
        guards.push(
            auth_concurrent
                .acquire_login_attempt("127.0.0.1")
                .expect("in-flight slot allowed"),
        );
    }
    assert!(auth_concurrent.acquire_login_attempt("127.0.0.1").is_err());
    if let Some(first) = guards.pop() {
        first.commit_success();
    }
    let next = auth_concurrent
        .acquire_login_attempt("127.0.0.1")
        .expect("commit_success releases its own in-flight slot");
    assert!(
        auth_concurrent.acquire_login_attempt("127.0.0.1").is_err(),
        "commit_success must release only its own reservation while remaining guards occupy all slots"
    );
    next.commit_success();

    // Exhausting MAX_GLOBAL_IN_FLIGHT_AUTH across distinct peers rejects additional concurrent work.
    let (auth_full, _) = mem_auth();
    let mut active_peers = Vec::with_capacity(MAX_GLOBAL_IN_FLIGHT_AUTH);
    for idx in 0..MAX_GLOBAL_IN_FLIGHT_AUTH {
        let ip = format!("10.0.{}.{}", idx / 256, idx % 256);
        active_peers.push(
            auth_full
                .acquire_login_attempt(&ip)
                .expect("within global concurrency budget"),
        );
    }
    assert!(auth_full.acquire_login_attempt("192.168.1.1").is_err());
}

#[test]
fn session_issuance_rejects_stale_credential_version_after_rotation() {
    let (auth, cfg) = mem_auth();
    auth.setup_initial_admin(&cfg, "alice", "initial-password-123")
        .expect("setup");

    let ver = match auth.verify_credentials_checked(&cfg, "alice", "initial-password-123") {
        CredentialCheck::Verified { credential_version } => credential_version,
        other => panic!("expected Verified, got {other:?}"),
    };

    // Simulate password change completing between verify_credentials_checked and create_session
    let fresh_tok = match auth
        .save_credentials_and_rotate_sessions_for_version(
            "alice",
            "rotated-password-123",
            3600,
            Some(ver),
        )
        .expect("rotate")
    {
        PasswordChangeOutcome::RotatedWithSession { token, .. } => token,
        other => panic!("expected RotatedWithSession, got {other:?}"),
    };
    assert!(auth.validate_session(&fresh_tok).is_some());

    // A second concurrent password change carrying the stale verified version must fail without
    // modifying the newly committed password or revoking fresh_tok.
    assert_eq!(
        auth.save_credentials_and_rotate_sessions_for_version(
            "alice",
            "stale-overwrite-999",
            3600,
            Some(ver),
        ),
        Err(PasswordChangeError::StaleCredentials)
    );
    assert!(auth.verify_credentials(&cfg, "alice", "rotated-password-123"));
    assert!(!auth.verify_credentials(&cfg, "alice", "stale-overwrite-999"));
    assert!(auth.validate_session(&fresh_tok).is_some());

    assert_eq!(
        auth.create_session_for_version("alice", 3600, ver),
        Err(SessionCreateError::StaleCredentials)
    );
}

#[test]
fn overflow_failure_budget_preserves_failures_across_success() {
    let (auth, _) = mem_auth();
    for idx in 0..MAX_RATE_LIMIT_IPS {
        let ip = format!("10.2.{}.{}", idx / 256, idx % 256);
        let g = auth
            .acquire_login_attempt(&ip)
            .expect("fills tracked table");
        g.commit_failure();
    }

    // One overflowing attacker peer consumes its stripe budget; success must not clear its prior failures.
    let attacker_ip = "198.51.101.42";
    for _ in 0..(MAX_LOGIN_FAILURES - 1) {
        let g = auth
            .acquire_login_attempt(attacker_ip)
            .expect("within stripe failure budget");
        g.commit_failure();
    }
    let overflow_ok = auth
        .acquire_login_attempt(attacker_ip)
        .expect("9 failures allow one more attempt");
    overflow_ok.commit_success();
    let tenth_fail = auth
        .acquire_login_attempt(attacker_ip)
        .expect("9 prior stripe failures stay counted after overflow success");
    tenth_fail.commit_failure();
    assert!(
        auth.acquire_login_attempt(attacker_ip).is_err(),
        "overflow peer must be locked out at MAX_LOGIN_FAILURES"
    );

    // Unrelated legitimate admin peers on other stripes are still admitted despite attacker stripe lockout.
    let mut unrelated_admitted = 0usize;
    for idx in 1..=8 {
        let admin_ip = format!("203.0.113.{idx}");
        if let Ok(guard) = auth.acquire_login_attempt(&admin_ip) {
            guard.commit_success();
            unrelated_admitted += 1;
        }
    }
    assert!(
        unrelated_admitted >= 6,
        "exhausting one overflow stripe must not block unrelated peers"
    );
}

#[test]
fn overflow_lockout_persists_when_tracked_slot_opens_until_window_expires() {
    let storage = Arc::new(
        SqliteStorage::open(
            DatabaseEngine::Sqlite(PathBuf::from(":memory:")),
            PathBuf::from(".").as_path(),
        )
        .unwrap(),
    );
    let base = Instant::now();
    let mock_now = Arc::new(Mutex::new(base));
    let clock_ref = Arc::clone(&mock_now);
    let auth = UiAuthState::new_with_mono_clock(
        storage,
        Arc::new(move || {
            *clock_ref
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }),
    );

    // Fill all tracked slots at t0.
    for idx in 0..MAX_RATE_LIMIT_IPS {
        let ip = format!("10.3.{}.{}", idx / 256, idx % 256);
        let g = auth.acquire_login_attempt(&ip).expect("fills tracked slot");
        g.commit_failure();
    }

    // Advance by 10s and exhaust the overflow stripe for attacker_ip.
    *mock_now.lock().unwrap() = base + Duration::from_secs(10);
    let attacker_ip = "198.51.102.99";
    for _ in 0..MAX_LOGIN_FAILURES {
        let g = auth
            .acquire_login_attempt(attacker_ip)
            .expect("within overflow failure budget");
        g.commit_failure();
    }
    assert!(
        auth.acquire_login_attempt(attacker_ip).is_err(),
        "attacker must be locked out in overflow stripe"
    );

    // Expire all tracked entries from t0 while the overflow stripe (started at t0+10s) is still active.
    *mock_now.lock().unwrap() = base + Duration::from_secs(LOGIN_WINDOW_SECS + 1);
    let retry_after = auth
        .acquire_login_attempt(attacker_ip)
        .err()
        .expect("active overflow lockout must persist after tracked slots open");
    assert!(retry_after >= 1);

    // Advance past the overflow stripe's window and confirm attacker_ip can sign in again.
    *mock_now.lock().unwrap() = base + Duration::from_secs(LOGIN_WINDOW_SECS + 11);
    let allowed = auth
        .acquire_login_attempt(attacker_ip)
        .expect("peer should be admitted once overflow window expires");
    allowed.commit_success();
}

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
    assert_eq!(persisted.len(), MAX_ACTIVE_SESSIONS);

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
