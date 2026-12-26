//! HTTP UI authentication middleware and cookie handling.

use super::http_helpers::{write_json_response_opts, write_redirect};
use super::policy::{
    accept_prefers_html, accept_prefers_json, classify_ui_route, sanitize_next_path,
    split_outside_quotes, url_encode_component, UiRouteKind,
};
use super::session::{UiAuthState, SESSION_COOKIE_NAME};
use super::types::UiSession;
use crate::config::{Config, ConfigStore};
use crate::http::Request;
use std::io;
use std::net::{IpAddr, SocketAddr, TcpStream};

/// Extracts all non-empty `gw_session` cookie tokens from inbound HTTP headers in wire order.
pub fn extract_session_tokens(headers: &[(String, String)]) -> Vec<&str> {
    let mut tokens = Vec::new();
    let prefix = format!("{SESSION_COOKIE_NAME}=");
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("cookie") {
            for part in value.split(';') {
                let trimmed = part.trim();
                if let Some(val) = trimmed.strip_prefix(&prefix) {
                    let token = val.trim();
                    if !token.is_empty() {
                        tokens.push(token);
                    }
                }
            }
        }
    }
    tokens
}

/// Extracts the first `gw_session` cookie token from inbound HTTP headers.
pub fn extract_session_token(headers: &[(String, String)]) -> Option<&str> {
    extract_session_tokens(headers).into_iter().next()
}

/// Validates every `gw_session` cookie carried on the request so stale subpath/domain
/// cookies ahead of a valid `Path=/` cookie cannot lock out an authenticated browser.
pub(super) fn find_valid_session(
    auth: &UiAuthState,
    headers: &[(String, String)],
) -> Option<UiSession> {
    extract_session_tokens(headers)
        .into_iter()
        .find_map(|token| auth.validate_session(token))
}

/// Revokes all unique `gw_session` cookies carried on the request so no secondary cookie survives logout.
pub(super) fn revoke_all_request_sessions(
    auth: &UiAuthState,
    headers: &[(String, String)],
) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for token in extract_session_tokens(headers) {
        if seen.insert(token) {
            auth.revoke_session(token)?;
        }
    }
    Ok(())
}

fn unquote_forwarded_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    trimmed.to_string()
}

fn first_forwarded_param(headers: &[(String, String)], param_name: &str) -> Option<String> {
    let fwd = crate::http::header_value(headers, "forwarded")?;
    // Parse RFC 7239 comma-separated proxy elements outside quotes and inspect the client-facing hop.
    let first_hop = split_outside_quotes(fwd, b',').into_iter().next()?;
    for part in split_outside_quotes(first_hop, b';') {
        if let Some((k, v)) = part.split_once('=') {
            if k.trim().eq_ignore_ascii_case(param_name) {
                return Some(unquote_forwarded_value(v));
            }
        }
    }
    None
}

fn request_uses_https(headers: &[(String, String)]) -> bool {
    if let Some(proto) = crate::http::header_value(headers, "x-forwarded-proto") {
        if proto
            .split(',')
            .next()
            .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"))
        {
            return true;
        }
    }
    if let Some(proto) = first_forwarded_param(headers, "proto") {
        if proto.trim().eq_ignore_ascii_case("https") {
            return true;
        }
    }
    false
}

fn normalize_forwarded_client_identity(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("unknown") {
        return None;
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Some(ip.to_string());
    }
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return Some(sock.ip().to_string());
    }
    if let Some(bracketed) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        if let Ok(ip) = bracketed.parse::<IpAddr>() {
            return Some(ip.to_string());
        }
    }
    // RFC 7239 obfuscated node identifier (e.g. `_client1`)
    if trimmed.starts_with('_')
        && trimmed.len() <= 64
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Some(trimmed.to_string());
    }
    None
}

fn extract_trusted_proxy_client_id(headers: &[(String, String)]) -> Option<String> {
    if let Some(fwd_for) = first_forwarded_param(headers, "for") {
        if let Some(id) = normalize_forwarded_client_identity(&fwd_for) {
            return Some(id);
        }
    }
    if let Some(xff) = crate::http::header_value(headers, "x-forwarded-for") {
        if let Some(first) = xff.split(',').next() {
            if let Some(id) = normalize_forwarded_client_identity(first) {
                return Some(id);
            }
        }
    }
    None
}

fn should_set_secure_cookie(config: &Config, headers: &[(String, String)]) -> bool {
    config.ui_cookie_secure || (config.ui_trust_proxy_headers && request_uses_https(headers))
}

