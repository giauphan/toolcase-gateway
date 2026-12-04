//! UI session lifecycle, persistence, revocation ledger, and rate-limit coordination.

#[cfg(test)]
use super::password::hash_password;
use super::password::{generate_random_token, sha256_hex};
pub use super::rate_limit::LoginAttemptGuard;
use super::rate_limit::{LoginRateLimiter, MonoClock};
#[cfg(test)]
pub(super) use super::rate_limit::{
    LOGIN_WINDOW_SECS, MAX_GLOBAL_IN_FLIGHT_AUTH, MAX_LOGIN_FAILURES, MAX_RATE_LIMIT_IPS,
};
use super::session_persistence::{
    load_sessions_from_storage, persist_active_sessions, persist_tombstones,
};
pub use super::types::{
    AuthCredentialSource, CredentialCheck, PasswordChangeError, PasswordChangeOutcome,
    RevokeOutcome, SessionCreateError, SessionRotateOutcome, SetupAdminError, UiSession,
};
#[cfg(test)]
use crate::config::Config;
use crate::storage::StorageRepository;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SESSION_COOKIE_NAME: &str = "gw_session";
pub(super) const SETTING_UI_CREDENTIALS: &str = "ui_auth_credentials";
pub(super) const SETTING_UI_SESSIONS: &str = "ui_auth_sessions";
pub(super) const SETTING_UI_REVOKED_SESSIONS: &str = "ui_auth_revoked_sessions";
const MAX_ACTIVE_SESSIONS: usize = 256;
const REVOCATION_RETRY_INTERVAL: Duration = Duration::from_secs(5);

pub(super) struct SessionStore {
    pub(super) restored: bool,
    pub(super) dirty_revocations: bool,
    pub(super) dirty_retry_not_before: Option<Instant>,
    pub(super) entries: HashMap<String, UiSession>,
    pub(super) tombstones: HashMap<String, u64>,
}

