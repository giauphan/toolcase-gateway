//! Guard locking anonymous external / reverse-proxied requests to media, Muse AI,
//! MCP, and personal-module routes while keeping direct local `127.0.0.1` loopback
//! access (`tg-bot`, `muse-rpc`, `muse_vm_cron`, `OpenMontage`) seamless.

use super::policy::split_outside_quotes;
use std::net::{IpAddr, SocketAddr, TcpStream};

fn has_prefix_segment(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

fn parse_candidate_ip(raw: &str) -> Option<IpAddr> {
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Some(ip);
    }
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return Some(sock.ip());
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((inside, _)) = rest.split_once(']') {
            if let Ok(ip) = inside.parse::<IpAddr>() {
                return Some(ip);
            }
        }
    }
    None
}

pub(crate) fn parse_bool_flag(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes"
    )
}

/// Returns `true` only when `GW_ALLOW_PUBLIC_EXTERNAL_MEDIA=true` is explicitly configured.
pub fn external_public_media_allowed() -> bool {
    std::env::var("GW_ALLOW_PUBLIC_EXTERNAL_MEDIA")
        .ok()
        .is_some_and(|v| parse_bool_flag(&v))
}

/// Returns `true` when `GW_TRUST_LOOPBACK=true` is explicitly configured so direct local
/// `127.0.0.1` / `::1` callers without reverse-proxy headers remain trusted on loopback while
/// `GW_API_KEY` is strictly enforced on all external / Cloudflare Tunnel requests.
pub fn loopback_api_key_bypass_enabled() -> bool {
    std::env::var("GW_TRUST_LOOPBACK")
        .ok()
        .is_some_and(|v| parse_bool_flag(&v))
}

/// Routes that must never be publicly accessible from external IPs or reverse-proxy tunnels
/// without authentication (`gw_session` cookie or valid API/MCP Bearer key).
pub fn is_external_locked_route(clean_path: &str) -> bool {
    has_prefix_segment(clean_path, "/muse-ai")
        || has_prefix_segment(clean_path, "/custom")
        || has_prefix_segment(clean_path, "/api/v1/videos")
        || has_prefix_segment(clean_path, "/video/v1")
        || has_prefix_segment(clean_path, "/mcp")
        || clean_path == "/sse"
        || clean_path == "/omniroute/mcp"
        || clean_path == "/omniroute/mcp/sse"
        || clean_path == "/ominroute/mcp"
        || clean_path == "/ominroute/mcp/sse"
        || clean_path == "/jev/mcp"
}

fn headers_indicate_external_proxy(headers: &[(String, String)]) -> bool {
    for (name, val) in headers {
        let lower = name.to_ascii_lowercase();
        if lower == "cf-ray" && !val.trim().is_empty() {
            return true;
        }
        if matches!(
            lower.as_str(),
            "cf-connecting-ip" | "true-client-ip" | "x-real-ip" | "x-forwarded-for"
        ) {
            for hop in val.split(',') {
                let h = hop.trim();
                if h.is_empty() {
                    continue;
                }
                match parse_candidate_ip(h) {
                    Some(ip) if is_loopback_ip(ip) => {}
                    _ => return true,
                }
            }
        } else if lower == "forwarded" {
            for hop in split_outside_quotes(val, b',') {
                for param in split_outside_quotes(hop, b';') {
                    if let Some((k, v)) = param.split_once('=') {
                        if k.trim().eq_ignore_ascii_case("for") {
                            let fv = v.trim();
                            if fv.is_empty() {
                                continue;
                            }
                            match parse_candidate_ip(fv) {
                                Some(ip) if is_loopback_ip(ip) => {}
                                _ => return true,
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

/// Returns `true` when the request originates from a non-loopback TCP peer or carries
/// reverse-proxy / Cloudflare Tunnel headers indicating an external client hop.
pub fn is_external_client_request(client: &TcpStream, headers: &[(String, String)]) -> bool {
    let peer_is_loopback = client
        .peer_addr()
        .map(|a| is_loopback_ip(a.ip()))
        .unwrap_or(false);
    if !peer_is_loopback {
        return true;
    }
    headers_indicate_external_proxy(headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_loopback_vs_cloudflare_and_forwarded_external_headers() {
        assert!(!headers_indicate_external_proxy(&[]));
        assert!(!headers_indicate_external_proxy(&[(
            "X-Forwarded-For".into(),
            "127.0.0.1, ::1".into()
        )]));
        assert!(headers_indicate_external_proxy(&[(
            "Cf-Connecting-Ip".into(),
            "203.0.113.55".into()
        )]));
        assert!(headers_indicate_external_proxy(&[(
            "Cf-Ray".into(),
            "8f1234567890-SJC".into()
        )]));
        assert!(headers_indicate_external_proxy(&[(
            "X-Forwarded-For".into(),
            "127.0.0.1, 198.51.100.42".into()
        )]));
        assert!(headers_indicate_external_proxy(&[(
            "Forwarded".into(),
            "for=\"[2001:db8::9]:443\";proto=https".into()
        )]));
        assert!(is_external_locked_route(
            "/custom/muse-ai/v1/videos/video-1/content"
        ));
        assert!(is_external_locked_route(
            "/muse-ai/v1/videos/video-1/thumbnail"
        ));
        assert!(!is_external_locked_route("/v1/chat/completions"));
        assert!(!is_external_locked_route("/login"));
        assert!(parse_bool_flag("true"));
        assert!(parse_bool_flag("1"));
        assert!(parse_bool_flag("YES"));
        assert!(!parse_bool_flag("false"));
        assert!(!parse_bool_flag("0"));
        assert!(!parse_bool_flag(""));
    }
}
