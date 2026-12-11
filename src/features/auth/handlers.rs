//! HTTP API handlers for `/api/v1/auth/*` endpoints.

use super::http_helpers::{
    parse_json_body, require_method, validate_json_mutation, write_json_response,
    write_json_response_opts,
};
use super::middleware::{
    client_ip_key, find_valid_session, format_clear_cookie_for_config,
    format_session_cookie_for_config, revoke_all_request_sessions,
};
use super::page_handlers::{handle_login_route, handle_logout_page_route};
use super::password_change::handle_auth_change_password;
use super::policy::sanitize_next_path;
use super::session::{AuthCredentialSource, CredentialCheck, SessionCreateError, SetupAdminError};
use crate::config::ConfigStore;
use crate::http::{write_error, Request};
use serde::Deserialize;
use std::io;
use std::net::TcpStream;

#[derive(Deserialize)]
struct AuthCredentialsPayload {
    username: String,
    password: String,
    #[serde(default)]
    next: Option<String>,
}

/// Dispatches public `/login`, `/logout`, and `/api/v1/auth/*` endpoints before UI auth middleware.
pub fn dispatch_auth_route(
    client: &mut TcpStream,
    request: &Request,
    store: &ConfigStore,
    clean_path: &str,
) -> io::Result<Option<u16>> {
    match clean_path {
        "/login" => handle_login_route(client, request, store).map(Some),
        "/logout" => handle_logout_page_route(client, request, store).map(Some),
        "/api/v1/auth/status" => handle_auth_status(client, request, store).map(Some),
        "/api/v1/auth/setup" => handle_auth_setup(client, request, store).map(Some),
        "/api/v1/auth/login" => handle_auth_login(client, request, store).map(Some),
        "/api/v1/auth/logout" => handle_auth_logout(client, request, store).map(Some),
        _ => Ok(None),
    }
}

/// Dispatches authenticated UI auth management endpoints after `enforce_ui_auth`.
pub fn dispatch_protected_auth_route(
    client: &mut TcpStream,
    request: &Request,
    store: &ConfigStore,
    clean_path: &str,
) -> io::Result<Option<u16>> {
    match clean_path {
        "/api/v1/auth/change-password" => {
            handle_auth_change_password(client, request, store).map(Some)
        }
        _ => Ok(None),
    }
}

fn handle_auth_status(
    client: &mut TcpStream,
    request: &Request,
    store: &ConfigStore,
) -> io::Result<u16> {
    if let Some(status) = require_method(client, request, "GET", "auth status")? {
        return Ok(status);
    }
    let config = store.snapshot();
    let auth = store.ui_auth();
    let (cred_source, configured_user) = auth.credential_source(&config);
    let needs_setup = matches!(cred_source, AuthCredentialSource::Unconfigured);
    let session = find_valid_session(&auth, &request.headers);
    let authenticated = !config.ui_auth_enabled || session.is_some();
    let username = session.map(|s| s.username);

    let payload = serde_json::json!({
        "ok": true,
        "auth_enabled": config.ui_auth_enabled,
        "authenticated": authenticated,
        "needs_setup": needs_setup,
        "username": username,
        "default_username": if needs_setup { Some(configured_user) } else { None },
    });
    write_json_response(client, 200, "OK", None, &payload)?;
    Ok(200)
}

