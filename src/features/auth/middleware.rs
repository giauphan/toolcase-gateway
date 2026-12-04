//! HTTP UI authentication middleware and cookie handling.

use super::http_helpers::{write_json_response_opts, write_redirect};
use super::policy::{
    accept_prefers_html, accept_prefers_json, classify_ui_route, sanitize_next_path,
    url_encode_component, UiRouteKind,
};
use super::session::SESSION_COOKIE_NAME;
use crate::config::{Config, ConfigStore};
use crate::http::Request;
use crate::rewrite::escape_json_string;
use std::io;
use std::net::TcpStream;

/// Extracts the `gw_session` cookie token from inbound HTTP headers.
pub fn extract_session_token(headers: &[(String, String)]) -> Option<&str> {
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("cookie") {
            for part in value.split(';') {
                let trimmed = part.trim();
                if let Some(val) = trimmed.strip_prefix(&format!("{SESSION_COOKIE_NAME}=")) {
                    let token = val.trim();
                    if !token.is_empty() {
                        return Some(token);
                    }
                }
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
    if let Some(fwd) = crate::http::header_value(headers, "forwarded") {
        // Parse RFC 7239 comma-separated proxy elements and inspect the client-facing hop.
        if let Some(first_hop) = fwd.split(',').next() {
            if first_hop.split(';').any(|part| {
                part.split_once('=').is_some_and(|(k, v)| {
                    k.trim().eq_ignore_ascii_case("proto")
                        && v.trim().trim_matches('"').eq_ignore_ascii_case("https")
                })
            }) {
                return true;
            }
        }
    }
    false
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

/// Enforces authentication middleware across all UI pages, UI APIs, and module UI routes.
/// Non-UI API, proxy, provider, and MCP routes pass through untouched (`Ok(None)`).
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

    let raw_token = extract_session_token(&request.headers);
    if let Some(token) = raw_token {
        if store.ui_auth().validate_session(token).is_some() {
            return Ok(None);
        }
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

    let msg = escape_json_string("Authentication required. Please sign in at /login.");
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
        extract_session_token, format_clear_cookie_for_config, format_session_cookie_for_config,
    };
    use crate::config::Config;

    #[test]
    fn extracts_session_cookie_ignoring_other_cookies() {
        let headers = vec![(
            "Cookie".to_string(),
            "theme=dark; gw_session=tok_abc123; foo=bar".to_string(),
        )];
        assert_eq!(extract_session_token(&headers), Some("tok_abc123"));
    }

    #[test]
    fn secure_cookie_requires_explicit_config_or_trusted_proxy() {
        let forwarded_headers = vec![(
            "Forwarded".to_string(),
            "for=192.0.2.1;proto=https, for=10.0.0.1;proto=http".to_string(),
        )];
        // Default config ignores untrusted client forwarding headers.
        let default_cfg = Config::default();
        assert!(
            !format_session_cookie_for_config(&default_cfg, &forwarded_headers, "tok", 3600)
                .contains("; Secure;")
        );

        // Explicit ui_cookie_secure emits Secure even with no forwarding headers.
        let strict_https_cfg = Config {
            ui_cookie_secure: true,
            ..Config::default()
        };
        assert!(
            format_session_cookie_for_config(&strict_https_cfg, &[], "tok", 3600)
                .contains("; Secure;")
        );
        assert!(format_clear_cookie_for_config(&strict_https_cfg, &[]).contains("; Secure;"));

        // Trusted proxy mode derives Secure from multi-hop Forwarded / X-Forwarded-Proto.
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
    }
}
