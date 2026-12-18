//! Thread-safe round-robin pool coordinator for Muse AI accounts with capability-scoped
//! cooldowns (`Video` vs. `Chat`/`Image`) and persistent 7-day rolling video ledger support.

use super::cooldown::{current_unix_secs, AccountQuotaState, PoolCapability};
use super::ledger::{AccountVideoWindowStats, MuseVideoLedger};
use super::selector::{select_account_by_strategy, AccountCandidate, RotationStrategy};
use super::types::{CachedMuseSession, MuseAccount};
use crate::config::Config;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub(super) struct MuseAccountEntry {
    pub(super) account: MuseAccount,
    pub(super) generation: u64,
    pub(super) session_generation: u64,
    pub(super) in_flight: usize,
    pub(super) quota: AccountQuotaState,
    pub(super) window: AccountVideoWindowStats,
    pub(super) cached_session: Option<CachedMuseSession>,
}

pub(super) struct MuseAccountPoolState {
    pub(super) entries: RwLock<Vec<MuseAccountEntry>>,
    pub(super) ledger: RwLock<Option<Arc<MuseVideoLedger>>>,
    pub(super) counter: AtomicUsize,
    pub(super) next_generation: AtomicU64,
    pub(super) next_session_generation: AtomicU64,
    pub(super) max_concurrent_per_account: AtomicUsize,
    pub(super) cooldown_secs: AtomicU64,
    pub(super) session_cache_ttl_secs: AtomicU64,
    pub(super) round_robin_enabled: AtomicBool,
    pub(super) rotation_strategy: AtomicU8,
    pub(super) pool_wait_timeout_secs: AtomicU64,
    pub(super) wait_lock: Mutex<()>,
    pub(super) wait_cv: Condvar,
}

/// RAII lease representing an active slot on a Muse account.
pub struct MuseAccountLease {
    account: MuseAccount,
    generation: u64,
    session_generation: u64,
    cached_session: Option<CachedMuseSession>,
    state: Arc<MuseAccountPoolState>,
}

impl MuseAccountLease {
    pub fn account_id(&self) -> &str {
        &self.account.id
    }

    pub fn account(&self) -> &MuseAccount {
        &self.account
    }

    pub fn session_generation(&self) -> u64 {
        self.session_generation
    }

    pub fn cached_session(&self) -> Option<&CachedMuseSession> {
        self.cached_session.as_ref()
    }

    /// Returns an account-scoped `Config` and whether a fresh cached session was applied.
    pub fn effective_config(&self, base: &Config) -> (Config, bool) {
        let mut cfg = self.account.apply_to_config(base);
        let ttl = self.state.session_cache_ttl_secs.load(Ordering::Relaxed);
        if let Some(ref cached) = self.cached_session {
            if cached.is_fresh(ttl) {
                cached.apply_to_config(&mut cfg);
                return (cfg, true);
            }
        }
        (cfg, false)
    }
}

impl Drop for MuseAccountLease {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.entries.write() {
            if let Some(entry) = guard
                .iter_mut()
                .find(|e| e.account.id == self.account.id && e.generation == self.generation)
            {
                entry.in_flight = entry.in_flight.saturating_sub(1);
            }
        }
        if let Ok(_wait_guard) = self.state.wait_lock.lock() {
            self.state.wait_cv.notify_one();
        }
    }
}

/// Thread-safe round-robin pool of Muse AI accounts with capability-scoped cooldowns.
#[derive(Clone)]
pub struct MuseAccountPool {
    pub(super) state: Arc<MuseAccountPoolState>,
}

