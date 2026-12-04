//! Per-peer login failure tracking with bounded global concurrency and saturated overflow budget.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub(super) type MonoClock = Arc<dyn Fn() -> Instant + Send + Sync>;

pub(super) const MAX_RATE_LIMIT_IPS: usize = 1024;
pub(super) const MAX_GLOBAL_IN_FLIGHT_AUTH: usize = 64;
pub(super) const LOGIN_WINDOW_SECS: u64 = 300;
pub(super) const MAX_LOGIN_FAILURES: u32 = 10;
const OVERFLOW_STRIPES: usize = 64;

fn overflow_stripe_index(peer_key: &str) -> usize {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in peer_key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    (hash as usize) % OVERFLOW_STRIPES
}

#[derive(Clone, Debug)]
struct LoginRateEntry {
    failures: u32,
    in_flight: u32,
    window_start: Instant,
}

impl LoginRateEntry {
    fn new(now: Instant) -> Self {
        Self {
            failures: 0,
            in_flight: 0,
            window_start: now,
        }
    }
}

struct RateLimitTable {
    active_in_flight: usize,
    entries: HashMap<String, LoginRateEntry>,
    overflow_stripes: [LoginRateEntry; OVERFLOW_STRIPES],
}

impl RateLimitTable {
    fn new(now: Instant) -> Self {
        Self {
            active_in_flight: 0,
            entries: HashMap::new(),
            overflow_stripes: std::array::from_fn(|_| LoginRateEntry::new(now)),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum AttemptOutcome {
    Success,
    Failure,
    Neutral,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum GuardSlot {
    Peer,
    Overflow(usize),
}

/// RAII reservation ensuring concurrent login/password checks consume bounded capacity
/// before password hashing runs.
pub struct LoginAttemptGuard<'a> {
    limiter: &'a LoginRateLimiter,
    peer_key: String,
    slot: GuardSlot,
    finalized: bool,
}

impl LoginAttemptGuard<'_> {
    pub fn commit_success(mut self) {
        self.finalized = true;
        self.limiter
            .finish(&self.peer_key, self.slot, AttemptOutcome::Success);
    }

    pub fn commit_failure(mut self) {
        self.finalized = true;
        self.limiter
            .finish(&self.peer_key, self.slot, AttemptOutcome::Failure);
    }

    /// Releases the reservation without counting a failed attempt (used on storage outages).
    pub fn release_neutral(mut self) {
        self.finalized = true;
        self.limiter
            .finish(&self.peer_key, self.slot, AttemptOutcome::Neutral);
    }
}

impl Drop for LoginAttemptGuard<'_> {
    fn drop(&mut self) {
        if !self.finalized {
            self.limiter
                .finish(&self.peer_key, self.slot, AttemptOutcome::Failure);
        }
    }
}

fn reserve_entry_slot(entry: &mut LoginRateEntry, now: Instant) -> Result<(), u64> {
    if now.saturating_duration_since(entry.window_start).as_secs() >= LOGIN_WINDOW_SECS {
        entry.failures = 0;
        entry.window_start = now;
    }
    if entry.failures >= MAX_LOGIN_FAILURES {
        let elapsed = now.saturating_duration_since(entry.window_start).as_secs();
        return Err(LOGIN_WINDOW_SECS.saturating_sub(elapsed).max(1));
    }
    if entry.failures.saturating_add(entry.in_flight) >= MAX_LOGIN_FAILURES {
        return Err(1);
    }
    entry.in_flight = entry.in_flight.saturating_add(1);
    Ok(())
}

fn finish_entry_slot(entry: &mut LoginRateEntry, outcome: AttemptOutcome, now: Instant) -> bool {
    entry.in_flight = entry.in_flight.saturating_sub(1);
    match outcome {
        AttemptOutcome::Success => {
            entry.failures = 0;
            entry.in_flight == 0
        }
        AttemptOutcome::Failure => {
            if entry.failures == 0
                || now.saturating_duration_since(entry.window_start).as_secs() >= LOGIN_WINDOW_SECS
            {
                entry.failures = 1;
                entry.window_start = now;
            } else {
                entry.failures = entry.failures.saturating_add(1);
            }
            false
        }
        AttemptOutcome::Neutral => false,
    }
}

pub(super) struct LoginRateLimiter {
    table: Mutex<RateLimitTable>,
    clock: MonoClock,
}

impl LoginRateLimiter {
    pub(super) fn with_clock(clock: MonoClock) -> Self {
        let now = clock();
        Self {
            table: Mutex::new(RateLimitTable::new(now)),
            clock,
        }
    }

