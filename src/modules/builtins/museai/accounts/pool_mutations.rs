//! Session caching, capability-scoped cooldown mutations, 7-day video clip ledger recording,
//! account upserts, and telemetry summaries for [`MuseAccountPool`].

use super::cooldown::{current_unix_secs, AccountQuotaState, CooldownResetScope};
use super::ledger::{compute_7d_cooldown_from_oldest, AccountVideoWindowStats};
use super::pool::{MuseAccountEntry, MuseAccountPool};
use super::types::{CachedMuseSession, MuseAccount, MuseAccountSummary};
use crate::config::Config;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

impl MuseAccountPool {
    pub fn session_generation(&self, account_id: &str) -> Option<u64> {
        let guard = self.state.entries.read().ok()?;
        guard
            .iter()
            .find(|e| e.account.id == account_id)
            .map(|e| e.session_generation)
    }

    pub fn get_fresh_cached_session(&self, account_id: &str) -> Option<CachedMuseSession> {
        let ttl = self.session_cache_ttl_secs();
        let guard = self.state.entries.read().ok()?;
        guard
            .iter()
            .find(|e| e.account.id == account_id)
            .and_then(|e| e.cached_session.as_ref())
            .filter(|c| c.is_fresh(ttl))
            .cloned()
    }

    pub fn update_session_cache(&self, account_id: &str, config: &Config) {
        self.update_session_cache_for_generation(account_id, None, config);
    }

    pub fn update_session_cache_for_generation(
        &self,
        account_id: &str,
        expected_session_generation: Option<u64>,
        config: &Config,
    ) {
        if let Ok(mut guard) = self.state.entries.write() {
            if let Some(entry) = guard.iter_mut().find(|e| e.account.id == account_id) {
                if let Some(expected_gen) = expected_session_generation {
                    if entry.session_generation != expected_gen {
                        return;
                    }
                }
                let credentials_match =
                    if !entry.account.cookie.is_empty() || !config.museai_cookie.is_empty() {
                        entry.account.cookie == config.museai_cookie
                    } else {
                        entry.account.access_token == config.museai_access_token
                    };
                if !credentials_match || entry.account.base_url != config.museai_base_url {
                    return;
                }
                entry.cached_session = Some(CachedMuseSession {
                    ws_url: config.museai_ws_url.clone(),
                    vm_id: config.museai_vm_id.clone(),
                    access_token: config.museai_access_token.clone(),
                    notary_token: config.museai_notary_token.clone(),
                    cached_at: Instant::now(),
                });
                entry.quota.last_error = None;
            }
        }
    }

    pub fn invalidate_session_cache(&self, account_id: &str) {
        if let Ok(mut guard) = self.state.entries.write() {
            if let Some(entry) = guard.iter_mut().find(|e| e.account.id == account_id) {
                entry.cached_session = None;
            }
        }
    }

    fn persist_entry_quota(&self, account_id: &str, quota: &AccountQuotaState, now: Instant) {
        if let Some(ledger) = self.active_ledger() {
            let row = quota.to_persisted(now, current_unix_secs());
            ledger.save_quota_state(account_id, &row);
        }
    }

    pub fn mark_cooldown(&self, account_id: &str, reason: &str) {
        let secs = self.state.cooldown_secs.load(Ordering::Relaxed);
        self.mark_cooldown_for(account_id, secs, reason);
    }

    pub fn mark_cooldown_for(&self, account_id: &str, secs: u64, reason: &str) {
        let bounded = secs.min(86_400 * 365);
        let now = Instant::now();
        let until = now.checked_add(Duration::from_secs(bounded)).unwrap_or(now);
        self.mark_cooldown_until(account_id, until, reason);
    }

    #[doc(hidden)]
    pub fn mark_cooldown_until(&self, account_id: &str, until: Instant, reason: &str) {
        let now = Instant::now();
        let mut snapshot = None;
        if let Ok(mut guard) = self.state.entries.write() {
            if let Some(entry) = guard.iter_mut().find(|e| e.account.id == account_id) {
                entry.quota.mark_global_until(until, now, reason);
                entry.cached_session = None;
                snapshot = Some(entry.quota.clone());
            }
        }
        if let Some(q) = snapshot {
            self.persist_entry_quota(account_id, &q, now);
            self.notify_waiters();
        }
    }

    /// Marks an account on video-only cooldown without interrupting Chat or Image traffic.
    pub fn mark_video_cooldown_for(&self, account_id: &str, secs: u64, reason: &str) {
        let now = Instant::now();
        let mut snapshot = None;
        if let Ok(mut guard) = self.state.entries.write() {
            if let Some(entry) = guard.iter_mut().find(|e| e.account.id == account_id) {
                entry.quota.mark_video_for(secs, now, reason);
                snapshot = Some(entry.quota.clone());
            }
        }
        if let Some(q) = snapshot {
            self.persist_entry_quota(account_id, &q, now);
            self.notify_waiters();
        }
    }

