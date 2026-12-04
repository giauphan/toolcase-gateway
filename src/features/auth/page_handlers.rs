//! HTML page and form handlers for `/login` and `/logout`.

use super::http_helpers::{
    extract_query_param, validate_loopback_origin, write_json_response, write_login_html,
    write_login_html_with_status, write_logout_confirm_html, write_redirect,
};
use super::middleware::{
    client_ip_key, extract_session_token, format_clear_cookie_for_config,
    format_session_cookie_for_config,
};
use super::policy::{
    accept_prefers_json, sanitize_next_path, url_decode_component, url_encode_component,
};
use super::session::{CredentialCheck, SessionCreateError};
use crate::config::ConfigStore;
use crate::http::{write_error, Request};
use std::collections::HashMap;
use std::io::{self, Write};
use std::net::TcpStream;

pub(super) fn handle_login_route(
    client: &mut TcpStream,
    request: &Request,
    store: &ConfigStore,
) -> io::Result<u16> {
    if request.method.eq_ignore_ascii_case("get") || request.method.eq_ignore_ascii_case("head") {
        let config = store.snapshot();
        let next_path = sanitize_next_path(extract_query_param(&request.path, "next").as_deref());
        if !config.ui_auth_enabled {
            write_redirect(client, &next_path, None)?;
            return Ok(302);
        }
        if let Some(token) = extract_session_token(&request.headers) {
            if store.ui_auth().validate_session(token).is_some() {
                write_redirect(client, &next_path, None)?;
                return Ok(302);
            }
        }
        let has_invalid_error =
            extract_query_param(&request.path, "error").as_deref() == Some("invalid");
        write_login_html(
            client,
            request.method.eq_ignore_ascii_case("get"),
            &next_path,
            has_invalid_error,
        )?;
        return Ok(200);
    }

    if request.method.eq_ignore_ascii_case("post") {
        return handle_login_form_post(client, request, store);
    }

    write_error(
        client,
        405,
        "Method Not Allowed",
        "login only supports GET, HEAD, and POST",
    )?;
    Ok(405)
}

fn parse_form_urlencoded(body: &[u8]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(raw) = std::str::from_utf8(body) else {
        return map;
    };
    for pair in raw.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if !k.is_empty() {
            map.insert(url_decode_component(k), url_decode_component(v));
        }
    }
    map
}

fn handle_login_form_post(
    client: &mut TcpStream,
    request: &Request,
    store: &ConfigStore,
) -> io::Result<u16> {
    if let Some(status) = validate_loopback_origin(client, request)? {
        return Ok(status);
    }
    let mut form = parse_form_urlencoded(&request.body);
    let username = form.remove("username").unwrap_or_default();
    let password = form.remove("password").unwrap_or_default();
    let username = username.as_str();
    let password = password.as_str();
    let next_query = extract_query_param(&request.path, "next");
    let next_path = sanitize_next_path(
        form.get("next")
            .map(String::as_str)
            .or(next_query.as_deref()),
    );

    let config = store.snapshot();
    let auth = store.ui_auth();
    if auth.has_storage_error(&config) {
        write_login_html_with_status(
            client,
            503,
            "Service Unavailable",
            true,
            &next_path,
            Some("Credential storage is unavailable; sign-in failed closed."),
        )?;
        return Ok(503);
    }
    if auth.needs_setup(&config) {
        write_login_html_with_status(
            client,
            409,
            "Conflict",
            true,
            &next_path,
            Some("Initial admin setup is required before signing in."),
        )?;
        return Ok(409);
    }

    let peer_ip = client_ip_key(client, &config, &request.headers);
    let attempt = match auth.acquire_login_attempt(&peer_ip) {
        Ok(guard) => guard,
        Err(retry_after) => {
            write!(
                client,
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: {retry_after}\r\nContent-Type: text/plain\r\nContent-Length: 26\r\nConnection: close\r\n\r\nToo many login attempts.\r\n"
            )?;
            client.flush()?;
            return Ok(429);
        }
    };

    match auth.verify_credentials_checked(&config, username, password) {
        CredentialCheck::Verified { credential_version } => {
            attempt.commit_success();
            let token = match auth.create_session_for_version(
                username.trim(),
                config.ui_session_ttl_secs,
                credential_version,
            ) {
                Ok(tok) => tok,
                Err(SessionCreateError::StaleCredentials) => {
                    let err_loc = format!(
                        "/login?error=invalid&next={}",
                        url_encode_component(&next_path)
                    );
                    write_redirect(client, &err_loc, None)?;
                    return Ok(302);
                }
                Err(err @ SessionCreateError::CommittedExpired { .. }) => {
                    let msg = err.to_string();
                    write_login_html_with_status(
                        client,
                        503,
                        "Service Unavailable",
                        true,
                        &next_path,
                        Some(&msg),
                    )?;
                    return Ok(503);
                }
                Err(SessionCreateError::Storage(err)) => {
                    write_error(
                        client,
                        500,
                        "Internal Server Error",
                        &format!("Failed to persist session: {err}"),
                    )?;
                    return Ok(500);
                }
            };
            let cookie = format_session_cookie_for_config(
                &config,
                &request.headers,
                &token,
                config.ui_session_ttl_secs,
            );
            write_redirect(client, &next_path, Some(&cookie))?;
            Ok(302)
        }
        CredentialCheck::StorageError(_) => {
            attempt.release_neutral();
            write_login_html_with_status(
                client,
                503,
                "Service Unavailable",
                true,
                &next_path,
                Some("Credential storage is unavailable; sign-in failed closed."),
            )?;
            Ok(503)
        }
        CredentialCheck::Invalid => {
            attempt.commit_failure();
            let err_loc = format!(
                "/login?error=invalid&next={}",
                url_encode_component(&next_path)
            );
            write_redirect(client, &err_loc, None)?;
            Ok(302)
        }
    }
}

pub(super) fn handle_logout_page_route(
    client: &mut TcpStream,
    request: &Request,
    store: &ConfigStore,
) -> io::Result<u16> {
    if request.method.eq_ignore_ascii_case("get") || request.method.eq_ignore_ascii_case("head") {
        // Never revoke sessions on GET (cross-site top-level navigation carries SameSite=Lax cookies).
        write_logout_confirm_html(client, request.method.eq_ignore_ascii_case("get"))?;
        return Ok(200);
    }
    if !request.method.eq_ignore_ascii_case("post") {
        write_error(
            client,
            405,
            "Method Not Allowed",
            "logout only supports GET, HEAD, and POST",
        )?;
        return Ok(405);
    }
    if let Some(status) = validate_loopback_origin(client, request)? {
        return Ok(status);
    }
    if let Some(token) = extract_session_token(&request.headers) {
        if let Err(err) = store.ui_auth().revoke_session(token) {
            write_error(
                client,
                500,
                "Internal Server Error",
                &format!("Failed to persist session revocation: {err}"),
            )?;
            return Ok(500);
        }
    }
    let config = store.snapshot();
    let clear = format_clear_cookie_for_config(&config, &request.headers);
    if accept_prefers_json(&request.headers) {
        write_json_response(
            client,
            200,
            "OK",
            Some(&clear),
            &serde_json::json!({ "ok": true }),
        )?;
        return Ok(200);
    }
    write_redirect(client, "/login", Some(&clear))?;
    Ok(302)
}
