//! Static proxy rewriting, multi-proxy round-robin rotation, and 407/CONNECT cooldown failover.

use crate::config::Config;
use crate::providers::museai::media::ArtifactWait;
use std::borrow::Cow;
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const DEFAULT_MEDIA_STATIC_POOL: &str = "static_ip";
const DEFAULT_PROXY_COOLDOWN_SECS: u64 = 60;
const MAX_COOLDOWN_ENTRIES: usize = 128;
pub(crate) const MAX_PROXY_FAILOVER_ATTEMPTS: usize = 8;
pub(crate) const MAX_ROTATING_PROXY_GUARD_RETRIES: usize = 3;

static STATIC_PROXY_RR_CURSOR: AtomicUsize = AtomicUsize::new(0);

fn proxy_cooldown_map() -> &'static Mutex<HashMap<String, Instant>> {
    static MAP: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::with_capacity(16)))
}

fn proxy_cooldown_duration() -> Duration {
    let secs = std::env::var("GW_MUSEAI_PROXY_COOLDOWN_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|s| s.clamp(5, 3600))
        .unwrap_or(DEFAULT_PROXY_COOLDOWN_SECS);
    Duration::from_secs(secs)
}

/// Marks a proxy URL as temporarily unhealthy (e.g. after HTTP 407 or CONNECT failure)
/// so round-robin selection deprioritizes it until cooldown expires.
/// Rotating `proxy-guard` pool endpoints (`~rr`) are skipped because `proxy-guard` manages
/// per-upstream quarantine internally across its upstream pool.
pub(crate) fn mark_proxy_cooldown(proxy_url: &str) {
    let key = proxy_url.trim();
    if key.is_empty() || is_rotating_proxy_guard_url(key) {
        return;
    }
    let now = Instant::now();
    let until = now + proxy_cooldown_duration();
    if let Ok(mut guard) = proxy_cooldown_map().lock() {
        guard.retain(|_, exp| *exp > now);
        if guard.len() >= MAX_COOLDOWN_ENTRIES {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, exp)| *exp)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(key.to_string(), until);
    }
}

fn is_proxy_in_cooldown(proxy_url: &str, now: Instant) -> bool {
    let Ok(mut guard) = proxy_cooldown_map().lock() else {
        return false;
    };
    match guard.get(proxy_url) {
        Some(&until) if until > now => true,
        Some(_) => {
            guard.remove(proxy_url);
            false
        }
        None => false,
    }
}

/// Returns a credential-redacted host/port representation of a proxy URL safe for logging.
pub(crate) fn sanitize_proxy_for_log(proxy_url: &str) -> Cow<'_, str> {
    let trimmed = proxy_url.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Cow::Borrowed("<proxy>");
    };
    let (authority, _) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if let Some((_, hostport)) = authority.rsplit_once('@') {
        Cow::Owned(format!("{scheme}://[REDACTED]@{hostport}"))
    } else {
        Cow::Borrowed(trimmed)
    }
}

/// Returns true when an `io::Error` indicates a proxy-layer authentication or tunnel failure
/// (such as HTTP 407 Proxy Authentication Required or CONNECT rejection).
pub(crate) fn is_proxy_transport_error(err: &io::Error) -> bool {
    let lower = err.to_string().to_ascii_lowercase();
    lower.contains("connect proxy failed")
        || lower.contains("proxy server responded")
        || lower.contains("proxy authentication")
        || lower.contains("407")
        || lower.contains("muse proxy connect tunnel rejected")
        || lower.contains("failed to connect to muse proxy")
        || lower.contains("failed to resolve muse proxy host")
        || lower.contains("muse proxy closed connection during connect handshake")
}

