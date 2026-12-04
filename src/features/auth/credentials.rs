//! Credential resolution, validation, setup, verification, and atomic password rotation.

use super::password::{
    constant_time_eq, generate_random_token, hash_password, is_valid_password_hash, sha256_hex,
    verify_password,
};
use super::session::{
    UiAuthState, SETTING_UI_CREDENTIALS, SETTING_UI_REVOKED_SESSIONS, SETTING_UI_SESSIONS,
};
use super::types::{
    AuthCredentialSource, CredentialCheck, PasswordChangeError, PasswordChangeOutcome,
    SetupAdminError, StoredUiCredentials, UiSession,
};
use crate::config::Config;
use std::collections::HashMap;
use std::sync::atomic::Ordering;

impl UiAuthState {
    /// Distinguishes a genuinely absent stored record (`Ok(None)`) from read or parse errors (`Err`).
    pub(super) fn load_stored_credentials(&self) -> Result<Option<StoredUiCredentials>, String> {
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

    /// Atomically creates initial admin credentials only when no credentials exist yet,
    /// returning a typed error distinguishing existing admin, validation errors, and storage outages.
    pub fn setup_initial_admin_checked(
        &self,
        config: &Config,
        username: &str,
        password: &str,
    ) -> Result<String, SetupAdminError> {
        let _guard = self
            .credentials_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match self.resolve_credential_source_locked(config).0 {
            AuthCredentialSource::Unconfigured => {
                let (saved_user, json) = Self::build_credentials_record(username, password)
                    .map_err(SetupAdminError::Validation)?;
                self.storage
                    .set_setting(SETTING_UI_CREDENTIALS, &json)
                    .map_err(|e| {
                        SetupAdminError::Storage(format!("Failed to save credentials: {e}"))
                    })?;
                self.credential_version.fetch_add(1, Ordering::SeqCst);
                Ok(saved_user)
            }
            AuthCredentialSource::StorageError => Err(SetupAdminError::Storage(
                "Credential storage is currently unavailable".to_string(),
            )),
            AuthCredentialSource::Storage | AuthCredentialSource::EnvHash => {
                Err(SetupAdminError::AlreadyConfigured)
            }
        }
    }

    /// Atomically creates initial admin credentials only when no credentials exist yet.
    pub fn setup_initial_admin(
        &self,
        config: &Config,
        username: &str,
        password: &str,
    ) -> Result<String, String> {
        self.setup_initial_admin_checked(config, username, password)
            .map_err(|e| e.to_string())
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
        if password.contains(['\r', '\n']) {
            return Err("Password must not contain line breaks".to_string());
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
    ) -> Result<PasswordChangeOutcome, PasswordChangeError> {
        self.save_credentials_and_rotate_sessions_for_version(
            username,
            new_password,
            ttl_secs,
            None,
        )
    }

    /// Atomically commits updated credentials and a single replacement session only when the
    /// verified `expected_version` (if provided) still matches `credential_version`, or when
    /// `expected_version` is `None` and credentials remain unconfigured under `credentials_lock`.
    pub fn save_credentials_and_rotate_sessions_checked(
        &self,
        config: &Config,
        username: &str,
        new_password: &str,
        ttl_secs: u64,
        expected_version: Option<u64>,
    ) -> Result<PasswordChangeOutcome, PasswordChangeError> {
        let _cred_guard = self
            .credentials_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match expected_version {
            Some(ver) => {
                if self.credential_version.load(Ordering::SeqCst) != ver {
                    return Err(PasswordChangeError::StaleCredentials);
                }
            }
            None => match self.resolve_credential_source_locked(config).0 {
                AuthCredentialSource::Unconfigured => {}
                AuthCredentialSource::StorageError => {
                    return Err(PasswordChangeError::Storage(
                        "UI credential storage is currently unavailable".to_string(),
                    ));
                }
                AuthCredentialSource::Storage | AuthCredentialSource::EnvHash => {
                    return Err(PasswordChangeError::StaleCredentials);
                }
            },
        }
        self.commit_credentials_and_rotate_sessions_locked(username, new_password, ttl_secs)
    }

    /// Atomically commits updated credentials and a single replacement session only when the
    /// verified `expected_version` (if provided) still matches `credential_version`.
    pub fn save_credentials_and_rotate_sessions_for_version(
        &self,
        username: &str,
        new_password: &str,
        ttl_secs: u64,
        expected_version: Option<u64>,
    ) -> Result<PasswordChangeOutcome, PasswordChangeError> {
        let _cred_guard = self
            .credentials_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ver) = expected_version {
            if self.credential_version.load(Ordering::SeqCst) != ver {
                return Err(PasswordChangeError::StaleCredentials);
            }
        }
        self.commit_credentials_and_rotate_sessions_locked(username, new_password, ttl_secs)
    }

    fn commit_credentials_and_rotate_sessions_locked(
        &self,
        username: &str,
        new_password: &str,
        ttl_secs: u64,
    ) -> Result<PasswordChangeOutcome, PasswordChangeError> {
        let (saved_user, cred_json) = Self::build_credentials_record(username, new_password)
            .map_err(PasswordChangeError::Validation)?;

        let raw_token = generate_random_token();
        let token_hash = sha256_hex(&raw_token);
        let effective_ttl = ttl_secs.max(60);

        let mut guard = self
            .sessions
            .write()
            .map_err(|e| PasswordChangeError::Storage(format!("Session lock poisoned: {e}")))?;
        self.ensure_sessions_restored_locked(&mut guard)
            .map_err(PasswordChangeError::Storage)?;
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
        let sess_json = serde_json::to_string(&replacement).map_err(|e| {
            PasswordChangeError::Storage(format!("Failed to serialize replacement UI session: {e}"))
        })?;

        self.storage
            .set_settings_atomic(&[
                (SETTING_UI_CREDENTIALS, &cred_json),
                (SETTING_UI_SESSIONS, &sess_json),
                (SETTING_UI_REVOKED_SESSIONS, "{}"),
            ])
            .map_err(|e| {
                PasswordChangeError::Storage(format!(
                    "Failed to atomically commit password change and sessions: {e}"
                ))
            })?;

        self.credential_version.fetch_add(1, Ordering::SeqCst);
        guard.entries = replacement;
        guard.tombstones.clear();
        guard.dirty_revocations = false;
        guard.dirty_retry_not_before = None;
        if (self.unix_clock)() >= expires_at {
            guard.entries.remove(&token_hash);
            self.retire_unissued_session_locked(&mut guard, token_hash, expires_at);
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
}