type UnixClock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub struct UiAuthState {
    pub(super) storage: Arc<dyn StorageRepository>,
    pub(super) sessions: RwLock<SessionStore>,
    pub(super) credentials_lock: Mutex<()>,
    pub(super) credential_version: AtomicU64,
    rate_limiter: LoginRateLimiter,
    mono_clock: MonoClock,
    pub(super) unix_clock: UnixClock,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl UiAuthState {
    /// Initializes UI auth state and restores unexpired sessions from persistent storage.
    pub fn new(storage: Arc<dyn StorageRepository>) -> Self {
        Self::new_with_clocks(storage, Arc::new(Instant::now), Arc::new(now_unix_secs))
    }

    #[cfg(test)]
    pub(super) fn new_with_mono_clock(
        storage: Arc<dyn StorageRepository>,
        mono_clock: MonoClock,
    ) -> Self {
        Self::new_with_clocks(storage, mono_clock, Arc::new(now_unix_secs))
    }

    pub(super) fn new_with_clocks(
        storage: Arc<dyn StorageRepository>,
        mono_clock: MonoClock,
        unix_clock: UnixClock,
    ) -> Self {
        let store = load_sessions_from_storage(storage.as_ref()).unwrap_or_else(|_| SessionStore {
            restored: false,
            dirty_revocations: false,
            dirty_retry_not_before: None,
            entries: HashMap::new(),
            tombstones: HashMap::new(),
        });
        let rate_limiter = LoginRateLimiter::with_clock(Arc::clone(&mono_clock));
        Self {
            storage,
            sessions: RwLock::new(store),
            credentials_lock: Mutex::new(()),
            credential_version: AtomicU64::new(0),
            rate_limiter,
            mono_clock,
            unix_clock,
        }
    }

    pub(super) fn ensure_sessions_restored_locked(
        &self,
        state: &mut SessionStore,
    ) -> Result<(), String> {
        if state.restored {
            return Ok(());
        }
        *state = load_sessions_from_storage(self.storage.as_ref())?;
        Ok(())
    }

    /// Creates a new authenticated session only if credentials remain at `expected_version`.
    pub fn create_session_for_version(
        &self,
        username: &str,
        ttl_secs: u64,
        expected_version: u64,
    ) -> Result<String, SessionCreateError> {
        let _cred_guard = self
            .credentials_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.credential_version.load(Ordering::SeqCst) != expected_version {
            return Err(SessionCreateError::StaleCredentials);
        }
        self.create_session_locked(username, ttl_secs)
    }

    /// Creates a new authenticated session, committing in-memory state only after durable persistence succeeds.
    pub fn create_session(
        &self,
        username: &str,
        ttl_secs: u64,
    ) -> Result<String, SessionCreateError> {
        let _cred_guard = self
            .credentials_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.create_session_locked(username, ttl_secs)
    }

    fn create_session_locked(
        &self,
        username: &str,
        ttl_secs: u64,
    ) -> Result<String, SessionCreateError> {
        let raw_token = generate_random_token();
        let token_hash = sha256_hex(&raw_token);
        let effective_ttl = ttl_secs.max(60);

        let mut guard = self
            .sessions
            .write()
            .map_err(|e| SessionCreateError::Storage(format!("Session lock poisoned: {e}")))?;
        self.ensure_sessions_restored_locked(&mut guard)
            .map_err(SessionCreateError::Storage)?;
        let now = (self.unix_clock)();
        let expires_at = now.saturating_add(effective_ttl);
        let session = UiSession {
            username: username.to_string(),
            expires_at,
            created_at: now,
            revoked: false,
        };
        let mut staged = guard.entries.clone();
        staged.retain(|_, s| s.revoked || s.expires_at > now);
        let mut evicted_session = false;
        while staged.iter().filter(|(_, s)| !s.revoked).count() >= MAX_ACTIVE_SESSIONS {
            if let Some(oldest_key) = staged
                .iter()
                .filter(|(_, s)| !s.revoked)
                .min_by_key(|(_, s)| s.created_at)
                .map(|(k, _)| k.clone())
            {
                staged.remove(&oldest_key);
                evicted_session = true;
            } else {
                break;
            }
        }
        staged.insert(token_hash.clone(), session);
        self.persist_active_sessions_at_locked(&staged, now)
            .map_err(SessionCreateError::Storage)?;
        staged.retain(|_, s| !s.revoked);
        guard.entries = staged;
        guard.dirty_revocations = false;
        guard.dirty_retry_not_before = None;
        if !guard.tombstones.is_empty() {
            guard.tombstones.clear();
            if let Err(err) = self.persist_tombstones(&guard.tombstones) {
                eprintln!("warning: failed to clear retired UI session ledger: {err}");
            }
        }
        if (self.unix_clock)() >= expires_at {
            guard.entries.remove(&token_hash);
            self.retire_unissued_session_locked(&mut guard, token_hash, expires_at);
            return Err(SessionCreateError::CommittedExpired { evicted_session });
        }
        Ok(raw_token)
    }

    /// Durably excludes a committed-but-never-issued replacement session (expired before it
    /// could be returned) so a clock rollback plus restart cannot restore it and consume capacity.
    /// Falls back to the revocation ledger if the snapshot cleanup fails.
    pub(super) fn retire_unissued_session_locked(
        &self,
        guard: &mut SessionStore,
        token_hash: String,
        expires_at: u64,
    ) {
        let now = (self.unix_clock)();
        if let Err(snap_err) = self.persist_active_sessions_at_locked(&guard.entries, now) {
            guard.tombstones.insert(token_hash, expires_at);
            guard.dirty_revocations = true;
            if let Err(tomb_err) = self.persist_tombstones(&guard.tombstones) {
                eprintln!(
                    "warning: failed to retire unissued UI session (snapshot: {snap_err}; ledger: {tomb_err})"
                );
            }
        }
    }

    /// Validates a raw session token, returning the active session if valid and unexpired.
    pub fn validate_session(&self, raw_token: &str) -> Option<UiSession> {
        let trimmed = raw_token.trim();
        if trimmed.is_empty() || trimmed.len() > 256 {
            return None;
        }
        let token_hash = sha256_hex(trimmed);
        let now_mono = (self.mono_clock)();
        let mut needs_write = false;
        let fast_hit = {
            let guard = self.sessions.read().ok()?;
            let cleanup_due = guard.dirty_revocations
                && guard
                    .dirty_retry_not_before
                    .map_or(true, |retry_at| now_mono >= retry_at);
            if guard.restored && !cleanup_due {
                Some(guard.entries.get(&token_hash).cloned())
            } else {
                needs_write = true;
                None
            }
        };
        let session = if needs_write {
            let mut guard = self.sessions.write().ok()?;
            self.ensure_sessions_restored_locked(&mut guard).ok()?;
            let now_write = (self.mono_clock)();
            let retry_due = guard.dirty_revocations
                && guard
                    .dirty_retry_not_before
                    .map_or(true, |retry_at| now_write >= retry_at);
            if retry_due {
                // Coalesce repeated retries under storage outage to once per REVOCATION_RETRY_INTERVAL,
                // measured from when the (possibly slow) storage calls return.
                let durable = matches!(
                    self.flush_revocations_locked(&mut guard),
                    Ok(RevokeOutcome::Durable)
                );
                guard.dirty_retry_not_before = if durable {
                    None
                } else {
                    Some((self.mono_clock)() + REVOCATION_RETRY_INTERVAL)
                };
            }
            guard.entries.get(&token_hash).cloned()?
        } else {
            fast_hit??
        };
        if session.revoked {
            return None;
        }
        // Sample clock after acquiring & releasing the read lock so lock contention
        // cannot allow an expired token to pass validation.
        let now = (self.unix_clock)();
        if session.expires_at <= now {
            if let Err(err) = self.revoke_session(trimmed) {
                eprintln!("warning: failed to purge expired UI session: {err}");
            }
            return None;
        }
        Some(session)
    }

    /// Revokes a session by its raw token; returns `Ok` when at least one durable store updates.
    pub fn revoke_session(&self, raw_token: &str) -> Result<RevokeOutcome, String> {
        let trimmed = raw_token.trim();
        if trimmed.is_empty() {
            return Ok(RevokeOutcome::Durable);
        }
        let token_hash = sha256_hex(trimmed);
        let mut guard = self
            .sessions
            .write()
            .map_err(|e| format!("Session lock poisoned: {e}"))?;
        self.ensure_sessions_restored_locked(&mut guard)?;
        let mut needs_persist =
            guard.dirty_revocations || guard.entries.values().any(|s| s.revoked);
        if let Some(sess) = guard.entries.get_mut(&token_hash) {
            sess.revoked = true;
            needs_persist = true;
            let exp = sess.expires_at;
            guard.tombstones.insert(token_hash, exp);
        }
        if !needs_persist {
            return Ok(RevokeOutcome::Durable);
        }
        self.flush_revocations_locked(&mut guard)
    }

    /// Revokes all prior active sessions and issues a single replacement session atomically.
    pub fn rotate_sessions_for_password_change(
        &self,
        username: &str,
        ttl_secs: u64,
    ) -> Result<SessionRotateOutcome, String> {
        let _cred_guard = self
            .credentials_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.rotate_sessions_locked(username, ttl_secs)
    }

    fn rotate_sessions_locked(
        &self,
        username: &str,
        ttl_secs: u64,
    ) -> Result<SessionRotateOutcome, String> {
        let raw_token = generate_random_token();
        let token_hash = sha256_hex(&raw_token);
        let effective_ttl = ttl_secs.max(60);

        let mut guard = self
            .sessions
            .write()
            .map_err(|e| format!("Session lock poisoned: {e}"))?;
        self.ensure_sessions_restored_locked(&mut guard)?;
        let now = (self.unix_clock)();
        let expires_at = now.saturating_add(effective_ttl);
        let mut replacement = HashMap::with_capacity(1);
        replacement.insert(
            token_hash.clone(),
            UiSession {
                username: username.to_string(),
                expires_at,
                created_at: now,
                revoked: false,
            },
        );
        let sess_json = serde_json::to_string(&replacement)
            .map_err(|e| format!("Failed to serialize replacement UI session: {e}"))?;
        self.storage
            .set_settings_atomic(&[
                (SETTING_UI_SESSIONS, &sess_json),
                (SETTING_UI_REVOKED_SESSIONS, "{}"),
            ])
            .map_err(|e| format!("Failed to atomically rotate UI sessions: {e}"))?;

        guard.entries = replacement;
        guard.tombstones.clear();
        guard.dirty_revocations = false;
        guard.dirty_retry_not_before = None;
        if (self.unix_clock)() >= expires_at {
            guard.entries.remove(&token_hash);
            self.retire_unissued_session_locked(&mut guard, token_hash, expires_at);
            return Ok(SessionRotateOutcome::CommittedExpired);
        }
        Ok(SessionRotateOutcome::Rotated(raw_token))
    }

    /// Revokes all sessions except an optional token to preserve.
    pub fn revoke_other_sessions(
        &self,
        keep_raw_token: Option<&str>,
    ) -> Result<RevokeOutcome, String> {
        let keep_hash = keep_raw_token.map(str::trim).map(sha256_hex);
        let mut guard = self
            .sessions
            .write()
            .map_err(|e| format!("Session lock poisoned: {e}"))?;
        self.ensure_sessions_restored_locked(&mut guard)?;
        let to_revoke: Vec<(String, u64)> = guard
            .entries
            .iter()
            .filter(|(k, _)| keep_hash.as_deref() != Some(k.as_str()))
            .map(|(k, s)| (k.clone(), s.expires_at))
            .collect();
        for (k, exp) in to_revoke {
            if let Some(s) = guard.entries.get_mut(&k) {
                s.revoked = true;
            }
            guard.tombstones.insert(k, exp);
        }
        self.flush_revocations_locked(&mut guard)
    }

    fn flush_revocations_locked(&self, guard: &mut SessionStore) -> Result<RevokeOutcome, String> {
        let tomb_res = if guard.tombstones.is_empty() {
            Ok(())
        } else {
            self.persist_tombstones(&guard.tombstones)
        };
        let snapshot_now = (self.unix_clock)();
        let snap_res = self.persist_active_sessions_at_locked(&guard.entries, snapshot_now);
        match (tomb_res, snap_res) {
            (_, Ok(())) => {
                guard
                    .entries
                    .retain(|_, s| !s.revoked && s.expires_at > snapshot_now);
                guard.dirty_revocations = false;
                if !guard.tombstones.is_empty() {
                    guard.tombstones.clear();
                    if let Err(err) = self.persist_tombstones(&guard.tombstones) {
                        eprintln!("warning: failed to clear retired UI session ledger: {err}");
                    }
                }
                Ok(RevokeOutcome::Durable)
            }
            (Ok(()), Err(snap_err)) => {
                // Revocation ledger reached durable storage (blocks restart restore); snapshot cleanup remains pending.
                eprintln!(
                    "warning: UI session snapshot cleanup deferred after ledger update: {snap_err}"
                );
                guard.dirty_revocations = true;
                Ok(RevokeOutcome::DurableWithPendingCleanup)
            }
            (Err(tomb_err), Err(snap_err)) => {
                // Neither durable store recorded revocation; remain revoked in memory and fail loudly.
                guard.dirty_revocations = true;
                Err(format!(
                    "Revocation did not reach durable storage (snapshot: {snap_err}; ledger: {tomb_err})"
                ))
            }
        }
    }

    fn persist_tombstones(&self, tombstones: &HashMap<String, u64>) -> Result<(), String> {
        persist_tombstones(self.storage.as_ref(), tombstones)
    }

    fn persist_active_sessions_at_locked(
        &self,
        map: &HashMap<String, UiSession>,
        cutoff_now: u64,
    ) -> Result<(), String> {
        persist_active_sessions(self.storage.as_ref(), map, cutoff_now)
    }

    /// Atomically reserves an in-flight verification attempt for `peer_key` against the rate limit.
    pub fn acquire_login_attempt(&self, peer_key: &str) -> Result<LoginAttemptGuard<'_>, u64> {
        self.rate_limiter.acquire(peer_key)
    }
}

#[cfg(test)]
#[path = "session_test_support.rs"]
mod test_support;

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "session_clock_tests.rs"]
mod clock_tests;
