//! HTTP UI authentication middleware, cookie handling, and shared HTTP response helpers.

use super::policy::{
    accept_prefers_html, accept_prefers_json, classify_ui_route, sanitize_next_path,
    url_decode_component, url_encode_component, UiRouteKind,
};
use super::session::SESSION_COOKIE_NAME;
use crate::config::{Config, ConfigStore};
use crate::http::{is_loopback_origin, write_error, Request};
use crate::rewrite::escape_json_string;
use serde::de::DeserializeOwned;
use std::borrow::Cow;
use std::io::{self, Write};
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

pub(super) fn extract_query_param(path: &str, key: &str) -> Option<String> {
    let (_, query) = path.split_once('?')?;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key && !v.trim().is_empty() {
            return Some(url_decode_component(v.trim()));
        }
    }
    None
}

pub(super) fn require_method(
    client: &mut TcpStream,
    request: &Request,
    expected: &str,
    endpoint_label: &str,
) -> io::Result<Option<u16>> {
    if request.method.eq_ignore_ascii_case(expected) {
        return Ok(None);
    }
    write_error(
        client,
        405,
        "Method Not Allowed",
        &format!("{endpoint_label} only supports {expected}"),
    )?;
    Ok(Some(405))
}

pub(super) fn validate_loopback_origin(
    client: &mut TcpStream,
    request: &Request,
) -> io::Result<Option<u16>> {
    if let Some((_, origin)) = request
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("origin"))
    {
        if !is_loopback_origin(origin) {
            write_error(
                client,
                403,
                "Forbidden",
                "Cross-origin requests from untrusted origins are prohibited",
            )?;
            return Ok(Some(403));
        }
    }
    Ok(None)
}

pub(super) fn validate_json_mutation(
    client: &mut TcpStream,
    request: &Request,
) -> io::Result<Option<u16>> {
    if let Some(status) = validate_loopback_origin(client, request)? {
        return Ok(Some(status));
    }
    let has_json_ct = request
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .is_some_and(|(_, ct)| {
            let media = ct.split(';').next().unwrap_or("").trim();
            media.eq_ignore_ascii_case("application/json")
        });
    if !request.body.is_empty() && !has_json_ct {
        write_error(
            client,
            415,
            "Unsupported Media Type",
            "Endpoint expects Content-Type: application/json",
        )?;
        return Ok(Some(415));
    }
    Ok(None)
}

pub(super) fn parse_json_body<T: DeserializeOwned>(
    client: &mut TcpStream,
    body: &[u8],
) -> io::Result<Result<T, u16>> {
    match serde_json::from_slice(body) {
        Ok(val) => Ok(Ok(val)),
        Err(e) => {
            write_error(client, 400, "Bad Request", &format!("Invalid JSON: {e}"))?;
            Ok(Err(400))
        }
    }
}

pub(super) fn write_json_response(
    client: &mut TcpStream,
    status: u16,
    reason: &str,
    cookie_header: Option<&str>,
    payload: &serde_json::Value,
) -> io::Result<()> {
    write_json_response_opts(client, status, reason, cookie_header, &[], payload, true)
}

fn write_json_response_opts(
    client: &mut TcpStream,
    status: u16,
    reason: &str,
    cookie_header: Option<&str>,
    extra_headers: &[(&str, &str)],
    payload: &serde_json::Value,
    include_body: bool,
) -> io::Result<()> {
    let body = serde_json::to_vec(payload).unwrap_or_default();
    write!(
        client,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n"
    )?;
    for (k, v) in extra_headers {
        write!(client, "{k}: {v}\r\n")?;
    }
    if let Some(cookie) = cookie_header {
        write!(client, "Set-Cookie: {cookie}\r\n")?;
    }
    write!(
        client,
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    if include_body {
        client.write_all(&body)?;
    }
    client.flush()
}

pub(super) fn write_redirect(
    client: &mut TcpStream,
    location: &str,
    cookie_header: Option<&str>,
) -> io::Result<()> {
    write!(
        client,
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nCache-Control: no-cache, no-store, must-revalidate\r\nX-Content-Type-Options: nosniff\r\n"
    )?;
    if let Some(cookie) = cookie_header {
        write!(client, "Set-Cookie: {cookie}\r\n")?;
    }
    write!(client, "Content-Length: 0\r\nConnection: close\r\n\r\n")?;
    client.flush()
}

fn escape_html_attr(raw: &str) -> Cow<'_, str> {
    if !raw
        .bytes()
        .any(|b| matches!(b, b'&' | b'"' | b'\'' | b'<' | b'>'))
    {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len() + 8);
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    Cow::Owned(out)
}

pub(super) fn write_login_html(
    client: &mut TcpStream,
    include_body: bool,
    next_path: &str,
    has_invalid_error: bool,
) -> io::Result<()> {
    let error_msg = has_invalid_error.then_some("Invalid username or password.");
    write_login_html_with_status(client, 200, "OK", include_body, next_path, error_msg)
}

pub(super) fn write_login_html_with_status(
    client: &mut TcpStream,
    status: u16,
    reason: &str,
    include_body: bool,
    next_path: &str,
    error_msg: Option<&str>,
) -> io::Result<()> {
    let mut html: Cow<'_, str> = Cow::Borrowed(include_str!("../../../assets/login.html"));
    if next_path != "/dashboard" {
        let escaped_next = escape_html_attr(next_path);
        let replacement = format!("id=\"login-next\" name=\"next\" value=\"{escaped_next}\"");
        html = Cow::Owned(html.as_ref().replace(
            "id=\"login-next\" name=\"next\" value=\"/dashboard\"",
            &replacement,
        ));
    }
    if let Some(msg) = error_msg {
        let escaped_msg = escape_html_attr(msg);
        let err_div = format!(
            "<div class=\"login-alert login-alert-err\" id=\"login-error\" role=\"alert\" aria-live=\"assertive\">{escaped_msg}</div>"
        );
        html = Cow::Owned(html.as_ref().replace(
            "<div class=\"login-alert login-alert-err is-hidden\" id=\"login-error\" role=\"alert\" aria-live=\"assertive\"></div>",
            &err_div,
        ));
    }
    write!(
        client,
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Cache-Control: no-cache, no-store, must-revalidate\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         X-Frame-Options: DENY\r\n\
         Content-Security-Policy: default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        html.len()
    )?;
    if include_body {
        client.write_all(html.as_bytes())?;
    }
    client.flush()
}

pub(super) fn write_logout_confirm_html(
    client: &mut TcpStream,
    include_body: bool,
) -> io::Result<()> {
    let html = concat!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">",
        "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">",
        "<title>Sign Out — Toolcase Gateway</title>",
        "<link rel=\"stylesheet\" href=\"/gateway-ui/login.css?v=1\"></head>",
        "<body><main class=\"login-shell\"><section class=\"login-card\">",
        "<div class=\"login-header\"><span class=\"login-badge\">Session</span>",
        "<h1>Sign out of Gateway UI</h1>",
        "<p class=\"login-sub\">Confirm below to end your active management session.</p></div>",
        "<form method=\"post\" action=\"/logout\">",
        "<button type=\"submit\" class=\"btn-submit\">Confirm Sign Out</button></form>",
        "<div class=\"login-footer\"><a href=\"/dashboard\">Cancel and return to Dashboard</a></div>",
        "</section></main></body></html>"
    );
    write!(
        client,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-cache, no-store, must-revalidate\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nContent-Security-Policy: default-src 'self'; style-src 'self'; form-action 'self'; frame-ancestors 'none'\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        html.len()
    )?;
    if include_body {
        client.write_all(html.as_bytes())?;
    }
    client.flush()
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