    /// Reserves an authentication verification slot using monotonic time and bounded capacity.
    pub(super) fn acquire(&self, peer_key: &str) -> Result<LoginAttemptGuard<'_>, u64> {
        let now = (self.clock)();
        let Ok(mut guard) = self.table.lock() else {
            return Err(1);
        };

        guard.entries.retain(|_, e| {
            e.in_flight > 0
                || now.saturating_duration_since(e.window_start).as_secs() < LOGIN_WINDOW_SECS
        });

        if guard.active_in_flight >= MAX_GLOBAL_IN_FLIGHT_AUTH {
            return Err(1);
        }

        let slot = if let Some(entry) = guard.entries.get_mut(peer_key) {
            reserve_entry_slot(entry, now)?;
            GuardSlot::Peer
        } else {
            // Reclaim only zero-failure idle records; preserve every unexpired failure count.
            if guard.entries.len() >= MAX_RATE_LIMIT_IPS {
                if let Some(oldest) = guard
                    .entries
                    .iter()
                    .filter(|(_, e)| e.in_flight == 0 && e.failures == 0)
                    .min_by_key(|(_, e)| e.window_start)
                    .map(|(k, _)| k.clone())
                {
                    guard.entries.remove(&oldest);
                }
            }
            let stripe = overflow_stripe_index(peer_key);
            let stripe_entry = &mut guard.overflow_stripes[stripe];
            if now
                .saturating_duration_since(stripe_entry.window_start)
                .as_secs()
                >= LOGIN_WINDOW_SECS
            {
                stripe_entry.failures = 0;
                stripe_entry.window_start = now;
            }
            let stripe_active = stripe_entry.failures > 0 || stripe_entry.in_flight > 0;
            if guard.entries.len() < MAX_RATE_LIMIT_IPS && !stripe_active {
                let mut entry = LoginRateEntry::new(now);
                entry.in_flight = 1;
                guard.entries.insert(peer_key.to_string(), entry);
                GuardSlot::Peer
            } else {
                // Keep enforcing an active overflow lockout/budget until its window expires,
                // or use the striped overflow budget when the tracked table is full.
                reserve_entry_slot(&mut guard.overflow_stripes[stripe], now)?;
                GuardSlot::Overflow(stripe)
            }
        };
        guard.active_in_flight = guard.active_in_flight.saturating_add(1);

        Ok(LoginAttemptGuard {
            limiter: self,
            peer_key: peer_key.to_string(),
            slot,
            finalized: false,
        })
    }

    fn finish(&self, peer_key: &str, slot: GuardSlot, outcome: AttemptOutcome) {
        let now = (self.clock)();
        let Ok(mut guard) = self.table.lock() else {
            return;
        };
        guard.active_in_flight = guard.active_in_flight.saturating_sub(1);
        match slot {
            GuardSlot::Peer => {
                if let Some(entry) = guard.entries.get_mut(peer_key) {
                    if finish_entry_slot(entry, outcome, now) {
                        guard.entries.remove(peer_key);
                    }
                }
            }
            GuardSlot::Overflow(stripe) => {
                // Keep accumulated stripe failures intact when another peer succeeds.
                let overflow_outcome = match outcome {
                    AttemptOutcome::Success => AttemptOutcome::Neutral,
                    other => other,
                };
                finish_entry_slot(&mut guard.overflow_stripes[stripe], overflow_outcome, now);
            }
        }
    }
}