fn handle_auth_setup(
    client: &mut TcpStream,
    request: &Request,
    store: &ConfigStore,
) -> io::Result<u16> {
    if let Some(status) = require_method(client, request, "POST", "auth setup")? {
        return Ok(status);
    }
    if let Some(status) = validate_json_mutation(client, request)? {
        return Ok(status);
    }
    let payload: AuthCredentialsPayload = match parse_json_body(client, &request.body)? {
        Ok(p) => p,
        Err(status) => return Ok(status),
    };

    let config = store.snapshot();
    let auth = store.ui_auth();
    let username =
        match auth.setup_initial_admin_checked(&config, &payload.username, &payload.password) {
            Ok(u) => u,
            Err(SetupAdminError::AlreadyConfigured) => {
                write_error(
                    client,
                    403,
                    "Forbidden",
                    "Admin account is already configured",
                )?;
                return Ok(403);
            }
            Err(SetupAdminError::Validation(msg)) => {
                write_error(client, 400, "Bad Request", &msg)?;
                return Ok(400);
            }
            Err(SetupAdminError::Storage(msg)) => {
                return write_storage_unavailable(client, &msg);
            }
        };

    let token = match auth.create_session(&username, config.ui_session_ttl_secs) {
        Ok(t) => t,
        Err(SessionCreateError::CommittedExpired { evicted_session }) => {
            let resp = serde_json::json!({
                "ok": false,
                "username": username,
                "session_expired": true,
                "evicted_session": evicted_session,
                "error": { "message": "Admin account configured, but the initial session expired; please sign in." },
                "message": "Admin account configured, but the initial session expired; please sign in."
            });
            write_json_response(client, 503, "Service Unavailable", None, &resp)?;
            return Ok(503);
        }
        Err(err) => {
            write_error(
                client,
                500,
                "Internal Server Error",
                &format!("Admin created, but failed to persist session: {err}"),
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
    let next_path = sanitize_next_path(payload.next.as_deref());
    let resp = serde_json::json!({
        "ok": true,
        "username": username,
        "next": next_path,
        "message": "Admin account configured"
    });
    write_json_response(client, 200, "OK", Some(&cookie), &resp)?;
    Ok(200)
}

pub(super) fn acquire_attempt_or_429<'a>(
    client: &mut TcpStream,
    auth: &'a super::session::UiAuthState,
    peer_ip: &str,
) -> io::Result<Result<super::session::LoginAttemptGuard<'a>, u16>> {
    match auth.acquire_login_attempt(peer_ip) {
        Ok(guard) => Ok(Ok(guard)),
        Err(retry_after) => {
            let retry_hdr = retry_after.to_string();
            let resp = serde_json::json!({
                "error": { "message": format!("Too many failed login attempts. Retry in {retry_after}s.") },
                "message": format!("Too many failed login attempts. Retry in {retry_after}s."),
                "retry_after_secs": retry_after
            });
            write_json_response_opts(
                client,
                429,
                "Too Many Requests",
                None,
                &[("Retry-After", &retry_hdr)],
                &resp,
                true,
            )?;
            Ok(Err(429))
        }
    }
}

pub(super) fn write_storage_unavailable(client: &mut TcpStream, msg: &str) -> io::Result<u16> {
    write_error(client, 503, "Service Unavailable", msg)?;
    Ok(503)
}

fn handle_auth_login(
    client: &mut TcpStream,
    request: &Request,
    store: &ConfigStore,
) -> io::Result<u16> {
    if let Some(status) = require_method(client, request, "POST", "auth login")? {
        return Ok(status);
    }
    if let Some(status) = validate_json_mutation(client, request)? {
        return Ok(status);
    }
    let payload: AuthCredentialsPayload = match parse_json_body(client, &request.body)? {
        Ok(p) => p,
        Err(status) => return Ok(status),
    };

    let config = store.snapshot();
    let auth = store.ui_auth();

    if auth.has_storage_error(&config) {
        return write_storage_unavailable(client, "UI credential storage is currently unavailable");
    }

    if auth.needs_setup(&config) {
        write_error(
            client,
            409,
            "Conflict",
            "Initial admin setup is required before login",
        )?;
        return Ok(409);
    }

    let peer_ip = client_ip_key(client, &config, &request.headers);
    let attempt = match acquire_attempt_or_429(client, &auth, &peer_ip)? {
        Ok(guard) => guard,
        Err(status) => return Ok(status),
    };

    let credential_version =
        match auth.verify_credentials_checked(&config, &payload.username, &payload.password) {
            CredentialCheck::Verified { credential_version } => {
                attempt.commit_success();
                credential_version
            }
            CredentialCheck::Invalid => {
                attempt.commit_failure();
                write_error(client, 401, "Unauthorized", "Invalid username or password")?;
                return Ok(401);
            }
            CredentialCheck::StorageError(err) => {
                attempt.release_neutral();
                return write_storage_unavailable(
                    client,
                    &format!("UI credential storage unavailable: {err}"),
                );
            }
        };
    let clean_user = payload.username.trim().to_string();
    let token = match auth.create_session_for_version(
        &clean_user,
        config.ui_session_ttl_secs,
        credential_version,
    ) {
        Ok(t) => t,
        Err(SessionCreateError::StaleCredentials) => {
            write_error(
                client,
                401,
                "Unauthorized",
                "Credentials changed during sign-in; please retry",
            )?;
            return Ok(401);
        }
        Err(err @ SessionCreateError::CommittedExpired { evicted_session }) => {
            let msg = err.to_string();
            let resp = serde_json::json!({
                "ok": false,
                "session_expired": true,
                "evicted_session": evicted_session,
                "error": { "message": msg },
                "message": msg
            });
            write_json_response(client, 503, "Service Unavailable", None, &resp)?;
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
    let next_path = sanitize_next_path(payload.next.as_deref());
    let resp = serde_json::json!({
        "ok": true,
        "username": clean_user,
        "next": next_path
    });
    write_json_response(client, 200, "OK", Some(&cookie), &resp)?;
    Ok(200)
}

fn handle_auth_logout(
    client: &mut TcpStream,
    request: &Request,
    store: &ConfigStore,
) -> io::Result<u16> {
    if let Some(status) = require_method(client, request, "POST", "auth logout")? {
        return Ok(status);
    }
    if let Some(status) = validate_json_mutation(client, request)? {
        return Ok(status);
    }
    if let Err(err) = revoke_all_request_sessions(&store.ui_auth(), &request.headers) {
        write_error(
            client,
            500,
            "Internal Server Error",
            &format!("Failed to persist session revocation: {err}"),
        )?;
        return Ok(500);
    }
    let config = store.snapshot();
    let clear = format_clear_cookie_for_config(&config, &request.headers);
    write_json_response(
        client,
        200,
        "OK",
        Some(&clear),
        &serde_json::json!({ "ok": true }),
    )?;
    Ok(200)
}
