//! Route classification, configuration, and client IP extraction for API rate limiting.

use std::net::{IpAddr, SocketAddr};

pub const DEFAULT_API_RATE_LIMIT_RPM: u32 = 300;
pub const DEFAULT_API_RATE_LIMIT_BURST: u32 = 60;
pub const DEFAULT_GENERATION_RATE_LIMIT_RPM: u32 = 30;
pub const DEFAULT_GENERATION_RATE_LIMIT_BURST: u32 = 10;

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
                // Use the last entry appended by the trusted local reverse proxy so clients
                // cannot spoof the first entry to rotate rate-limit keys.
                if let Some(last) = value.rsplit(',').next() {
                    if let Ok(parsed) = last.trim().parse::<IpAddr>() {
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

fn is_muse_readonly_status_or_media_path(clean_path: &str) -> bool {
    clean_path.starts_with("/muse-ai/v1/videos/")
        || clean_path.starts_with("/muse-ai/v1/images/")
        || clean_path.starts_with("/custom/muse-ai/v1/videos/")
        || clean_path.starts_with("/custom/muse-ai/v1/images/")
}

/// Classifies an inbound HTTP request while allowing API-key-authenticated `tg-bot` workers
/// to poll Muse video/image job status and download media without exhausting a shared IP bucket.
pub fn classify_route_with_auth(
    method: &str,
    clean_path: &str,
    has_valid_api_key: bool,
) -> RateLimitTier {
    if has_valid_api_key
        && (method.eq_ignore_ascii_case("get") || method.eq_ignore_ascii_case("head"))
        && is_muse_readonly_status_or_media_path(clean_path)
    {
        return RateLimitTier::Bypass;
    }
    classify_route(method, clean_path)
}

fn sanitize_end_user_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':'))
        .then(|| trimmed.to_string())
}

/// Scopes rate-limiting buckets per Telegram/end-user (`tguser:<id>`) when the request comes from
/// an API-key-authenticated bot (or loopback bot) supplying `X-Telegram-User-Id` / `X-End-User-Id`.
pub fn extract_scoped_rate_limit_key(
    peer: Option<SocketAddr>,
    headers: &[(String, String)],
    trust_proxy_headers: bool,
    is_trusted_bot_caller: bool,
) -> String {
    let base_ip = extract_client_ip(peer, headers, trust_proxy_headers);
    let peer_is_loopback = peer.is_some_and(|addr| addr.ip().is_loopback());
    if is_trusted_bot_caller || peer_is_loopback {
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("x-telegram-user-id")
                || k.eq_ignore_ascii_case("x-end-user-id")
            {
                if let Some(uid) = sanitize_end_user_id(v) {
                    return format!("tguser:{uid}");
                }
            }
        }
    }
    base_ip
}
