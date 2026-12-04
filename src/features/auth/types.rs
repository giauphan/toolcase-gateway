//! Domain types for UI authentication credentials, sessions, and outcomes.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UiSession {
    pub username: String,
    pub expires_at: u64,
    pub created_at: u64,
    #[serde(default, skip_serializing)]
    pub revoked: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct StoredUiCredentials {
    pub(super) username: String,
    pub(super) password_hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialCheck {
    Verified { credential_version: u64 },
    Invalid,
    StorageError(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionCreateError {
    StaleCredentials,
    CommittedExpired { evicted_session: bool },
    Storage(String),
}

impl std::fmt::Display for SessionCreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StaleCredentials => {
                write!(f, "Credentials changed during sign-in; please retry")
            }
            Self::CommittedExpired {
                evicted_session: true,
            } => write!(
                f,
                "Session expired after committing an eviction at capacity; please retry sign-in"
            ),
            Self::CommittedExpired {
                evicted_session: false,
            } => write!(f, "Session expired before sign-in completed; please retry"),
            Self::Storage(msg) => write!(f, "{msg}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionRotateOutcome {
    Rotated(String),
    CommittedExpired,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PasswordChangeError {
    Validation(String),
    StaleCredentials,
    Storage(String),
}

impl std::fmt::Display for PasswordChangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Validation(msg) | Self::Storage(msg) => write!(f, "{msg}"),
            Self::StaleCredentials => {
                write!(
                    f,
                    "Credentials changed during password update; please retry"
                )
            }
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RevokeOutcome {
    Durable,
    DurableWithPendingCleanup,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PasswordChangeOutcome {
    RotatedWithSession { username: String, token: String },
    CommittedSessionExpired { username: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupAdminError {
    AlreadyConfigured,
    Validation(String),
    Storage(String),
}

impl std::fmt::Display for SetupAdminError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyConfigured => write!(f, "Admin account is already configured"),
            Self::Validation(msg) | Self::Storage(msg) => write!(f, "{msg}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthCredentialSource {
    Storage,
    EnvHash,
    Unconfigured,
    StorageError,
}
