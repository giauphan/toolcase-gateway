//! Sharded, bounded-memory per-client two-tier token-bucket API rate limiter.

mod bucket;
mod policy;

pub use policy::{
    classify_route, classify_route_with_auth, extract_client_ip, extract_scoped_rate_limit_key,
    RateLimitConfig, RateLimitDecision, RateLimitStats, RateLimitTier,
    DEFAULT_API_RATE_LIMIT_BURST, DEFAULT_API_RATE_LIMIT_RPM, DEFAULT_GENERATION_RATE_LIMIT_BURST,
    DEFAULT_GENERATION_RATE_LIMIT_RPM,
};

use bucket::ClientBuckets;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const NUM_SHARDS: usize = 16;
const MAX_CLIENTS_PER_SHARD: usize = 256; // 16 * 256 = 4,096 total tracked clients
const OVERFLOW_STRIPES_PER_SHARD: usize = 4; // 16 * 4 = 64 total overflow stripes

pub type MonoClock = Arc<dyn Fn() -> Instant + Send + Sync>;

struct ShardTable {
    clients: HashMap<String, ClientBuckets>,
    overflow_stripes: [ClientBuckets; OVERFLOW_STRIPES_PER_SHARD],
}

impl ShardTable {
    fn new(cfg: RateLimitConfig, now: Instant) -> Self {
        Self {
            clients: HashMap::with_capacity(32),
            overflow_stripes: std::array::from_fn(|_| ClientBuckets::new(cfg, now)),
        }
    }
}

