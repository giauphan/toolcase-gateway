//! Thread-safe round-robin pool coordinator for Muse AI accounts.

use super::selector::{select_account_by_strategy, AccountCandidate, RotationStrategy};
use super::types::{CachedMuseSession, MuseAccount, MuseAccountSummary};
use crate::config::Config;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
struct MuseAccountEntry {
    account: MuseAccount,
    generation: u64,
    session_generation: u64,
    in_flight: usize,
    cooldown_until: Option<Instant>,
    last_error: Option<String>,
    cached_session: Option<CachedMuseSession>,
}

struct MuseAccountPoolState {
    entries: RwLock<Vec<MuseAccountEntry>>,
    counter: AtomicUsize,
    next_generation: AtomicU64,
    next_session_generation: AtomicU64,
    max_concurrent_per_account: AtomicUsize,
    cooldown_secs: AtomicU64,
    session_cache_ttl_secs: AtomicU64,
    round_robin_enabled: AtomicBool,
    rotation_strategy: AtomicU8,
    pool_wait_timeout_secs: AtomicU64,
    wait_lock: Mutex<()>,
    wait_cv: Condvar,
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

/// Thread-safe round-robin pool of Muse AI accounts with per-account concurrency limits and cooldowns.
#[derive(Clone)]
pub struct MuseAccountPool {
    state: Arc<MuseAccountPoolState>,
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
                cooldown_until: None,
                last_error: None,
                cached_session: None,
            });
            gen_seq += 1;
        }
        Self {
            state: Arc::new(MuseAccountPoolState {
                entries: RwLock::new(entries),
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
        if let Ok(_wait_guard) = self.state.wait_lock.lock() {
            self.state.wait_cv.notify_all();
        }
    }

    /// Updates round-robin rotation policy and pool concurrency wait timeout atomically.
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
        if let Ok(_wait_guard) = self.state.wait_lock.lock() {
            self.state.wait_cv.notify_all();
        }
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

    fn notify_waiters(&self) {
        if let Ok(_wait_guard) = self.state.wait_lock.lock() {
            self.state.wait_cv.notify_all();
        }
    }

    fn specific_account_waitable(&self, account_id: &str, now: Instant) -> bool {
        self.state
            .entries
            .read()
            .map(|e| {
                e.iter().any(|item| {
                    item.account.id == account_id
                        && item.account.enabled
                        && item.account.has_credentials()
                        && item.cooldown_until.map_or(true, |until| until <= now)
                })
            })
            .unwrap_or(false)
    }

    pub fn unexcluded_healthy_account_count(&self, exclude_ids: &[&str]) -> usize {
        let now = Instant::now();
        self.state
            .entries
            .read()
            .map(|e| {
                e.iter()
                    .filter(|item| {
                        item.account.enabled
                            && item.account.has_credentials()
                            && item.cooldown_until.map_or(true, |until| until <= now)
                            && !exclude_ids.contains(&item.account.id.as_str())
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    /// Wait up to `timeout` for a lease using a condition variable instead of busy-polling.
    pub fn acquire_with_wait(
        &self,
        exclude_ids: &[&str],
        specific_id: Option<&str>,
        timeout: Duration,
    ) -> std::io::Result<MuseAccountLease> {
        let try_acquire = || {
            if let Some(acc_id) = specific_id {
                self.acquire_specific_account(acc_id)
            } else {
                self.acquire_next_account(exclude_ids)
            }
        };

        // Fast path: uncontended acquisition without touching wait_lock.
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
            // Check capacity while holding wait_lock so a concurrent lease Drop
            // cannot notify between the failed check and wait_timeout.
            if let Some(lease) = try_acquire() {
                return Ok(lease);
            }
            let now = Instant::now();
            if let Some(acc_id) = specific_id {
                if !self.specific_account_waitable(acc_id, now) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("Muse account '{acc_id}' is unavailable, disabled, or on cooldown"),
                    ));
                }
            } else if self.unexcluded_healthy_account_count(exclude_ids) == 0 {
                let msg = if self.healthy_account_count() == 0 {
                    "All Muse accounts are disabled or on cooldown"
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

    pub fn healthy_account_count(&self) -> usize {
        let now = Instant::now();
        self.state
            .entries
            .read()
            .map(|e| {
                e.iter()
                    .filter(|item| {
                        item.account.enabled
                            && item.account.has_credentials()
                            && item.cooldown_until.map_or(true, |until| until <= now)
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    pub fn cooldown_count(&self) -> usize {
        let now = Instant::now();
        self.state
            .entries
            .read()
            .map(|e| {
                e.iter()
                    .filter(|item| item.cooldown_until.is_some_and(|until| until > now))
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

    /// Acquires the least-loaded healthy account, breaking ties by round-robin rotation.
    pub fn acquire_next_account(&self, exclude_ids: &[&str]) -> Option<MuseAccountLease> {
        let max_per = self.max_concurrent_per_account();
        let now = Instant::now();
        let mut guard = self.state.entries.write().ok()?;
        let len = guard.len();
        if len == 0 {
            return None;
        }
        for entry in guard.iter_mut() {
            if let Some(until) = entry.cooldown_until {
                if until <= now {
                    entry.cooldown_until = None;
                }
            }
        }
        let round_robin_enabled = self.round_robin_enabled();
        let strategy = self.rotation_strategy();
        let start = if round_robin_enabled {
            self.state.counter.load(Ordering::Relaxed) % len
        } else {
            0
        };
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
                    on_cooldown: entry.cooldown_until.is_some_and(|until| until > now),
                    in_flight: entry.in_flight,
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

    /// Acquires a specific account (used for `reply_thread_id` CVM affinity).
    pub fn acquire_specific_account(&self, account_id: &str) -> Option<MuseAccountLease> {
        let max_per = self.max_concurrent_per_account();
        let now = Instant::now();
        let mut guard = self.state.entries.write().ok()?;
        let entry = guard
            .iter_mut()
            .find(|e| e.account.id == account_id && e.account.enabled)?;
        if !entry.account.has_credentials() {
            return None;
        }
        if let Some(until) = entry.cooldown_until {
            if until <= now {
                entry.cooldown_until = None;
            } else {
                return None;
            }
        }
        if entry.in_flight >= max_per {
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
                entry.last_error = None;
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
        let mut changed = false;
        if let Ok(mut guard) = self.state.entries.write() {
            if let Some(entry) = guard.iter_mut().find(|e| e.account.id == account_id) {
                entry.cooldown_until = Some(until);
                entry.cached_session = None;
                entry.last_error = Some(reason.chars().take(240).collect());
                changed = true;
            }
        }
        if changed {
            self.notify_waiters();
        }
    }

    pub fn clear_cooldown(&self, account_id: Option<&str>) {
        let mut changed = false;
        if let Ok(mut guard) = self.state.entries.write() {
            for entry in guard.iter_mut() {
                if account_id.map_or(true, |id| entry.account.id == id) {
                    entry.cooldown_until = None;
                    entry.last_error = None;
                    changed = true;
                }
            }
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
                    entry.cooldown_until = None;
                }
                updated = true;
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
            self.notify_waiters();
        }
        removed
    }

    /// Upserts accounts into the pool. Returns the number of newly added accounts.
    pub fn upsert_accounts(&self, new_accounts: Vec<MuseAccount>) -> usize {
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
                    // Preserve unique cookie identity across distinct pool entries.
                    continue;
                }
            }
            let existing_pos = by_id.or(by_cookie);
            if let Some(pos) = existing_pos {
                let existing = &mut guard[pos];
                // Preserve existing entry identity (and active lease affinity) when matched by cookie.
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
                }
                if session_inputs_changed {
                    existing.session_generation = self
                        .state
                        .next_session_generation
                        .fetch_add(1, Ordering::Relaxed);
                }
                existing.account = norm;
                existing.cooldown_until = None;
                existing.cached_session = None;
                existing.last_error = None;
            } else {
                let gen_id = self.state.next_generation.fetch_add(1, Ordering::Relaxed);
                let session_gen_id = self
                    .state
                    .next_session_generation
                    .fetch_add(1, Ordering::Relaxed);
                guard.push(MuseAccountEntry {
                    account: norm,
                    generation: gen_id,
                    session_generation: session_gen_id,
                    in_flight: 0,
                    cooldown_until: None,
                    last_error: None,
                    cached_session: None,
                });
                added += 1;
            }
        }
        drop(guard);
        self.notify_waiters();
        added
    }

    /// Synchronizes the legacy `"default"` account from single-account `Config` fields.
    pub fn upsert_default_from_config(&self, config: &Config) {
        if let Some(default_acc) = MuseAccount::from_config_default(config) {
            self.upsert_accounts(vec![default_acc]);
        }
    }

    /// Resolves an effective `Config` (including fresh cached session) for a specific account ID.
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

    /// Returns effective `Config` snapshots for all enabled credentialed accounts in the pool.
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
                    e.cooldown_until,
                    e.last_error.as_ref(),
                    now,
                )
            })
            .collect()
    }
}
