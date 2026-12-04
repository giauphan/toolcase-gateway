//! Persistent storage serialization and restoration helpers for UI sessions and revocation ledgers.

use super::session::{SessionStore, SETTING_UI_REVOKED_SESSIONS, SETTING_UI_SESSIONS};
use super::types::UiSession;
use crate::storage::StorageRepository;
use std::collections::HashMap;

fn load_revoked_tombstones(
    storage: &dyn StorageRepository,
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
    // Retain every recorded tombstone regardless of wall-clock SystemTime until
    // the active session snapshot durably excludes those tokens.
    serde_json::from_str(&raw)
        .map_err(|e| format!("Failed to parse revoked UI session ledger: {e}"))
}

pub(super) fn load_sessions_from_storage(
    storage: &dyn StorageRepository,
) -> Result<SessionStore, String> {
    let tombstones = load_revoked_tombstones(storage)?;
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
    // Retain expired non-revoked hashes in memory until a durable snapshot write excludes
    // them so `revoke_session` can still persist revocations even across wall-clock rollbacks.
    // `validate_session` always rejects entries with `expires_at <= now`.
    let entries = parsed
        .into_iter()
        .filter(|(h, s)| !s.revoked && !tombstones.contains_key(h))
        .collect();
    Ok(SessionStore {
        restored: true,
        dirty_revocations,
        dirty_retry_not_before: None,
        entries,
        tombstones,
    })
}

pub(super) fn persist_tombstones(
    storage: &dyn StorageRepository,
    tombstones: &HashMap<String, u64>,
) -> Result<(), String> {
    // Keep all pending revocation tombstones in the ledger until the active snapshot
    // durably excludes them, avoiding wall-clock rollback reactivation.
    let json = serde_json::to_string(tombstones)
        .map_err(|e| format!("Failed to serialize revoked UI session ledger: {e}"))?;
    storage
        .set_setting(SETTING_UI_REVOKED_SESSIONS, &json)
        .map_err(|e| format!("Failed to persist revoked UI session ledger: {e}"))
}

pub(super) fn persist_active_sessions(
    storage: &dyn StorageRepository,
    map: &HashMap<String, UiSession>,
    now: u64,
) -> Result<(), String> {
    let active: HashMap<&str, &UiSession> = map
        .iter()
        .filter(|(_, s)| !s.revoked && s.expires_at > now)
        .map(|(k, s)| (k.as_str(), s))
        .collect();
    let json = serde_json::to_string(&active)
        .map_err(|e| format!("Failed to serialize UI sessions: {e}"))?;
    storage
        .set_setting(SETTING_UI_SESSIONS, &json)
        .map_err(|e| format!("Failed to persist UI sessions: {e}"))
}
