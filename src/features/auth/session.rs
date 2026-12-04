//! UI session lifecycle, credential resolution, and login rate limiting.

use super::password::{
    constant_time_eq, generate_random_token, hash_password, is_valid_password_hash, sha256_hex,
    verify_password,
};
pub use super::rate_limit::LoginAttemptGuard;
use super::rate_limit::{LoginRateLimiter, MonoClock};
#[cfg(test)]
pub(super) use super::rate_limit::{
    LOGIN_WINDOW_SECS, MAX_GLOBAL_IN_FLIGHT_AUTH, MAX_LOGIN_FAILURES, MAX_RATE_LIMIT_IPS,
};
use super::types::StoredUiCredentials;
pub use super::types::{
    AuthCredentialSource, CredentialCheck, PasswordChangeOutcome, RevokeOutcome,
    SessionCreateError, UiSession,
};
use crate::config::Config;
use crate::storage::StorageRepository;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SESSION_COOKIE_NAME: &str = "gw_session";
const SETTING_UI_CREDENTIALS: &str = "ui_auth_credentials";
const SETTING_UI_SESSIONS: &str = "ui_auth_sessions";
const SETTING_UI_REVOKED_SESSIONS: &str = "ui_auth_revoked_sessions";
const MAX_ACTIVE_SESSIONS: usize = 256;
const REVOCATION_RETRY_INTERVAL: Duration = Duration::from_secs(5);

struct SessionStore {
    restored: bool,
    dirty_revocations: bool,
    dirty_retry_not_before: Option<Instant>,
    entries: HashMap<String, UiSession>,
    tombstones: HashMap<String, u64>,
}