    /// Computes rolling 7-day unlock time from the oldest clip in the 168h window and marks video cooldown.
    pub fn mark_video_7d_limit_reached(&self, account_id: &str, reason: &str) -> u64 {
        let now_epoch = current_unix_secs();
        let secs = if let Some(ledger) = self.active_ledger() {
            ledger.recommended_7d_cooldown_secs(account_id, now_epoch)
        } else {
            let oldest = self.state.entries.read().ok().and_then(|g| {
                g.iter()
                    .find(|e| e.account.id == account_id)
                    .and_then(|e| e.window.oldest_clip_at)
            });
            compute_7d_cooldown_from_oldest(oldest, now_epoch)
        };
        self.mark_video_cooldown_for(account_id, secs, reason);
        secs
    }

    /// Marks an account permanently blocked for video due to country/region restrictions while keeping Chat & Image active.
    pub fn mark_video_region_blocked(&self, account_id: &str, reason: &str) {
        let now = Instant::now();
        let mut snapshot = None;
        if let Ok(mut guard) = self.state.entries.write() {
            if let Some(entry) = guard.iter_mut().find(|e| e.account.id == account_id) {
                entry.quota.mark_video_region_blocked(reason);
                snapshot = Some(entry.quota.clone());
            }
        }
        if let Some(q) = snapshot {
            self.persist_entry_quota(account_id, &q, now);
            self.notify_waiters();
        }
    }

    /// Records a successfully generated video clip against `account_id`'s 7-day rolling window.
    pub fn record_video_clip_generated(
        &self,
        account_id: &str,
        job_id: &str,
        scene_index: usize,
        duration_secs: u64,
    ) {
        let now_epoch = current_unix_secs();
        let updated_window = if let Some(ledger) = self.active_ledger() {
            ledger
                .record_clip(account_id, job_id, scene_index, duration_secs, now_epoch)
                .ok()
        } else {
            None
        };
        if let Ok(mut guard) = self.state.entries.write() {
            if let Some(entry) = guard.iter_mut().find(|e| e.account.id == account_id) {
                if let Some(w) = updated_window {
                    entry.window = w;
                } else {
                    let clips = entry.window.clips_7d.saturating_add(1);
                    let secs = entry
                        .window
                        .seconds_7d
                        .saturating_add(u32::try_from(duration_secs.max(1)).unwrap_or(10));
                    let oldest = Some(entry.window.oldest_clip_at.unwrap_or(now_epoch));
                    entry.window = AccountVideoWindowStats::from_raw(clips, secs, oldest);
                }
            }
        }
    }

    pub fn purge_expired_ledger_clips(&self) -> usize {
        let purged = self
            .active_ledger()
            .map(|l| l.purge_expired_clips(current_unix_secs()))
            .unwrap_or(0);
        self.refresh_ledger_windows();
        purged
    }

    pub fn clear_cooldown(&self, account_id: Option<&str>) {
        self.clear_cooldown_scoped(account_id, CooldownResetScope::All);
    }

    pub fn clear_cooldown_scoped(&self, account_id: Option<&str>, scope: CooldownResetScope) {
        let mut changed = false;
        if let Ok(mut guard) = self.state.entries.write() {
            for entry in guard.iter_mut() {
                if account_id.map_or(true, |id| entry.account.id == id) {
                    entry.quota.reset(scope);
                    changed = true;
                }
            }
        }
        if let Some(ledger) = self.active_ledger() {
            ledger.clear_quota_states(account_id, scope);
        }
        if changed {
            self.notify_waiters();
        }
    }

    pub fn set_account_enabled(&self, account_id: &str, enabled: bool) -> bool {
        let mut updated = false;
        if let Ok(mut guard) = self.state.entries.write() {
            if let Some(entry) = guard.iter_mut().find(|e| e.account.id == account_id) {
                entry.account.enabled = enabled;
                if enabled {
                    entry.quota.reset(CooldownResetScope::Global);
                }
                updated = true;
            }
        }
        if enabled {
            if let Some(ledger) = self.active_ledger() {
                ledger.clear_quota_states(Some(account_id), CooldownResetScope::Global);
            }
        }
        if updated {
            self.notify_waiters();
        }
        updated
    }

    pub fn remove_account(&self, account_id: &str) -> bool {
        let mut removed = false;
        if let Ok(mut guard) = self.state.entries.write() {
            let before = guard.len();
            guard.retain(|e| e.account.id != account_id);
            removed = guard.len() < before;
        }
        if removed {
            if let Some(ledger) = self.active_ledger() {
                ledger.delete_account_state(account_id);
            }
            self.notify_waiters();
        }
        removed
    }