pub fn format_session_cookie_for_config(
    config: &Config,
    headers: &[(String, String)],
    token: &str,
    max_age_secs: u64,
) -> String {
    let secure = if should_set_secure_cookie(config, headers) {
        "; Secure"
    } else {
        ""
    };
    format!("{SESSION_COOKIE_NAME}={token}; HttpOnly{secure}; SameSite=Lax; Path=/; Max-Age={max_age_secs}")
}

pub fn format_clear_cookie_for_config(config: &Config, headers: &[(String, String)]) -> String {
    let secure = if should_set_secure_cookie(config, headers) {
        "; Secure"
    } else {
        ""
    };
    format!("{SESSION_COOKIE_NAME}=; HttpOnly{secure}; SameSite=Lax; Path=/; Max-Age=0")
}

pub fn format_session_cookie(token: &str, max_age_secs: u64) -> String {
    format!("{SESSION_COOKIE_NAME}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age_secs}")
}

pub fn format_clear_cookie() -> String {
    format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0")
}

pub(super) fn peer_ip_key(client: &TcpStream) -> String {
    client
        .peer_addr()
        .map(|addr| addr.ip().to_string())
        .unwrap_or_else(|_| "unknown".to_string())
}

/// Resolves the rate-limiting client key: uses forwarded client identity only when
/// `ui_trust_proxy_headers` is explicitly enabled behind a trusted reverse proxy,
/// and always falls back to the direct socket peer IP otherwise.
pub(super) fn client_ip_key(
    client: &TcpStream,
    config: &Config,
    headers: &[(String, String)],
) -> String {
    resolve_client_ip_key(&peer_ip_key(client), config, headers)
}

fn resolve_client_ip_key(peer_ip: &str, config: &Config, headers: &[(String, String)]) -> String {
    if config.ui_trust_proxy_headers {
        if let Some(forwarded) = extract_trusted_proxy_client_id(headers) {
            return forwarded;
        }
    }
    peer_ip.to_string()
}

fn allows_global_api_key_on_ui_route(route_kind: UiRouteKind, clean_path: &str) -> bool {
    route_kind == UiRouteKind::ProtectedApi
        && !matches!(
            clean_path,
            "/api/v1/auth/change-password" | "/api/v1/auth/settings"
        )
}

/// Enforces authentication middleware across all UI pages, UI APIs, and module UI routes.
/// Non-UI API, proxy, provider, and MCP routes pass through untouched (`Ok(None)`).
/// Programmatic `ProtectedApi` endpoints (excluding UI password/auth settings) also accept a
/// verified global `GW_API_KEY` (`Authorization: Bearer` / `X-API-Key`) so automated pool sync
/// daemons can update in-memory pool state without restarting the gateway process.
pub fn enforce_ui_auth(
    client: &mut TcpStream,
    request: &Request,
    store: &ConfigStore,
    clean_path: &str,
) -> io::Result<Option<u16>> {
    let config = store.snapshot();
    if !config.ui_auth_enabled {
        return Ok(None);
    }

    let route_kind = classify_ui_route(request, store, clean_path);
    match route_kind {
        UiRouteKind::PublicAuth | UiRouteKind::NonUi => return Ok(None),
        UiRouteKind::ProtectedPage | UiRouteKind::ProtectedApi => {}
    }

    if find_valid_session(&store.ui_auth(), &request.headers).is_some() {
        return Ok(None);
    }

    if allows_global_api_key_on_ui_route(route_kind, clean_path)
        && store
            .api_key_guard()
            .has_valid_api_key_header(&request.headers)
    {
        return Ok(None);
    }

    // Do not emit a clearing Set-Cookie on rejections; concurrent logins can race with Max-Age=0.
    let is_get_or_head =
        request.method.eq_ignore_ascii_case("get") || request.method.eq_ignore_ascii_case("head");
    let prefers_json_only =
        accept_prefers_json(&request.headers) && !accept_prefers_html(&request.headers);

    if route_kind == UiRouteKind::ProtectedPage && is_get_or_head && !prefers_json_only {
        let next_target = sanitize_next_path(Some(&request.path));
        let login_loc =
            if next_target == "/dashboard" && (clean_path.is_empty() || clean_path == "/") {
                "/login".to_string()
            } else {
                format!("/login?next={}", url_encode_component(&next_target))
            };
        write_redirect(client, &login_loc, None)?;
        return Ok(Some(302));
    }

    let msg = "Authentication required. Please sign in at /login.";
    let payload = serde_json::json!({
        "error": { "message": msg },
        "message": msg,
        "login_url": "/login"
    });
    let include_body = !request.method.eq_ignore_ascii_case("head");
    write_json_response_opts(
        client,
        401,
        "Unauthorized",
        None,
        &[("X-Gateway-UI-Auth", "required")],
        &payload,
        include_body,
    )?;
    Ok(Some(401))
}