impl MuseAccountPool {
    pub fn new(
        accounts: Vec<MuseAccount>,
        max_concurrent_per_account: usize,
        cooldown_secs: u64,
        session_cache_ttl_secs: u64,
    ) -> Self {
        let mut entries = Vec::with_capacity(accounts.len());
        let mut seen_ids = std::collections::HashSet::with_capacity(accounts.len());
        let mut seen_cookies = std::collections::HashSet::with_capacity(accounts.len());
        let mut gen_seq = 1u64;
        for (idx, raw) in accounts.into_iter().enumerate() {
            let norm = raw.normalized(idx);
            let cookie_dup = !norm.cookie.is_empty() && seen_cookies.contains(&norm.cookie);
            if !norm.has_credentials() || seen_ids.contains(&norm.id) || cookie_dup {
                continue;
            }
            seen_ids.insert(norm.id.clone());
            if !norm.cookie.is_empty() {
                seen_cookies.insert(norm.cookie.clone());
            }
            entries.push(MuseAccountEntry {
                account: norm,
                generation: gen_seq,
                session_generation: gen_seq,
                in_flight: 0,
                quota: AccountQuotaState::default(),
                window: AccountVideoWindowStats::default(),
                cached_session: None,
            });
            gen_seq += 1;
        }
        Self {
            state: Arc::new(MuseAccountPoolState {
                entries: RwLock::new(entries),
                ledger: RwLock::new(None),
                counter: AtomicUsize::new(0),
                next_generation: AtomicU64::new(gen_seq),
                next_session_generation: AtomicU64::new(gen_seq),
                max_concurrent_per_account: AtomicUsize::new(max_concurrent_per_account.max(1)),
                cooldown_secs: AtomicU64::new(cooldown_secs.max(1)),
                session_cache_ttl_secs: AtomicU64::new(session_cache_ttl_secs),
                round_robin_enabled: AtomicBool::new(true),
                rotation_strategy: AtomicU8::new(RotationStrategy::LeastLoadedRoundRobin as u8),
                pool_wait_timeout_secs: AtomicU64::new(180),
                wait_lock: Mutex::new(()),
                wait_cv: Condvar::new(),
            }),
        }
    }

    pub fn from_config(config: &Config) -> Self {
        let mut initial = config.museai_accounts.clone();
        if initial.is_empty() {
            if let Some(default_acc) = MuseAccount::from_config_default(config) {
                initial.push(default_acc);
            }
        }
        let pool = Self::new(
            initial,
            config.museai_max_concurrent_per_account,
            config.museai_account_cooldown_secs,
            config.museai_session_cache_ttl_secs,
        );
        pool.update_routing_policy(
            config.museai_round_robin_enabled,
            RotationStrategy::parse(&config.museai_rotation_strategy).unwrap_or_default(),
            config.museai_pool_wait_timeout_secs,
        );
        pool
    }

    /// Attaches a SQLite ledger and hydrates persisted cooldowns, region blocks, and 7-day clip stats.
    pub fn attach_ledger(&self, ledger: Arc<MuseVideoLedger>) {
        let now_inst = Instant::now();
        let now_epoch = current_unix_secs();
        let quotas = ledger.load_quota_states();
        let windows = ledger.window_stats_all(now_epoch);
        if let Ok(mut lg) = self.state.ledger.write() {
            *lg = Some(ledger);
        }
        if let Ok(mut guard) = self.state.entries.write() {
            for entry in guard.iter_mut() {
                if let Some(row) = quotas.get(&entry.account.id) {
                    entry.quota.hydrate_from_persisted(row, now_inst, now_epoch);
                }
                if let Some(w) = windows.get(&entry.account.id) {
                    entry.window = *w;
                }
            }
        }
    }

    pub(super) fn active_ledger(&self) -> Option<Arc<MuseVideoLedger>> {
        self.state.ledger.read().ok().and_then(|g| g.clone())
    }

    pub fn refresh_ledger_windows(&self) {
        let Some(ledger) = self.active_ledger() else {
            return;
        };
        let windows = ledger.window_stats_all(current_unix_secs());
        if let Ok(mut guard) = self.state.entries.write() {
            for entry in guard.iter_mut() {
                entry.window = windows.get(&entry.account.id).copied().unwrap_or_default();
            }
        }
    }

    pub fn update_limits(
        &self,
        max_concurrent_per_account: usize,
        cooldown_secs: u64,
        session_cache_ttl_secs: u64,
    ) {
        self.state
            .max_concurrent_per_account
            .store(max_concurrent_per_account.max(1), Ordering::Relaxed);
        self.state
            .cooldown_secs
            .store(cooldown_secs.max(1), Ordering::Relaxed);
        self.state
            .session_cache_ttl_secs
            .store(session_cache_ttl_secs, Ordering::Relaxed);
        self.notify_waiters();
    }

    pub fn update_routing_policy(
        &self,
        round_robin_enabled: bool,
        rotation_strategy: RotationStrategy,
        pool_wait_timeout_secs: u64,
    ) {
        self.state
            .round_robin_enabled
            .store(round_robin_enabled, Ordering::Relaxed);
        self.state
            .rotation_strategy
            .store(rotation_strategy as u8, Ordering::Relaxed);
        self.state
            .pool_wait_timeout_secs
            .store(pool_wait_timeout_secs.max(1), Ordering::Relaxed);
        self.notify_waiters();
    }

    pub fn round_robin_enabled(&self) -> bool {
        self.state.round_robin_enabled.load(Ordering::Relaxed)
    }

    pub fn rotation_strategy(&self) -> RotationStrategy {
        RotationStrategy::from_u8(self.state.rotation_strategy.load(Ordering::Relaxed))
    }

