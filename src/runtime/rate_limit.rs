//! Per-client two-tier token-bucket API rate limiter with bounded memory and striped overflow.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const DEFAULT_API_RATE_LIMIT_RPM: u32 = 300;
pub const DEFAULT_API_RATE_LIMIT_BURST: u32 = 60;
pub const DEFAULT_GENERATION_RATE_LIMIT_RPM: u32 = 30;
pub const DEFAULT_GENERATION_RATE_LIMIT_BURST: u32 = 10;

const MAX_TRACKED_CLIENTS: usize = 4096;
const OVERFLOW_STRIPES: usize = 64;
const IDLE_EVICT_SECS: u64 = 600;

pub type MonoClock = Arc<dyn Fn() -> Instant + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimitConfig {
    pub enabled: bool,
    pub general_rpm: u32,
    pub general_burst: u32,
    pub generation_rpm: u32,
    pub generation_burst: u32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            general_rpm: DEFAULT_API_RATE_LIMIT_RPM,
            general_burst: DEFAULT_API_RATE_LIMIT_BURST,
            generation_rpm: DEFAULT_GENERATION_RATE_LIMIT_RPM,
            generation_burst: DEFAULT_GENERATION_RATE_LIMIT_BURST,
        }
    }
}

impl RateLimitConfig {
    pub fn normalized(self) -> Self {
        Self {
            enabled: self.enabled,
            general_rpm: self.general_rpm.max(1),
            general_burst: self.general_burst.max(1),
            generation_rpm: self.generation_rpm.max(1),
            generation_burst: self.generation_burst.max(1),
        }
    }

    pub fn from_env() -> Self {
        let enabled = !env_string("GW_RATE_LIMIT_ENABLED", "true")
            .trim()
            .eq_ignore_ascii_case("false");
        let general_rpm = env_u32("GW_RATE_LIMIT_RPM", DEFAULT_API_RATE_LIMIT_RPM);
        let general_burst = env_u32("GW_RATE_LIMIT_BURST", DEFAULT_API_RATE_LIMIT_BURST);
        let generation_rpm = env_u32(
            "GW_RATE_LIMIT_GENERATION_RPM",
            DEFAULT_GENERATION_RATE_LIMIT_RPM,
        );
        let generation_burst = env_u32(
            "GW_RATE_LIMIT_GENERATION_BURST",
            DEFAULT_GENERATION_RATE_LIMIT_BURST,
        );
        Self {
            enabled,
            general_rpm,
            general_burst,
            generation_rpm,
            generation_burst,
        }
        .normalized()
    }
}

