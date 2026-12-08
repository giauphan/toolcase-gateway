//! Token-bucket and per-client dual-tier bucket state.

use super::policy::{RateLimitConfig, RateLimitDecision, RateLimitTier};
use std::time::Instant;

pub(super) const IDLE_EVICT_SECS: u64 = 600;

#[derive(Clone, Debug)]
pub(super) struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucket {
    pub(super) fn new(burst: u32, now: Instant) -> Self {
        Self {
            tokens: f64::from(burst.max(1)),
            last_refill: now,
        }
    }

    fn refilled_tokens(&self, rpm: u32, burst: u32, now: Instant) -> f64 {
        let cap = f64::from(burst.max(1));
        let rate_per_sec = f64::from(rpm.max(1)) / 60.0;
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        (self.tokens + elapsed * rate_per_sec).min(cap)
    }

    pub(super) fn is_full_at(&self, rpm: u32, burst: u32, now: Instant) -> bool {
        let cap = f64::from(burst.max(1));
        self.refilled_tokens(rpm, burst, now) >= cap
    }

    pub(super) fn take(
        &mut self,
        rpm: u32,
        burst: u32,
        now: Instant,
        scope: &'static str,
    ) -> RateLimitDecision {
        let rpm = rpm.max(1);
        let cap = f64::from(burst.max(1));
        let rate_per_sec = f64::from(rpm) / 60.0;
        if now > self.last_refill {
            self.tokens = self.refilled_tokens(rpm, burst, now);
            self.last_refill = now;
        }

        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            let remaining = self.tokens.floor().max(0.0) as u32;
            let deficit = (cap - self.tokens).max(0.0);
            let reset_secs = (deficit / rate_per_sec).ceil().max(1.0) as u64;
            RateLimitDecision::Allowed {
                limit: rpm,
                remaining,
                reset_secs,
            }
        } else {
            let needed = (1.0 - self.tokens).max(0.0);
            let retry_after_secs = (needed / rate_per_sec).ceil().max(1.0) as u64;
            RateLimitDecision::Limited {
                limit: rpm,
                retry_after_secs,
                scope,
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct ClientBuckets {
    general: TokenBucket,
    generation: TokenBucket,
    last_seen: Instant,
}

impl ClientBuckets {
    pub(super) fn new(cfg: RateLimitConfig, now: Instant) -> Self {
        Self {
            general: TokenBucket::new(cfg.general_burst, now),
            generation: TokenBucket::new(cfg.generation_burst, now),
            last_seen: now,
        }
    }

    pub(super) fn is_evictable_at(&self, cfg: RateLimitConfig, now: Instant) -> bool {
        now.saturating_duration_since(self.last_seen).as_secs() >= IDLE_EVICT_SECS
            && self
                .general
                .is_full_at(cfg.general_rpm, cfg.general_burst, now)
            && self
                .generation
                .is_full_at(cfg.generation_rpm, cfg.generation_burst, now)
    }

    pub(super) fn take(
        &mut self,
        tier: RateLimitTier,
        cfg: RateLimitConfig,
        now: Instant,
    ) -> RateLimitDecision {
        if now > self.last_seen {
            self.last_seen = now;
        }
        match tier {
            RateLimitTier::Bypass => RateLimitDecision::Allowed {
                limit: cfg.general_rpm,
                remaining: cfg.general_burst,
                reset_secs: 1,
            },
            RateLimitTier::General => {
                self.general
                    .take(cfg.general_rpm, cfg.general_burst, now, "general")
            }
            RateLimitTier::Generation => {
                self.generation
                    .take(cfg.generation_rpm, cfg.generation_burst, now, "generation")
            }
        }
    }
}
