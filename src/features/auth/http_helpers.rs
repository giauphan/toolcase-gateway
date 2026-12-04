//! Shared HTTP request validation and JSON/redirect/HTML response writers for UI auth adapters.

use super::policy::url_decode_component;
use crate::http::{is_loopback_origin, write_error, Request};
use serde::de::DeserializeOwned;
use std::borrow::Cow;
use std::io::{self, Write};
use std::net::TcpStream;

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

pub(super) fn write_json_response_opts(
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
        "<meta name=\"color-scheme\" content=\"light dark\">",
        "<title>Sign out — Toolcase Gateway</title>",
        "<link rel=\"icon\" type=\"image/svg+xml\" href=\"/gateway-ui/favicon.svg\">",
        "<link rel=\"stylesheet\" href=\"/gateway-ui/tokens.css?v=1\">",
        "<link rel=\"stylesheet\" href=\"/gateway-ui/login.css?v=2\">",
        "<script defer src=\"/gateway-ui/studio.js?v=2\"></script></head>",
        "<body><a class=\"ui-skip-link\" href=\"#logout-main\">Skip to sign out confirmation</a>",
        "<main class=\"login-shell\" id=\"logout-main\" tabindex=\"-1\">",
        "<header class=\"login-topbar\"><div class=\"login-brand\">",
        "<span class=\"login-logo\" aria-hidden=\"true\"><svg class=\"ui-ico\" viewBox=\"0 0 24 24\">",
        "<rect x=\"3\" y=\"3\" width=\"7\" height=\"7\" rx=\"1.5\"></rect>",
        "<rect x=\"14\" y=\"3\" width=\"7\" height=\"7\" rx=\"1.5\"></rect>",
        "<rect x=\"3\" y=\"14\" width=\"7\" height=\"7\" rx=\"1.5\"></rect>",
        "<rect x=\"14\" y=\"14\" width=\"7\" height=\"7\" rx=\"1.5\"></rect></svg></span>",
        "<span class=\"login-brand-text\">Toolcase Gateway</span></div>",
        "<button type=\"button\" class=\"theme-toggle\" id=\"theme-toggle\" aria-label=\"Switch color theme\">Dark</button></header>",
        "<section class=\"login-card\" aria-labelledby=\"logout-heading\">",
        "<div class=\"login-header\"><span class=\"login-badge\">Session</span>",
        "<h1 id=\"logout-heading\" class=\"ui-hero-title\">Sign out of Gateway UI</h1>",
        "<p class=\"login-sub\">Confirm below to end your active management session on this browser.</p></div>",
        "<form method=\"post\" action=\"/logout\">",
        "<button type=\"submit\" class=\"btn-submit\">Confirm Sign Out</button></form>",
        "<footer class=\"login-footer\"><a href=\"/dashboard\">Cancel and return to Dashboard</a></footer>",
        "</section></main></body></html>"
    );
    write!(
        client,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-cache, no-store, must-revalidate\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nContent-Security-Policy: default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; form-action 'self'; frame-ancestors 'none'\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        html.len()
    )?;
    if include_body {
        client.write_all(html.as_bytes())?;
    }
    client.flush()
}