type UnixClock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub struct UiAuthState {
    storage: Arc<dyn StorageRepository>,
    sessions: RwLock<SessionStore>,
    credentials_lock: Mutex<()>,
    credential_version: AtomicU64,
    rate_limiter: LoginRateLimiter,
    mono_clock: MonoClock,
    unix_clock: UnixClock,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn load_revoked_tombstones(
    storage: &dyn StorageRepository,
    now: u64,
) -> Result<HashMap<String, u64>, String> {
    let raw_opt = storage
        .get_setting(SETTING_UI_REVOKED_SESSIONS)
        .map_err(|e| format!("Failed to read revoked UI session ledger: {e}"))?;
    let Some(raw) = raw_opt else {
        return Ok(HashMap::new());
    };
    if raw.trim().is_empty() {
        return Ok(HashMap::new());
    }
    let parsed: HashMap<String, u64> = serde_json::from_str(&raw)
        .map_err(|e| format!("Failed to parse revoked UI session ledger: {e}"))?;
    Ok(parsed.into_iter().filter(|(_, exp)| *exp > now).collect())
}

fn load_sessions_from_storage(
    storage: &dyn StorageRepository,
    now: u64,
) -> Result<SessionStore, String> {
    let tombstones = load_revoked_tombstones(storage, now)?;
    let raw_opt = storage
        .get_setting(SETTING_UI_SESSIONS)
        .map_err(|e| format!("Failed to read persisted UI sessions: {e}"))?;
    let Some(raw) = raw_opt else {
        return Ok(SessionStore {
            restored: true,
            dirty_revocations: !tombstones.is_empty(),
            dirty_retry_not_before: None,
            entries: HashMap::new(),
            tombstones,
        });
    };
    if raw.trim().is_empty() {
        return Ok(SessionStore {
            restored: true,
            dirty_revocations: !tombstones.is_empty(),
            dirty_retry_not_before: None,
            entries: HashMap::new(),
            tombstones,
        });
    }
    let parsed: HashMap<String, UiSession> = serde_json::from_str(&raw)
        .map_err(|e| format!("Failed to parse persisted UI sessions: {e}"))?;
    let dirty_revocations =
        !tombstones.is_empty() && parsed.keys().any(|k| tombstones.contains_key(k));
    let entries = parsed
        .into_iter()
        .filter(|(h, s)| !s.revoked && s.expires_at > now && !tombstones.contains_key(h))
        .collect();
    Ok(SessionStore {
        restored: true,
        dirty_revocations,
        dirty_retry_not_before: None,
        entries,
        tombstones,
    })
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
        let now = unix_clock();
        let store =
            load_sessions_from_storage(storage.as_ref(), now).unwrap_or_else(|_| SessionStore {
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

    fn ensure_sessions_restored_locked(&self, state: &mut SessionStore) -> Result<(), String> {
        if state.restored {
            return Ok(());
        }
        *state = load_sessions_from_storage(self.storage.as_ref(), (self.unix_clock)())?;
        Ok(())
    }

    /// Distinguishes a genuinely absent stored record (`Ok(None)`) from read or parse errors (`Err`).
    fn load_stored_credentials(&self) -> Result<Option<StoredUiCredentials>, String> {
        let raw_opt = self
            .storage
            .get_setting(SETTING_UI_CREDENTIALS)
            .map_err(|e| format!("Failed to read stored credentials: {e}"))?;
        let Some(raw) = raw_opt else {
            return Ok(None);
        };
        if raw.trim().is_empty() {
            return Err("Stored UI credentials record is empty".to_string());
        }
        let parsed: StoredUiCredentials = serde_json::from_str(&raw)
            .map_err(|e| format!("Failed to parse stored credentials: {e}"))?;
        if parsed.username.trim().is_empty() || parsed.password_hash.trim().is_empty() {
            return Err("Stored UI credentials record is incomplete".to_string());
        }
        if !is_valid_password_hash(&parsed.password_hash) {
            return Err("Stored UI credential verifier has invalid format".to_string());
        }
        Ok(Some(parsed))
    }

    fn resolve_credential_source_locked(&self, config: &Config) -> (AuthCredentialSource, String) {
        match self.load_stored_credentials() {
            Ok(Some(stored)) => return (AuthCredentialSource::Storage, stored.username),
            Ok(None) => {}
            Err(_) => return (AuthCredentialSource::StorageError, String::new()),
        }
        let default_user = if config.ui_auth_username.trim().is_empty() {
            "admin".to_string()
        } else {
            config.ui_auth_username.trim().to_string()
        };
        if !config.ui_auth_password_hash.trim().is_empty() {
            return (AuthCredentialSource::EnvHash, default_user);
        }
        (AuthCredentialSource::Unconfigured, default_user)
    }

    /// Reports which credential source is currently active and whether initial setup is needed.
    pub fn credential_source(&self, config: &Config) -> (AuthCredentialSource, String) {
        self.resolve_credential_source_locked(config)
    }

    pub fn needs_setup(&self, config: &Config) -> bool {
        matches!(
            self.credential_source(config).0,
            AuthCredentialSource::Unconfigured
        )
    }

    pub fn has_storage_error(&self, config: &Config) -> bool {
        matches!(
            self.credential_source(config).0,
            AuthCredentialSource::StorageError
        )
    }

    /// Atomically creates initial admin credentials only when no credentials exist yet.
    pub fn setup_initial_admin(
        &self,
        config: &Config,
        username: &str,
        password: &str,
    ) -> Result<String, String> {
        let _guard = self
            .credentials_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match self.resolve_credential_source_locked(config).0 {
            AuthCredentialSource::Unconfigured => self.save_credentials_locked(username, password),
            AuthCredentialSource::StorageError => {
                Err("Credential storage is currently unavailable".to_string())
            }
            _ => Err("Admin credentials are already configured".to_string()),
        }
    }

    /// Persists new hashed UI credentials to storage.
    pub fn save_credentials(&self, username: &str, password: &str) -> Result<String, String> {
        let _guard = self
            .credentials_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.save_credentials_locked(username, password)
    }

    fn build_credentials_record(
        username: &str,
        password: &str,
    ) -> Result<(String, String), String> {
        let clean_user = username.trim();
        let user_chars = clean_user.chars().count();
        if user_chars == 0 || user_chars > 64 || clean_user.len() > 256 {
            return Err("Username must be between 1 and 64 characters".to_string());
        }
        if clean_user.chars().any(char::is_control) {
            return Err("Username contains invalid control characters".to_string());
        }
        let pw_chars = password.chars().count();
        if !(8..=256).contains(&pw_chars) || password.len() > 1024 {
            return Err("Password must be between 8 and 256 characters".to_string());
        }
        let record = StoredUiCredentials {
            username: clean_user.to_string(),
            password_hash: hash_password(password),
        };
        let json = serde_json::to_string(&record)
            .map_err(|e| format!("Failed to serialize credentials: {e}"))?;
        Ok((record.username, json))
    }

    fn save_credentials_locked(&self, username: &str, password: &str) -> Result<String, String> {
        let (saved_user, json) = Self::build_credentials_record(username, password)?;
        self.storage
            .set_setting(SETTING_UI_CREDENTIALS, &json)
            .map_err(|e| format!("Failed to save credentials: {e}"))?;
        self.credential_version.fetch_add(1, Ordering::SeqCst);
        Ok(saved_user)
    }

    /// Atomically commits updated credentials and a single replacement session in one transaction.
    /// Leaves existing credentials and active sessions untouched if storage commit fails.
    pub fn save_credentials_and_rotate_sessions(
        &self,
        username: &str,
        new_password: &str,
        ttl_secs: u64,
    ) -> Result<PasswordChangeOutcome, String> {
        let _cred_guard = self
            .credentials_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (saved_user, cred_json) = Self::build_credentials_record(username, new_password)?;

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
                username: saved_user.clone(),
                expires_at,
                created_at: now,
                revoked: false,
            },
        );
        let sess_json = serde_json::to_string(&replacement)
            .map_err(|e| format!("Failed to serialize replacement UI session: {e}"))?;

        self.storage
            .set_settings_atomic(&[
                (SETTING_UI_CREDENTIALS, &cred_json),
                (SETTING_UI_SESSIONS, &sess_json),
                (SETTING_UI_REVOKED_SESSIONS, "{}"),
            ])
            .map_err(|e| {
                format!("Failed to atomically commit password change and sessions: {e}")
            })?;

        self.credential_version.fetch_add(1, Ordering::SeqCst);
        guard.entries = replacement;
        guard.tombstones.clear();
        guard.dirty_revocations = false;
        guard.dirty_retry_not_before = None;
        if (self.unix_clock)() >= expires_at {
            guard.entries.remove(&token_hash);
            return Ok(PasswordChangeOutcome::CommittedSessionExpired {
                username: saved_user,
            });
        }
        Ok(PasswordChangeOutcome::RotatedWithSession {
            username: saved_user,
            token: raw_token,
        })
    }

    /// Verifies a username and password against the active credential source,
    /// distinguishing invalid credentials from transient storage errors.
    pub fn verify_credentials_checked(
        &self,
        config: &Config,
        username: &str,
        password: &str,
    ) -> CredentialCheck {
        let clean_user = username.trim();
        if clean_user.is_empty() || password.is_empty() || password.len() > 1024 {
            return CredentialCheck::Invalid;
        }
        let (credential_version, stored_res) = {
            let _cred_guard = self
                .credentials_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                self.credential_version.load(Ordering::SeqCst),
                self.load_stored_credentials(),
            )
        };
        match stored_res {
            Ok(Some(stored)) => {
                if constant_time_eq(clean_user.as_bytes(), stored.username.as_bytes())
                    && verify_password(password, &stored.password_hash)
                {
                    return CredentialCheck::Verified { credential_version };
                }
                return CredentialCheck::Invalid;
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!("error: refusing login while stored UI credentials fail to load: {err}");
                return CredentialCheck::StorageError(err);
            }
        }
        let expected_user = if config.ui_auth_username.trim().is_empty() {
            "admin"
        } else {
            config.ui_auth_username.trim()
        };
        if !constant_time_eq(clean_user.as_bytes(), expected_user.as_bytes()) {
            return CredentialCheck::Invalid;
        }
        if !config.ui_auth_password_hash.trim().is_empty() {
            return if verify_password(password, &config.ui_auth_password_hash) {
                CredentialCheck::Verified { credential_version }
            } else {
                CredentialCheck::Invalid
            };
        }
        CredentialCheck::Invalid
    }

    /// Verifies a username and password against the active credential source.
    /// Fails closed if stored credentials exist but cannot be read or parsed.
    pub fn verify_credentials(&self, config: &Config, username: &str, password: &str) -> bool {
        matches!(
            self.verify_credentials_checked(config, username, password),
            CredentialCheck::Verified { .. }
        )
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
        while staged.iter().filter(|(_, s)| !s.revoked).count() >= MAX_ACTIVE_SESSIONS {
            if let Some(oldest_key) = staged
                .iter()
                .filter(|(_, s)| !s.revoked)
                .min_by_key(|(_, s)| s.created_at)
                .map(|(k, _)| k.clone())
            {
                staged.remove(&oldest_key);
            } else {
                break;
            }
        }
        staged.insert(token_hash.clone(), session);
        self.persist_active_sessions_locked(&staged)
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
            return Err(SessionCreateError::CommittedExpired);
        }
        Ok(raw_token)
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
                // Coalesce repeated retries under storage outage to once per REVOCATION_RETRY_INTERVAL.
                guard.dirty_retry_not_before = Some(now_write + REVOCATION_RETRY_INTERVAL);
                if let Ok(RevokeOutcome::Durable) = self.flush_revocations_locked(&mut guard) {
                    guard.dirty_retry_not_before = None;
                }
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
    ) -> Result<String, String> {
        let _cred_guard = self
            .credentials_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.rotate_sessions_locked(username, ttl_secs)
    }

    fn rotate_sessions_locked(&self, username: &str, ttl_secs: u64) -> Result<String, String> {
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
            return Err("Session expired before persistence completed".to_string());
        }
        Ok(raw_token)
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
        let snap_res = self.persist_active_sessions_locked(&guard.entries);
        match (tomb_res, snap_res) {
            (_, Ok(())) => {
                guard.entries.retain(|_, s| !s.revoked);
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
        let now = (self.unix_clock)();
        let active: HashMap<&String, u64> = tombstones
            .iter()
            .filter(|(_, exp)| **exp > now)
            .map(|(k, exp)| (k, *exp))
            .collect();
        let json = serde_json::to_string(&active)
            .map_err(|e| format!("Failed to serialize revoked UI session ledger: {e}"))?;
        self.storage
            .set_setting(SETTING_UI_REVOKED_SESSIONS, &json)
            .map_err(|e| format!("Failed to persist revoked UI session ledger: {e}"))
    }

    fn persist_active_sessions_locked(
        &self,
        map: &HashMap<String, UiSession>,
    ) -> Result<(), String> {
        let now = (self.unix_clock)();
        let active: HashMap<&String, &UiSession> = map
            .iter()
            .filter(|(_, s)| !s.revoked && s.expires_at > now)
            .collect();
        let json = serde_json::to_string(&active)
            .map_err(|e| format!("Failed to serialize UI sessions: {e}"))?;
        self.storage
            .set_setting(SETTING_UI_SESSIONS, &json)
            .map_err(|e| format!("Failed to persist UI sessions: {e}"))
    }

    /// Atomically reserves an in-flight verification attempt for `peer_key` against the rate limit.
    pub fn acquire_login_attempt(&self, peer_key: &str) -> Result<LoginAttemptGuard<'_>, u64> {
        self.rate_limiter.acquire(peer_key)
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