    pub fn pool_wait_timeout_secs(&self) -> u64 {
        self.state.pool_wait_timeout_secs.load(Ordering::Relaxed)
    }

    pub(super) fn notify_waiters(&self) {
        if let Ok(_wait_guard) = self.state.wait_lock.lock() {
            self.state.wait_cv.notify_all();
        }
    }

    fn specific_account_waitable(
        &self,
        account_id: &str,
        capability: PoolCapability,
        now: Instant,
    ) -> bool {
        self.state
            .entries
            .read()
            .map(|e| {
                e.iter().any(|item| {
                    item.account.id == account_id
                        && item.account.enabled
                        && item.account.has_credentials()
                        && item.quota.is_eligible_for(capability, now)
                })
            })
            .unwrap_or(false)
    }

    pub fn unexcluded_healthy_account_count(&self, exclude_ids: &[&str]) -> usize {
        self.unexcluded_eligible_account_count(exclude_ids, PoolCapability::Chat)
    }

    pub fn unexcluded_eligible_account_count(
        &self,
        exclude_ids: &[&str],
        capability: PoolCapability,
    ) -> usize {
        let now = Instant::now();
        self.state
            .entries
            .read()
            .map(|e| {
                e.iter()
                    .filter(|item| {
                        item.account.enabled
                            && item.account.has_credentials()
                            && item.quota.is_eligible_for(capability, now)
                            && !exclude_ids.contains(&item.account.id.as_str())
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    pub fn acquire_with_wait(
        &self,
        exclude_ids: &[&str],
        specific_id: Option<&str>,
        timeout: Duration,
    ) -> std::io::Result<MuseAccountLease> {
        self.acquire_with_wait_for_capability(
            exclude_ids,
            specific_id,
            PoolCapability::Chat,
            timeout,
        )
    }

    /// Waits up to `timeout` for a capability-eligible account lease.
    pub fn acquire_with_wait_for_capability(
        &self,
        exclude_ids: &[&str],
        specific_id: Option<&str>,
        capability: PoolCapability,
        timeout: Duration,
    ) -> std::io::Result<MuseAccountLease> {
        let try_acquire = || {
            if let Some(acc_id) = specific_id {
                self.acquire_specific_account_for_capability(acc_id, capability)
            } else {
                self.acquire_next_account_for_capability(exclude_ids, capability)
            }
        };

        if let Some(lease) = try_acquire() {
            return Ok(lease);
        }

        let deadline = Instant::now() + timeout;
        let mut guard = self
            .state
            .wait_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(lease) = try_acquire() {
                return Ok(lease);
            }
            let now = Instant::now();
            if let Some(acc_id) = specific_id {
                if !self.specific_account_waitable(acc_id, capability, now) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("Muse account '{acc_id}' is unavailable, disabled, or on cooldown"),
                    ));
                }
            } else if self.unexcluded_eligible_account_count(exclude_ids, capability) == 0 {
                let msg = if self.eligible_account_count(capability) == 0 {
                    if capability == PoolCapability::Video && self.healthy_account_count() > 0 {
                        "All Muse accounts have reached their 7-day video limit, region block, or video cooldown"
                    } else {
                        "All Muse accounts are disabled or on cooldown"
                    }
                } else {
                    "No remaining unexcluded healthy Muse accounts available"
                };
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    msg,
                ));
            }
            if now >= deadline {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "All Muse accounts are currently at max concurrency; retry shortly",
                ));
            }
            let remaining = deadline.saturating_duration_since(now);
            let wait_for = remaining.min(Duration::from_millis(250));
            let (next_guard, _) = self
                .state
                .wait_cv
                .wait_timeout(guard, wait_for)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next_guard;
        }
    }

    pub fn max_concurrent_per_account(&self) -> usize {
        self.state
            .max_concurrent_per_account
            .load(Ordering::Relaxed)
    }

    pub fn session_cache_ttl_secs(&self) -> u64 {
        self.state.session_cache_ttl_secs.load(Ordering::Relaxed)
    }

    pub fn account_count(&self) -> usize {
        self.state.entries.read().map(|e| e.len()).unwrap_or(0)
    }

    pub fn has_enabled_accounts(&self) -> bool {
        self.state
            .entries
            .read()
            .map(|e| {
                e.iter()
                    .any(|item| item.account.enabled && item.account.has_credentials())
            })
            .unwrap_or(false)
    }

    pub fn eligible_account_count(&self, capability: PoolCapability) -> usize {
        let now = Instant::now();
        self.state
            .entries
            .read()
            .map(|e| {
                e.iter()
                    .filter(|item| {
                        item.account.enabled
                            && item.account.has_credentials()
                            && item.quota.is_eligible_for(capability, now)
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    pub fn healthy_account_count(&self) -> usize {
        self.eligible_account_count(PoolCapability::Chat)
    }

    pub fn video_eligible_account_count(&self) -> usize {
        self.eligible_account_count(PoolCapability::Video)
    }

    pub fn cooldown_count(&self) -> usize {
        let now = Instant::now();
        self.state
            .entries
            .read()
            .map(|e| {
                e.iter()
                    .filter(|item| item.quota.is_on_global_cooldown(now))
                    .count()
            })
            .unwrap_or(0)
    }

    pub fn video_cooldown_count(&self) -> usize {
        let now = Instant::now();
        self.state
            .entries
            .read()
            .map(|e| {
                e.iter()
                    .filter(|item| item.quota.is_on_video_cooldown(now))
                    .count()
            })
            .unwrap_or(0)
    }

    pub fn video_region_blocked_count(&self) -> usize {
        self.state
            .entries
            .read()
            .map(|e| {
                e.iter()
                    .filter(|item| item.quota.video_region_blocked)
                    .count()
            })
            .unwrap_or(0)
    }

    pub fn total_in_flight(&self) -> usize {
        self.state
            .entries
            .read()
            .map(|e| e.iter().map(|item| item.in_flight).sum())
            .unwrap_or(0)
    }

    pub fn total_capacity(&self) -> usize {
        let max_per = self.max_concurrent_per_account();
        self.healthy_account_count().saturating_mul(max_per)
    }

    pub fn acquire_next_account(&self, exclude_ids: &[&str]) -> Option<MuseAccountLease> {
        self.acquire_next_account_for_capability(exclude_ids, PoolCapability::Chat)
    }

    pub fn acquire_next_account_for_capability(
        &self,
        exclude_ids: &[&str],
        capability: PoolCapability,
    ) -> Option<MuseAccountLease> {
        let max_per = self.max_concurrent_per_account();
        let now = Instant::now();
        let mut guard = self.state.entries.write().ok()?;
        let len = guard.len();
        if len == 0 {
            return None;
        }
        for entry in guard.iter_mut() {
            entry.quota.clear_expired(now);
        }
        let round_robin_enabled = self.round_robin_enabled();
        let strategy = self.rotation_strategy();
        let start = if round_robin_enabled {
            self.state.counter.load(Ordering::Relaxed) % len
        } else {
            0
        };
        let is_video = capability == PoolCapability::Video;
        let selected_idx = select_account_by_strategy(
            len,
            start,
            max_per,
            round_robin_enabled,
            strategy,
            exclude_ids,
            |idx| {
                let entry = &guard[idx];
                AccountCandidate {
                    id: entry.account.id.as_str(),
                    enabled: entry.account.enabled,
                    has_credentials: entry.account.has_credentials(),
                    on_cooldown: !entry.quota.is_eligible_for(capability, now),
                    in_flight: entry.in_flight,
                    clips_7d: if is_video { entry.window.clips_7d } else { 0 },
                }
            },
        )?;
        if round_robin_enabled {
            self.state
                .counter
                .store((selected_idx + 1) % len, Ordering::Relaxed);
        }
        let entry = &mut guard[selected_idx];
        entry.in_flight += 1;
        Some(MuseAccountLease {
            account: entry.account.clone(),
            generation: entry.generation,
            session_generation: entry.session_generation,
            cached_session: entry.cached_session.clone(),
            state: Arc::clone(&self.state),
        })
    }

    pub fn acquire_specific_account(&self, account_id: &str) -> Option<MuseAccountLease> {
        self.acquire_specific_account_for_capability(account_id, PoolCapability::Chat)
    }

    pub fn acquire_specific_account_for_capability(
        &self,
        account_id: &str,
        capability: PoolCapability,
    ) -> Option<MuseAccountLease> {
        let max_per = self.max_concurrent_per_account();
        let now = Instant::now();
        let mut guard = self.state.entries.write().ok()?;
        let entry = guard
            .iter_mut()
            .find(|e| e.account.id == account_id && e.account.enabled)?;
        if !entry.account.has_credentials() {
            return None;
        }
        entry.quota.clear_expired(now);
        if !entry.quota.is_eligible_for(capability, now) || entry.in_flight >= max_per {
            return None;
        }
        entry.in_flight += 1;
        Some(MuseAccountLease {
            account: entry.account.clone(),
            generation: entry.generation,
            session_generation: entry.session_generation,
            cached_session: entry.cached_session.clone(),
            state: Arc::clone(&self.state),
        })
    }
}
