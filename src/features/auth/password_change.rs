//! HTTP adapter for `POST /api/v1/auth/change-password`: verifies the current credential,
//! enforces rate limits, and delegates atomic credential + session rotation to `UiAuthState`.

use super::handlers::{acquire_attempt_or_429, write_storage_unavailable};
use super::http_helpers::{
    parse_json_body, require_method, validate_json_mutation, write_json_response,
};
use super::middleware::{client_ip_key, extract_session_token, format_session_cookie_for_config};
use super::session::{
    AuthCredentialSource, CredentialCheck, PasswordChangeError, PasswordChangeOutcome,
};
use crate::config::ConfigStore;
use crate::http::{write_error, Request};
use serde::Deserialize;
use std::io;
use std::net::TcpStream;

#[derive(Deserialize)]
struct ChangePasswordPayload {
    #[serde(default)]
    current_password: String,
    new_password: String,
    #[serde(default)]
    username: Option<String>,
}

pub(super) fn handle_auth_change_password(
    client: &mut TcpStream,
    request: &Request,
    store: &ConfigStore,
) -> io::Result<u16> {
    if let Some(status) = require_method(client, request, "POST", "change-password")? {
        return Ok(status);
    }
    if let Some(status) = validate_json_mutation(client, request)? {
        return Ok(status);
    }

    let config = store.snapshot();
    let auth = store.ui_auth();
    let current_session =
        extract_session_token(&request.headers).and_then(|t| auth.validate_session(t));
    if config.ui_auth_enabled && current_session.is_none() {
        write_error(client, 401, "Unauthorized", "Authentication required")?;
        return Ok(401);
    }

    let payload: ChangePasswordPayload = match parse_json_body(client, &request.body)? {
        Ok(p) => p,
        Err(status) => return Ok(status),
    };

    let (cred_source, configured_user) = auth.credential_source(&config);
    if matches!(cred_source, AuthCredentialSource::StorageError) {
        return write_storage_unavailable(client, "UI credential storage is currently unavailable");
    }

    let active_user = current_session
        .as_ref()
        .map(|s| s.username.clone())
        .unwrap_or(configured_user);

    let peer_ip = client_ip_key(client, &config, &request.headers);
    let verified_version = if !matches!(cred_source, AuthCredentialSource::Unconfigured) {
        let attempt = match acquire_attempt_or_429(client, &auth, &peer_ip)? {
            Ok(g) => g,
            Err(status) => return Ok(status),
        };
        match auth.verify_credentials_checked(&config, &active_user, &payload.current_password) {
            CredentialCheck::Verified { credential_version } => {
                attempt.commit_success();
                Some(credential_version)
            }
            CredentialCheck::Invalid => {
                attempt.commit_failure();
                write_error(client, 401, "Unauthorized", "Current password is incorrect")?;
                return Ok(401);
            }
            CredentialCheck::StorageError(err) => {
                attempt.release_neutral();
                return write_storage_unavailable(
                    client,
                    &format!("UI credential storage unavailable: {err}"),
                );
            }
        }
    } else {
        None
    };

    let target_user = payload
        .username
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or(&active_user);

    match auth.save_credentials_and_rotate_sessions_checked(
        &config,
        target_user,
        &payload.new_password,
        config.ui_session_ttl_secs,
        verified_version,
    ) {
        Ok(PasswordChangeOutcome::RotatedWithSession {
            username: saved_user,
            token: new_token,
        }) => {
            let cookie = format_session_cookie_for_config(
                &config,
                &request.headers,
                &new_token,
                config.ui_session_ttl_secs,
            );
            let resp = serde_json::json!({
                "ok": true,
                "username": saved_user,
                "message": "UI credentials updated"
            });
            write_json_response(client, 200, "OK", Some(&cookie), &resp)?;
            Ok(200)
        }
        Ok(PasswordChangeOutcome::CommittedSessionExpired {
            username: saved_user,
        }) => {
            // Rotation already revoked prior sessions server-side; never emit a clearing
            // Set-Cookie here, so a newer sign-in from another tab keeps its valid cookie.
            let resp = serde_json::json!({
                "ok": true,
                "username": saved_user,
                "session_expired": true,
                "message": "UI credentials updated; please sign in with your new password"
            });
            write_json_response(client, 200, "OK", None, &resp)?;
            Ok(200)
        }
        Err(PasswordChangeError::Validation(msg)) => {
            write_error(client, 400, "Bad Request", &msg)?;
            Ok(400)
        }
        Err(PasswordChangeError::StaleCredentials) => {
            write_error(
                client,
                409,
                "Conflict",
                "Credentials changed during password update; please retry",
            )?;
            Ok(409)
        }
        Err(PasswordChangeError::Storage(msg)) => {
            write_error(client, 500, "Internal Server Error", &msg)?;
            Ok(500)
        }
    }
}