/// Parses a single or multi-entry proxy list separated by commas, semicolons, or newlines,
/// trimming whitespace and deduplicating while preserving order.
pub(crate) fn parse_proxy_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for entry in raw.split([',', ';', '\n', '\r']) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.iter().any(|existing: &String| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Reads explicit static proxy URLs from environment variables:
/// `GW_MUSEAI_MEDIA_PROXY_URL`, `GW_MUSEAI_STATIC_PROXY_URLS`, and `GW_MUSEAI_STATIC_PROXY_URL`.
pub(crate) fn configured_static_proxy_urls() -> Vec<String> {
    if let Ok(raw) = std::env::var("GW_MUSEAI_MEDIA_PROXY_URL") {
        let list = parse_proxy_list(&raw);
        if !list.is_empty() {
            return list;
        }
    }
    let mut combined = Vec::new();
    for key in ["GW_MUSEAI_STATIC_PROXY_URLS", "GW_MUSEAI_STATIC_PROXY_URL"] {
        if let Ok(raw) = std::env::var(key) {
            for item in parse_proxy_list(&raw) {
                if !combined.contains(&item) {
                    combined.push(item);
                }
            }
        }
    }
    combined
}

/// Orders a proxy candidate slice using an atomic round-robin cursor, placing healthy proxies
/// ahead of cooled-down proxies so failing endpoints are deprioritized without deadlocking.
pub(crate) fn order_proxies_round_robin(proxies: &[String]) -> Vec<String> {
    if proxies.len() <= 1 {
        return proxies.to_vec();
    }
    let start = STATIC_PROXY_RR_CURSOR.fetch_add(1, Ordering::Relaxed) % proxies.len();
    let now = Instant::now();
    let mut healthy = Vec::with_capacity(proxies.len());
    let mut cooled = Vec::new();
    for offset in 0..proxies.len() {
        let idx = (start + offset) % proxies.len();
        let candidate = &proxies[idx];
        if is_proxy_in_cooldown(candidate, now) {
            cooled.push(candidate.clone());
        } else {
            healthy.push(candidate.clone());
        }
    }
    healthy.extend(cooled);
    healthy
}

/// Returns true when `proxy_url` targets a `proxy-guard` listener with round-robin (`~rr`)
/// routing enabled, meaning each new TCP dial selects a fresh upstream IP from the pool.
pub(crate) fn is_rotating_proxy_guard_url(proxy_url: &str) -> bool {
    let trimmed = proxy_url.trim();
    let Some((_, rest)) = trimmed.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let Some((userinfo, hostport)) = authority.rsplit_once('@') else {
        return false;
    };
    if !is_proxy_guard_host(hostport, false) {
        return false;
    }
    let user = userinfo
        .split_once(':')
        .map_or(userinfo, |(u, _)| u)
        .trim()
        .to_ascii_lowercase();
    user == "rr"
        || user.starts_with("rr-")
        || user
            .split('~')
            .any(|tok| matches!(tok.trim(), "rr" | "round_robin" | "round-robin"))
}

/// Expands a candidate proxy list into bounded failover attempts.
/// When only a single rotating `proxy-guard` (`~rr`) URL is configured, repeats it up to
/// `MAX_ROTATING_PROXY_GUARD_RETRIES` times so a transient upstream IP flake re-dials a fresh IP.
pub(crate) fn expand_failover_attempts(candidates: Vec<String>) -> Vec<String> {
    if candidates.len() == 1 && is_rotating_proxy_guard_url(&candidates[0]) {
        return vec![candidates[0].clone(); MAX_ROTATING_PROXY_GUARD_RETRIES];
    }
    candidates
        .into_iter()
        .take(MAX_PROXY_FAILOVER_ATTEMPTS)
        .collect()
}

/// Selects a single round-robin proxy URL from a potentially multi-entry proxy config string.
pub(crate) fn select_single_proxy(raw: &str) -> Option<String> {
    let list = parse_proxy_list(raw);
    if list.is_empty() {
        return None;
    }
    order_proxies_round_robin(&list).into_iter().next()
}

fn split_proxy_host_port(hostport: &str) -> (&str, Option<u16>) {
    let authority = hostport.split(['/', '?', '#']).next().unwrap_or(hostport);
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let (host, rest) = after_bracket.split_once(']').unwrap_or((after_bracket, ""));
        let port = rest.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
        (host, port)
    } else if let Some((host, port_str)) = authority.rsplit_once(':') {
        if !host.contains(':') {
            return (host, port_str.parse::<u16>().ok());
        }
        (authority, None)
    } else {
        (authority, None)
    }
}