#[cfg(test)]
mod tests {
    use super::{
        allows_global_api_key_on_ui_route, extract_session_token, extract_session_tokens,
        format_clear_cookie_for_config, format_session_cookie_for_config, resolve_client_ip_key,
    };
    use crate::config::Config;
    use crate::features::auth::policy::UiRouteKind;

    #[test]
    fn extracts_session_cookie_ignoring_other_cookies_and_preserves_multi_cookies() {
        let headers = vec![(
            "Cookie".to_string(),
            "theme=dark; gw_session=stale_tok; foo=bar; gw_session=valid_tok".to_string(),
        )];
        assert_eq!(extract_session_token(&headers), Some("stale_tok"));
        assert_eq!(
            extract_session_tokens(&headers),
            vec!["stale_tok", "valid_tok"]
        );
    }

    #[test]
    fn global_api_key_policy_allows_dashboard_apis_but_blocks_html_pages_and_password_routes() {
        assert!(allows_global_api_key_on_ui_route(
            UiRouteKind::ProtectedApi,
            "/api/v1/dashboard/muse/accounts/update"
        ));
        assert!(!allows_global_api_key_on_ui_route(
            UiRouteKind::ProtectedPage,
            "/dashboard"
        ));
        assert!(!allows_global_api_key_on_ui_route(
            UiRouteKind::ProtectedApi,
            "/api/v1/auth/change-password"
        ));
        assert!(!allows_global_api_key_on_ui_route(
            UiRouteKind::ProtectedApi,
            "/api/v1/auth/settings"
        ));
    }

    #[test]
    fn secure_cookie_requires_explicit_config_or_trusted_proxy() {
        let forwarded_headers = vec![(
            "Forwarded".to_string(),
            "for=192.0.2.1;proto=https, for=10.0.0.1;proto=http".to_string(),
        )];
        let default_cfg = Config::default();
        assert!(
            !format_session_cookie_for_config(&default_cfg, &forwarded_headers, "tok", 3600)
                .contains("; Secure;")
        );

        let strict_https_cfg = Config {
            ui_cookie_secure: true,
            ..Config::default()
        };
        assert!(
            format_session_cookie_for_config(&strict_https_cfg, &[], "tok", 3600)
                .contains("; Secure;")
        );
        assert!(format_clear_cookie_for_config(&strict_https_cfg, &[]).contains("; Secure;"));

        let trusted_proxy_cfg = Config {
            ui_trust_proxy_headers: true,
            ..Config::default()
        };
        assert!(format_session_cookie_for_config(
            &trusted_proxy_cfg,
            &forwarded_headers,
            "tok",
            3600
        )
        .contains("; Secure;"));

        let quoted_ext_headers = vec![(
            "Forwarded".to_string(),
            "for=192.0.2.1;edge=\"west,primary\";proto=https, for=10.0.0.1;proto=http".to_string(),
        )];
        assert!(format_session_cookie_for_config(
            &trusted_proxy_cfg,
            &quoted_ext_headers,
            "tok",
            3600
        )
        .contains("; Secure;"));
    }

    #[test]
    fn client_ip_key_uses_forwarded_identity_only_when_proxy_trusted() {
        let headers = vec![
            (
                "Forwarded".to_string(),
                "for=\"[2001:db8::42]:54321\";edge=\"a,b\";proto=https, for=10.0.0.1".to_string(),
            ),
            ("X-Forwarded-For".to_string(), "198.51.100.7".to_string()),
        ];
        let direct_cfg = Config::default();
        assert_eq!(
            resolve_client_ip_key("127.0.0.1", &direct_cfg, &headers),
            "127.0.0.1"
        );

        let trusted_cfg = Config {
            ui_trust_proxy_headers: true,
            ..Config::default()
        };
        assert_eq!(
            resolve_client_ip_key("127.0.0.1", &trusted_cfg, &headers),
            "2001:db8::42"
        );

        let xff_only = vec![(
            "X-Forwarded-For".to_string(),
            "203.0.113.10, 10.0.0.2".to_string(),
        )];
        assert_eq!(
            resolve_client_ip_key("127.0.0.1", &trusted_cfg, &xff_only),
            "203.0.113.10"
        );
    }
}