    pub fn upsert_accounts(&self, new_accounts: Vec<MuseAccount>) -> usize {
        let ledger = self.active_ledger();
        let now_inst = Instant::now();
        let now_epoch = current_unix_secs();
        let quotas = ledger
            .as_ref()
            .map(|l| l.load_quota_states())
            .unwrap_or_default();
        let windows = ledger
            .as_ref()
            .map(|l| l.window_stats_all(now_epoch))
            .unwrap_or_default();

        let Ok(mut guard) = self.state.entries.write() else {
            return 0;
        };
        let mut added = 0;
        for (idx, raw) in new_accounts.into_iter().enumerate() {
            let mut norm = raw.normalized(guard.len() + idx);
            if !norm.has_credentials() {
                continue;
            }
            let by_id = guard.iter().position(|e| e.account.id == norm.id);
            let by_cookie = if norm.cookie.is_empty() {
                None
            } else {
                guard.iter().position(|e| e.account.cookie == norm.cookie)
            };
            if let (Some(id_pos), Some(cookie_pos)) = (by_id, by_cookie) {
                if id_pos != cookie_pos {
                    continue;
                }
            }
            let existing_pos = by_id.or(by_cookie);
            if let Some(pos) = existing_pos {
                let existing = &mut guard[pos];
                if by_id.is_none() {
                    norm.id = existing.account.id.clone();
                    if norm.label == "default" && !existing.account.label.is_empty() {
                        norm.label = existing.account.label.clone();
                    }
                }
                let credentials_changed = existing.account.cookie != norm.cookie
                    || (norm.cookie.is_empty()
                        && existing.account.access_token != norm.access_token)
                    || existing.account.base_url != norm.base_url;
                let session_inputs_changed = credentials_changed
                    || existing.account.access_token != norm.access_token
                    || existing.account.notary_token != norm.notary_token
                    || existing.account.ws_url != norm.ws_url
                    || existing.account.vm_id != norm.vm_id
                    || existing.account.proxy_url != norm.proxy_url;
                if credentials_changed {
                    existing.generation =
                        self.state.next_generation.fetch_add(1, Ordering::Relaxed);
                    existing.in_flight = 0;
                    existing.quota.reset(CooldownResetScope::All);
                } else {
                    existing.quota.reset(CooldownResetScope::Global);
                }
                if session_inputs_changed {
                    existing.session_generation = self
                        .state
                        .next_session_generation
                        .fetch_add(1, Ordering::Relaxed);
                }
                existing.account = norm;
                existing.cached_session = None;
            } else {
                let gen_id = self.state.next_generation.fetch_add(1, Ordering::Relaxed);
                let session_gen_id = self
                    .state
                    .next_session_generation
                    .fetch_add(1, Ordering::Relaxed);
                let mut quota = AccountQuotaState::default();
                if let Some(row) = quotas.get(&norm.id) {
                    quota.hydrate_from_persisted(row, now_inst, now_epoch);
                }
                let window = windows.get(&norm.id).copied().unwrap_or_default();
                guard.push(MuseAccountEntry {
                    account: norm,
                    generation: gen_id,
                    session_generation: session_gen_id,
                    in_flight: 0,
                    quota,
                    window,
                    cached_session: None,
                });
                added += 1;
            }
        }
        drop(guard);
        self.notify_waiters();
        added
    }

    pub fn upsert_default_from_config(&self, config: &Config) {
        if let Some(default_acc) = MuseAccount::from_config_default(config) {
            self.upsert_accounts(vec![default_acc]);
        }
    }

    pub fn effective_config_for_account(&self, account_id: &str, base: &Config) -> Option<Config> {
        let ttl = self.session_cache_ttl_secs();
        let guard = self.state.entries.read().ok()?;
        let entry = guard.iter().find(|e| e.account.id == account_id)?;
        let mut cfg = entry.account.apply_to_config(base);
        if let Some(ref cached) = entry.cached_session {
            if cached.is_fresh(ttl) {
                cached.apply_to_config(&mut cfg);
            }
        }
        Some(cfg)
    }

    pub fn enabled_account_configs(&self, base: &Config) -> Vec<(String, Config)> {
        let ttl = self.session_cache_ttl_secs();
        let Ok(guard) = self.state.entries.read() else {
            return Vec::new();
        };
        guard
            .iter()
            .filter(|e| e.account.enabled && e.account.has_credentials())
            .map(|e| {
                let mut cfg = e.account.apply_to_config(base);
                if let Some(ref cached) = e.cached_session {
                    if cached.is_fresh(ttl) {
                        cached.apply_to_config(&mut cfg);
                    }
                }
                (e.account.id.clone(), cfg)
            })
            .collect()
    }

    pub fn accounts(&self) -> Vec<MuseAccount> {
        self.state
            .entries
            .read()
            .map(|g| g.iter().map(|e| e.account.clone()).collect())
            .unwrap_or_default()
    }

    pub fn summaries(&self) -> Vec<MuseAccountSummary> {
        self.refresh_ledger_windows();
        self.summaries_at(Instant::now())
    }

    #[doc(hidden)]
    pub fn summaries_at(&self, now: Instant) -> Vec<MuseAccountSummary> {
        let ttl = self.session_cache_ttl_secs();
        let Ok(guard) = self.state.entries.read() else {
            return Vec::new();
        };
        guard
            .iter()
            .map(|e| {
                MuseAccountSummary::from_state(
                    &e.account,
                    e.cached_session.as_ref(),
                    ttl,
                    e.in_flight,
                    &e.quota,
                    e.window,
                    now,
                )
            })
            .collect()
    }
}