fn is_private_or_loopback_host(lower: &str) -> bool {
    if lower == "localhost" || lower == "127.0.0.1" || lower == "::1" {
        return true;
    }
    if let Ok(ip) = lower.parse::<std::net::Ipv4Addr>() {
        return ip.is_loopback() || ip.is_private() || ip.is_link_local();
    }
    false
}

fn is_proxy_guard_host(hostport: &str, has_non_tilde_user: bool) -> bool {
    let (host, port) = split_proxy_host_port(hostport);
    let lower = host.to_ascii_lowercase();
    let named_proxy_guard = lower == "localhost"
        || lower == "127.0.0.1"
        || lower == "::1"
        || lower == "proxy-guard"
        || lower == "proxy_guard"
        || lower == "proxyguard"
        || lower.starts_with("proxy-guard.")
        || lower.starts_with("proxy_guard.")
        || lower.ends_with(".proxy-guard");
    if named_proxy_guard {
        return true;
    }
    // Port 3128 is only treated as proxy-guard for local/private hosts or when no external
    // non-tilde username is present, preventing accidental credential overwrite on external Squid proxies.
    port == Some(3128) && (!has_non_tilde_user || is_private_or_loopback_host(&lower))
}

fn looks_like_direct_residential_upstream(user: &str, hostport: &str) -> bool {
    if user.contains('~') {
        return false;
    }
    let (host, _) = split_proxy_host_port(hostport);
    let host_lower = host.to_ascii_lowercase();
    let user_lower = user.to_ascii_lowercase();
    let resi_host = [
        "dataimpulse.com",
        "oxylabs.io",
        "brightdata.com",
        "superproxy.io",
        "smartproxy.com",
        "decodo.com",
        "iproyal.com",
        "netnut.io",
        "soax.com",
        "packetstream.io",
    ]
    .iter()
    .any(|d| host_lower == *d || host_lower.ends_with(&format!(".{d}")))
        || host_lower.starts_with("resi.")
        || host_lower.contains("residential");
    let resi_user = user_lower.contains("_cr.")
        || user_lower.contains("__cr.")
        || user_lower.contains("-cc-")
        || user_lower.contains("-country-")
        || user_lower.contains("sessid")
        || user_lower.contains("-session-")
        || user_lower.contains("_sid.");
    resi_host || resi_user
}

/// Rewrites a proxy URL for Muse video/image generation so it routes strictly through a static
/// proxy pool with round-robin enabled (e.g. `static_ip~~unmetered~rr`) instead of
/// `residential~<COUNTRY>~<session_id>~...` or `~clean` (which can overflow to metered
/// residential bandwidth in `proxy-guard`).
///
/// Fails closed if the URL points directly to a third-party metered residential proxy provider
/// without going through `proxy-guard` or `GW_MUSEAI_STATIC_PROXY_URL`.
pub fn rewrite_proxy_url_for_static_media(
    raw_proxy_url: &str,
    static_pool: &str,
) -> io::Result<String> {
    let trimmed = raw_proxy_url.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let pool = static_pool.trim().trim_matches('~');
    let target_pool = if pool.is_empty() {
        DEFAULT_MEDIA_STATIC_POOL
    } else {
        pool
    };
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Ok(trimmed.to_string());
    };
    let (authority, suffix) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if let Some((userinfo, hostport)) = authority.rsplit_once('@') {
        let (user, pass_opt) = match userinfo.split_once(':') {
            Some((u, p)) => (u, Some(p)),
            None => (userinfo, None),
        };
        if looks_like_direct_residential_upstream(user, hostport) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Muse video/image generation refuses direct residential upstream proxies; configure GW_MUSEAI_STATIC_PROXY_URL (or GW_MUSEAI_MEDIA_PROXY_URL) or route via proxy-guard",
            ));
        }
        let lower_user = user.to_ascii_lowercase();
        let has_non_tilde_user = !user.is_empty() && !user.contains('~');
        let needs_static_rewrite = user.contains('~')
            || lower_user.starts_with("residential")
            || lower_user.starts_with("resi")
            || lower_user.starts_with("clean")
            || is_proxy_guard_host(hostport, has_non_tilde_user);
        if needs_static_rewrite {
            // `static_ip~~unmetered~rr` strips `~rr` (round_robin=true) and `~unmetered`
            // (tag=Some("unmetered"), bypassing block_media on fallback downloads), leaving
            // `static_ip~` -> pool=Some(target_pool), country=None, session_id=None, dynamic_clean=false.
            let new_userinfo = match pass_opt {
                Some(pass) => format!("{target_pool}~~unmetered~rr:{pass}"),
                None => format!("{target_pool}~~unmetered~rr"),
            };
            return Ok(format!("{scheme}://{new_userinfo}@{hostport}{suffix}"));
        }
        return Ok(trimmed.to_string());
    }
    if looks_like_direct_residential_upstream("", authority) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Muse video/image generation refuses direct residential upstream proxies; configure GW_MUSEAI_STATIC_PROXY_URL (or GW_MUSEAI_MEDIA_PROXY_URL) or route via proxy-guard",
        ));
    }
    if is_proxy_guard_host(authority, false) {
        return Ok(format!(
            "{scheme}://{target_pool}~~unmetered~rr@{authority}{suffix}"
        ));
    }
    Ok(trimmed.to_string())
}