fn env_string(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn env_u32(key: &str, default: u32) -> u32 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(default)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateLimitTier {
    Bypass,
    General,
    Generation,
}

/// Classifies an inbound HTTP request into a rate-limiting tier.
pub fn classify_route(method: &str, clean_path: &str) -> RateLimitTier {
    if method.eq_ignore_ascii_case("options") {
        return RateLimitTier::Bypass;
    }
    if clean_path == "/favicon.ico"
        || clean_path.starts_with("/assets/")
        || clean_path == "/login"
        || clean_path == "/logout"
        || clean_path.starts_with("/api/v1/auth/")
    {
        return RateLimitTier::Bypass;
    }
    if method.eq_ignore_ascii_case("post")
        && matches!(
            clean_path,
            "/muse-ai/v1/create-image"
                | "/muse-ai/v1/create-video"
                | "/muse-ai/v1/chat/completions"
                | "/v1/images/generations"
                | "/v1/videos"
                | "/v1/chat/completions"
                | "/v1/responses"
                | "/api/v1/videos"
        )
    {
        return RateLimitTier::Generation;
    }
    RateLimitTier::General
}

/// Extracts the effective client IP for rate limiting.
/// Forwarded headers are only honored when `trust_proxy_headers` is true and the direct peer is loopback.
pub fn extract_client_ip(
    peer_addr: Option<SocketAddr>,
    headers: &[(String, String)],
    trust_proxy_headers: bool,
) -> String {
    let Some(addr) = peer_addr else {
        return "unknown".to_string();
    };
    let peer_ip = addr.ip();
    if trust_proxy_headers && peer_ip.is_loopback() {
        for (name, value) in headers {
            if name.eq_ignore_ascii_case("x-forwarded-for") {
                if let Some(first) = value.split(',').next() {
                    if let Ok(parsed) = first.trim().parse::<IpAddr>() {
                        return parsed.to_string();
                    }
                }
            }
        }
        for (name, value) in headers {
            if name.eq_ignore_ascii_case("x-real-ip") {
                if let Ok(parsed) = value.trim().parse::<IpAddr>() {
                    return parsed.to_string();
                }
            }
        }
    }
    peer_ip.to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateLimitDecision {
    Allowed {
        limit: u32,
        remaining: u32,
        reset_secs: u64,
    },
    Limited {
        limit: u32,
        retry_after_secs: u64,
        scope: &'static str,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimitStats {
    pub enabled: bool,
    pub general_rpm: u32,
    pub general_burst: u32,
    pub generation_rpm: u32,
    pub generation_burst: u32,
    pub tracked_clients: usize,
    pub total_rejected: u64,
}

#[derive(Clone, Debug)]
struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(burst: u32, now: Instant) -> Self {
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

    fn is_full_at(&self, rpm: u32, burst: u32, now: Instant) -> bool {
        let cap = f64::from(burst.max(1));
        self.refilled_tokens(rpm, burst, now) >= cap
    }

    fn take(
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
struct ClientBuckets {
    general: TokenBucket,
    generation: TokenBucket,
    last_seen: Instant,
}

impl ClientBuckets {
    fn new(cfg: RateLimitConfig, now: Instant) -> Self {
        Self {
            general: TokenBucket::new(cfg.general_burst, now),
            generation: TokenBucket::new(cfg.generation_burst, now),
            last_seen: now,
        }
    }

    fn is_evictable_at(&self, cfg: RateLimitConfig, now: Instant) -> bool {
        now.saturating_duration_since(self.last_seen).as_secs() >= IDLE_EVICT_SECS
            && self
                .general
                .is_full_at(cfg.general_rpm, cfg.general_burst, now)
            && self
                .generation
                .is_full_at(cfg.generation_rpm, cfg.generation_burst, now)
    }

    fn take(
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

struct RateLimitTable {
    clients: HashMap<String, ClientBuckets>,
    overflow_stripes: [ClientBuckets; OVERFLOW_STRIPES],
}

impl RateLimitTable {
    fn new(cfg: RateLimitConfig, now: Instant) -> Self {
        Self {
            clients: HashMap::with_capacity(256),
            overflow_stripes: std::array::from_fn(|_| ClientBuckets::new(cfg, now)),
        }
    }
}

fn overflow_stripe_index(client_key: &str) -> usize {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in client_key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    (hash as usize) % OVERFLOW_STRIPES
}

/// Thread-safe, bounded-memory per-client API traffic rate limiter.
pub struct TrafficRateLimiter {
    config: RateLimitConfig,
    table: Mutex<RateLimitTable>,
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
            table: Mutex::new(RateLimitTable::new(config, now)),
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

        let mut guard = self
            .table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = (self.clock)();

        let decision = if let Some(entry) = guard.clients.get_mut(client_key) {
            entry.take(tier, self.config, now)
        } else {
            if guard.clients.len() >= MAX_TRACKED_CLIENTS {
                let cfg = self.config;
                guard
                    .clients
                    .retain(|_, entry| !entry.is_evictable_at(cfg, now));
            }
            if guard.clients.len() < MAX_TRACKED_CLIENTS {
                let mut entry = ClientBuckets::new(self.config, now);
                let dec = entry.take(tier, self.config, now);
                guard.clients.insert(client_key.to_string(), entry);
                dec
            } else {
                let stripe = overflow_stripe_index(client_key);
                guard.overflow_stripes[stripe].take(tier, self.config, now)
            }
        };

        if matches!(decision, RateLimitDecision::Limited { .. }) {
            self.total_rejected.fetch_add(1, Ordering::Relaxed);
        }
        decision
    }

    pub fn stats(&self) -> RateLimitStats {
        let tracked_clients = self
            .table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clients
            .len();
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
            general_rpm: 60, // 1 token/sec
            general_burst: 3,
            generation_rpm: 6, // 0.1 token/sec
            generation_burst: 2,
        };
        let limiter = TrafficRateLimiter::with_clock(cfg, clock);

        // Consume all 3 general burst tokens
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

        // 4th request is rejected with Retry-After >= 1s
        assert!(matches!(
            limiter.check("203.0.113.10", RateLimitTier::General),
            RateLimitDecision::Limited {
                limit: 60,
                retry_after_secs: 1,
                scope: "general"
            }
        ));
        assert_eq!(limiter.stats().total_rejected, 1);

        // Advance 1000ms -> 1 token refilled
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
        // Polling on General tier still succeeds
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

        for i in 0..(MAX_TRACKED_CLIENTS + 500) {
            let ip = format!("10.{}.{}.{}", (i >> 16) & 255, (i >> 8) & 255, i & 255);
            let _ = limiter.check(&ip, RateLimitTier::General);
        }
        assert_eq!(limiter.stats().tracked_clients, MAX_TRACKED_CLIENTS);
        assert!(limiter.stats().total_rejected > 0);
    }

    #[test]
    fn extract_client_ip_only_trusts_forwarded_headers_from_loopback() {
        let loopback: SocketAddr = "127.0.0.1:54321".parse().expect("loopback addr");
        let public: SocketAddr = "203.0.113.9:54321".parse().expect("public addr");
        let headers = vec![(
            "X-Forwarded-For".to_string(),
            "198.51.100.42, 10.0.0.1".to_string(),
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