fn fnv1a_hash(key: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Thread-safe, 16-shard bounded-memory per-client API traffic rate limiter.
pub struct TrafficRateLimiter {
    config: RateLimitConfig,
    shards: [Mutex<ShardTable>; NUM_SHARDS],
    clock: MonoClock,
    total_rejected: AtomicU64,
}

impl TrafficRateLimiter {
    pub fn new(config: RateLimitConfig) -> Self {
        Self::with_clock(config, Arc::new(Instant::now))
    }

    pub fn with_clock(config: RateLimitConfig, clock: MonoClock) -> Self {
        let config = config.normalized();
        let now = clock();
        Self {
            config,
            shards: std::array::from_fn(|_| Mutex::new(ShardTable::new(config, now))),
            clock,
            total_rejected: AtomicU64::new(0),
        }
    }

    pub fn check(&self, client_key: &str, tier: RateLimitTier) -> RateLimitDecision {
        if !self.config.enabled || tier == RateLimitTier::Bypass {
            return RateLimitDecision::Allowed {
                limit: self.config.general_rpm,
                remaining: self.config.general_burst,
                reset_secs: 1,
            };
        }

        let hash = fnv1a_hash(client_key);
        let shard_idx = (hash as usize) % NUM_SHARDS;
        let mut guard = self.shards[shard_idx]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = (self.clock)();

        let decision = if let Some(entry) = guard.clients.get_mut(client_key) {
            entry.take(tier, self.config, now)
        } else {
            if guard.clients.len() >= MAX_CLIENTS_PER_SHARD {
                let cfg = self.config;
                guard
                    .clients
                    .retain(|_, entry| !entry.is_evictable_at(cfg, now));
            }
            if guard.clients.len() < MAX_CLIENTS_PER_SHARD {
                let mut entry = ClientBuckets::new(self.config, now);
                let dec = entry.take(tier, self.config, now);
                guard.clients.insert(client_key.to_string(), entry);
                dec
            } else {
                let stripe = ((hash >> 8) as usize) % OVERFLOW_STRIPES_PER_SHARD;
                guard.overflow_stripes[stripe].take(tier, self.config, now)
            }
        };

        if matches!(decision, RateLimitDecision::Limited { .. }) {
            self.total_rejected.fetch_add(1, Ordering::Relaxed);
        }
        decision
    }

    pub fn stats(&self) -> RateLimitStats {
        let tracked_clients: usize = self
            .shards
            .iter()
            .map(|shard| {
                shard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clients
                    .len()
            })
            .sum();
        RateLimitStats {
            enabled: self.config.enabled,
            general_rpm: self.config.general_rpm,
            general_burst: self.config.general_burst,
            generation_rpm: self.config.generation_rpm,
            generation_burst: self.config.generation_burst,
            tracked_clients,
            total_rejected: self.total_rejected.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::sync::atomic::AtomicU64;
    use std::time::Duration;

    fn mock_clock(start: Instant) -> (MonoClock, Arc<AtomicU64>) {
        let offset_ms = Arc::new(AtomicU64::new(0));
        let offset_clone = Arc::clone(&offset_ms);
        let clock: MonoClock =
            Arc::new(move || start + Duration::from_millis(offset_clone.load(Ordering::Acquire)));
        (clock, offset_ms)
    }

    #[test]
    fn token_bucket_enforces_burst_and_refills_deterministically() {
        let (clock, offset_ms) = mock_clock(Instant::now());
        let cfg = RateLimitConfig {
            enabled: true,
            general_rpm: 60,
            general_burst: 3,
            generation_rpm: 6,
            generation_burst: 2,
        };
        let limiter = TrafficRateLimiter::with_clock(cfg, clock);

        assert!(matches!(
            limiter.check("203.0.113.10", RateLimitTier::General),
            RateLimitDecision::Allowed { remaining: 2, .. }
        ));
        assert!(matches!(
            limiter.check("203.0.113.10", RateLimitTier::General),
            RateLimitDecision::Allowed { remaining: 1, .. }
        ));
        assert!(matches!(
            limiter.check("203.0.113.10", RateLimitTier::General),
            RateLimitDecision::Allowed { remaining: 0, .. }
        ));
        assert!(matches!(
            limiter.check("203.0.113.10", RateLimitTier::General),
            RateLimitDecision::Limited {
                limit: 60,
                retry_after_secs: 1,
                scope: "general"
            }
        ));
        assert_eq!(limiter.stats().total_rejected, 1);

        offset_ms.store(1000, Ordering::Release);
        assert!(matches!(
            limiter.check("203.0.113.10", RateLimitTier::General),
            RateLimitDecision::Allowed { remaining: 0, .. }
        ));
    }

    #[test]
    fn generation_tier_is_isolated_from_general_polling_tier() {
        let (clock, _) = mock_clock(Instant::now());
        let cfg = RateLimitConfig {
            enabled: true,
            general_rpm: 120,
            general_burst: 5,
            generation_rpm: 6,
            generation_burst: 1,
        };
        let limiter = TrafficRateLimiter::with_clock(cfg, clock);

        assert!(matches!(
            limiter.check("198.51.100.5", RateLimitTier::Generation),
            RateLimitDecision::Allowed { .. }
        ));
        assert!(matches!(
            limiter.check("198.51.100.5", RateLimitTier::Generation),
            RateLimitDecision::Limited {
                scope: "generation",
                ..
            }
        ));
        assert!(matches!(
            limiter.check("198.51.100.5", RateLimitTier::General),
            RateLimitDecision::Allowed { .. }
        ));
    }

    #[test]
    fn overflow_stripes_bound_memory_under_ip_flood() {
        let (clock, _) = mock_clock(Instant::now());
        let cfg = RateLimitConfig {
            enabled: true,
            general_rpm: 60,
            general_burst: 2,
            generation_rpm: 6,
            generation_burst: 1,
        };
        let limiter = TrafficRateLimiter::with_clock(cfg, clock);

        let total_cap = NUM_SHARDS * MAX_CLIENTS_PER_SHARD;
        for i in 0..(total_cap + 1000) {
            let ip = format!("10.{}.{}.{}", (i >> 16) & 255, (i >> 8) & 255, i & 255);
            let _ = limiter.check(&ip, RateLimitTier::General);
        }
        assert!(limiter.stats().tracked_clients <= total_cap);
        assert!(limiter.stats().total_rejected > 0);
    }

    #[test]
    fn extract_client_ip_only_trusts_forwarded_headers_from_loopback() {
        let loopback: SocketAddr = "127.0.0.1:54321".parse().expect("loopback addr");
        let public: SocketAddr = "203.0.113.9:54321".parse().expect("public addr");
        let headers = vec![(
            "X-Forwarded-For".to_string(),
            "203.0.113.99, 198.51.100.42".to_string(),
        )];

        assert_eq!(
            extract_client_ip(Some(loopback), &headers, false),
            "127.0.0.1"
        );
        assert_eq!(
            extract_client_ip(Some(loopback), &headers, true),
            "198.51.100.42"
        );
        assert_eq!(
            extract_client_ip(Some(public), &headers, true),
            "203.0.113.9"
        );
    }

    #[test]
    fn classify_route_separates_bypass_general_and_generation() {
        assert_eq!(
            classify_route("OPTIONS", "/muse-ai/v1/create-video"),
            RateLimitTier::Bypass
        );
        assert_eq!(
            classify_route("GET", "/assets/app.js"),
            RateLimitTier::Bypass
        );
        assert_eq!(classify_route("POST", "/login"), RateLimitTier::Bypass);
        assert_eq!(
            classify_route("POST", "/muse-ai/v1/create-video"),
            RateLimitTier::Generation
        );
        assert_eq!(
            classify_route("POST", "/muse-ai/v1/create-image"),
            RateLimitTier::Generation
        );
        assert_eq!(
            classify_route("GET", "/muse-ai/v1/videos/video-123"),
            RateLimitTier::General
        );
    }
}