fn configured_media_static_pool() -> String {
    std::env::var("GW_MUSEAI_MEDIA_STATIC_POOL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_MEDIA_STATIC_POOL.to_string())
}

/// Returns true when `proxy_url` targets a `proxy-guard` host with an explicit sticky US/country
/// residential unmetered control-plane selector (e.g. `residential~US~museacc1~unmetered`).
pub(crate) fn is_sticky_unmetered_residential_proxy_guard_url(proxy_url: &str) -> bool {
    let trimmed = proxy_url.trim();
    let Some((_, rest)) = trimmed.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let Some((userinfo, hostport)) = authority.rsplit_once('@') else {
        return false;
    };
    if !is_proxy_guard_host(hostport, false) {
        return false;
    }
    let user = userinfo.split_once(':').map_or(userinfo, |(u, _)| u).trim();
    let segs: Vec<&str> = user.split('~').collect();
    if segs.len() < 4 {
        return false;
    }
    let pool = segs[0].trim().to_ascii_lowercase();
    if !matches!(pool.as_str(), "residential" | "resi") {
        return false;
    }
    let country = segs[1].trim();
    let session = segs[2].trim().to_ascii_lowercase();
    let has_unmetered = segs[3..]
        .iter()
        .any(|t| t.trim().eq_ignore_ascii_case("unmetered"));
    let is_reserved_flag = matches!(
        session.as_str(),
        "" | "rr" | "round_robin" | "round-robin" | "clean" | "unmetered" | "allow_heavy"
    );
    !country.is_empty() && !is_reserved_flag && has_unmetered
}

/// Resolves candidate proxy URLs for the ~10 KB Muse REST bootstrap & Noise WebSocket control plane.
///
/// Preserves per-account sticky `residential~<COUNTRY>~<SESSION>~unmetered` `proxy-guard` URLs
/// (or explicit `GW_MUSEAI_CONTROL_PROXY_URL` overrides) ahead of `GW_MUSEAI_STATIC_PROXY_URL`
/// so commercial VPN `static_ip` ASNs do not trigger Meta/Muse HTTP 401/403 WebSocket blocks,
/// while media byte fallback downloads still route exclusively via `apply_static_media_proxy`.
pub(crate) fn resolve_control_plane_proxies_for_attempt(
    config: &Config,
    artifact_wait: ArtifactWait,
) -> io::Result<Vec<String>> {
    if let Ok(raw_ctrl) = std::env::var("GW_MUSEAI_CONTROL_PROXY_URL") {
        let ctrl_list = parse_proxy_list(&raw_ctrl);
        if !ctrl_list.is_empty() {
            return Ok(order_proxies_round_robin(&ctrl_list));
        }
    }
    let configured = parse_proxy_list(&config.museai_proxy_url);
    let sticky_resi: Vec<String> = configured
        .iter()
        .filter(|u| is_sticky_unmetered_residential_proxy_guard_url(u))
        .cloned()
        .collect();
    if !sticky_resi.is_empty() {
        let mut out = order_proxies_round_robin(&sticky_resi);
        for fallback in order_proxies_round_robin(&configured_static_proxy_urls()) {
            if !out.contains(&fallback) {
                out.push(fallback);
            }
        }
        return Ok(out);
    }
    resolve_candidate_proxies_for_attempt(config, artifact_wait)
}

/// Resolves the ordered list of candidate proxy URLs for an attempt using round-robin rotation.
///
/// - For video/image flows: prefers explicit static proxy env vars (`GW_MUSEAI_MEDIA_PROXY_URL`,
///   `GW_MUSEAI_STATIC_PROXY_URLS`, `GW_MUSEAI_STATIC_PROXY_URL`); otherwise rewrites configured
///   account/global proxies via `rewrite_proxy_url_for_static_media`.
/// - For chat/session flows: uses configured account/global proxies (round-robined if multi-URL)
///   and appends any explicit static proxies as failover backups on 407/CONNECT errors.
pub(crate) fn resolve_candidate_proxies_for_attempt(
    config: &Config,
    artifact_wait: ArtifactWait,
) -> io::Result<Vec<String>> {
    let explicit_static = configured_static_proxy_urls();
    if matches!(artifact_wait, ArtifactWait::Video | ArtifactWait::Image) {
        if !explicit_static.is_empty() {
            return Ok(order_proxies_round_robin(&explicit_static));
        }
        let configured = parse_proxy_list(&config.museai_proxy_url);
        if configured.is_empty() {
            return Ok(Vec::new());
        }
        let static_pool = configured_media_static_pool();
        let mut rewritten = Vec::with_capacity(configured.len());
        for raw in &configured {
            let url = rewrite_proxy_url_for_static_media(raw, &static_pool)?;
            if !url.is_empty() && !rewritten.contains(&url) {
                rewritten.push(url);
            }
        }
        return Ok(order_proxies_round_robin(&rewritten));
    }

    let primary = order_proxies_round_robin(&parse_proxy_list(&config.museai_proxy_url));
    if explicit_static.is_empty() {
        return Ok(primary);
    }
    let mut combined = primary;
    for fallback in order_proxies_round_robin(&explicit_static) {
        if !combined.contains(&fallback) {
            combined.push(fallback);
        }
    }
    Ok(combined)
}

/// Applies static-only proxy routing (with round-robin selection) for Muse video and image flows.
/// Chat requests (`ArtifactWait::None`) keep their configured proxy unchanged (picking the next
/// round-robin entry only if multiple proxies are configured in `museai_proxy_url`).
pub(crate) fn apply_static_media_proxy(
    config: &mut Config,
    artifact_wait: ArtifactWait,
) -> io::Result<()> {
    if !matches!(artifact_wait, ArtifactWait::Video | ArtifactWait::Image) {
        let primary = parse_proxy_list(&config.museai_proxy_url);
        if primary.len() > 1 {
            if let Some(first) = order_proxies_round_robin(&primary).into_iter().next() {
                config.museai_proxy_url = first;
            }
        }
        return Ok(());
    }
    let candidates = resolve_candidate_proxies_for_attempt(config, artifact_wait)?;
    if let Some(first) = candidates.into_iter().next() {
        config.museai_proxy_url = first;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_proxy_list_handles_delimiters_and_deduplicates() {
        let raw = " http://p1:8080 , http://p2:8080;\nhttp://p1:8080\r\nhttp://p3:8080 , ";
        assert_eq!(
            parse_proxy_list(raw),
            vec![
                "http://p1:8080".to_string(),
                "http://p2:8080".to_string(),
                "http://p3:8080".to_string(),
            ]
        );
    }

    #[test]
    fn order_proxies_round_robin_rotates_and_deprioritizes_cooled_proxy() {
        let proxies = vec![
            "http://rr-test-a.invalid:8080".to_string(),
            "http://rr-test-b.invalid:8080".to_string(),
            "http://rr-test-c.invalid:8080".to_string(),
        ];
        let first_pick = order_proxies_round_robin(&proxies)[0].clone();
        let second_pick = order_proxies_round_robin(&proxies)[0].clone();
        assert_ne!(
            first_pick, second_pick,
            "consecutive calls must rotate via round-robin"
        );

        mark_proxy_cooldown("http://rr-test-b.invalid:8080");
        for _ in 0..4 {
            let ordered = order_proxies_round_robin(&proxies);
            assert_eq!(
                ordered.last().map(String::as_str),
                Some("http://rr-test-b.invalid:8080"),
                "cooled-down proxy must be deprioritized behind healthy proxies"
            );
        }
    }

    #[test]
    fn external_static_proxy_on_port_3128_is_not_clobbered() {
        let external = "http://myuser:mypass@203.0.113.42:3128";
        assert_eq!(
            rewrite_proxy_url_for_static_media(external, "static_ip").expect("external 3128"),
            external
        );
        let local_pg = "http://127.0.0.1:3128";
        assert_eq!(
            rewrite_proxy_url_for_static_media(local_pg, "static_ip").expect("local pg"),
            "http://static_ip~~unmetered~rr@127.0.0.1:3128"
        );
        let lan_pg = "http://user:pass@10.0.0.5:3128";
        assert_eq!(
            rewrite_proxy_url_for_static_media(lan_pg, "static_ip").expect("lan pg"),
            "http://static_ip~~unmetered~rr:pass@10.0.0.5:3128"
        );
    }

    #[test]
    fn sticky_unmetered_residential_control_plane_is_preserved_while_media_stays_static() {
        let sticky = "http://residential~US~museacc1~unmetered:guard@127.0.0.1:3128";
        assert!(is_sticky_unmetered_residential_proxy_guard_url(sticky));
        assert!(!is_sticky_unmetered_residential_proxy_guard_url(
            "http://residential~US~museacc1~clean:guard@127.0.0.1:3128"
        ));
        assert!(!is_sticky_unmetered_residential_proxy_guard_url(
            "http://static_ip~~unmetered~rr:guard@127.0.0.1:3128"
        ));

        let mut cfg = Config {
            museai_proxy_url: sticky.to_string(),
            ..Config::default()
        };
        let ctrl = resolve_control_plane_proxies_for_attempt(&cfg, ArtifactWait::Image)
            .expect("control-plane candidates");
        assert_eq!(ctrl.first().map(String::as_str), Some(sticky));

        // Media fallback download rewriter still enforces static_ip~~unmetered~rr
        assert_eq!(
            rewrite_proxy_url_for_static_media(sticky, "static_ip").expect("media static rewrite"),
            "http://static_ip~~unmetered~rr:guard@127.0.0.1:3128"
        );
        apply_static_media_proxy(&mut cfg, ArtifactWait::Image).expect("media static apply");
        assert!(
            cfg.museai_proxy_url.starts_with("http://")
                || cfg.museai_proxy_url.starts_with("https://")
        );
    }

    #[test]
    fn sanitize_proxy_for_log_redacts_credentials() {
        assert_eq!(
            sanitize_proxy_for_log("https://alice:secret@proxy.example.com:443"),
            "https://[REDACTED]@proxy.example.com:443"
        );
        assert_eq!(
            sanitize_proxy_for_log("http://127.0.0.1:3128"),
            "http://127.0.0.1:3128"
        );
    }

    #[test]
    fn rotating_proxy_guard_url_expands_retries_and_skips_local_cooldown() {
        let rr_pg = "http://static_ip~~unmetered~rr:guard@127.0.0.1:3128";
        assert!(is_rotating_proxy_guard_url(rr_pg));
        assert!(!is_rotating_proxy_guard_url(
            "http://user:pass@203.0.113.10:8080"
        ));
        assert!(!is_rotating_proxy_guard_url(
            "http://static_ip~~unmetered:guard@127.0.0.1:3128"
        ));

        let expanded = expand_failover_attempts(vec![rr_pg.to_string()]);
        assert_eq!(expanded.len(), MAX_ROTATING_PROXY_GUARD_RETRIES);

        // Local rotating proxy-guard listener must not be placed into cooldown
        mark_proxy_cooldown(rr_pg);
        assert!(!is_proxy_in_cooldown(rr_pg, Instant::now()));

        // Multi-proxy single selection returns a valid single proxy URL
        let picked = select_single_proxy("http://p1.invalid:8080, http://p2.invalid:8080")
            .expect("single proxy");
        assert!(picked == "http://p1.invalid:8080" || picked == "http://p2.invalid:8080");
    }
}
