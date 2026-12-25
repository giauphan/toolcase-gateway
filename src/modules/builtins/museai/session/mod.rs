mod bootstrap;

pub use bootstrap::{
    bootstrap_museai_config, bootstrap_museai_config_cached, bootstrap_museai_config_for_lease,
    bootstrap_museai_config_with_options,
};

use crate::config::Config;
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

const NOTARY_EXPIRY_SKEW_SECS: u64 = 15;

pub(super) fn debug_log(msg: &str) {
    if std::env::var("MUSEAI_DEBUG").is_ok() {
        crate::runtime::logger::log_message("DEBUG", "museai_session", msg);
    }
}

pub(crate) fn current_notary_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn append_query_component(url: &mut String, key: &str, value: &str) {
    url.push(if url.contains('?') { '&' } else { '?' });
    url.push_str(key);
    url.push('=');
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                url.push(char::from(byte));
            }
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                url.push('%');
                url.push(char::from(HEX[(byte >> 4) as usize]));
                url.push(char::from(HEX[(byte & 0x0f) as usize]));
            }
        }
    }
}

fn percent_decode_query_val(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let hex = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn is_allowed_muse_ws_authority(authority_path: &str) -> bool {
    let host = authority_path
        .split('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host == "metaaivm.com" || host.ends_with(".metaaivm.com")
}

pub(crate) fn is_valid_vm_id(id: &str) -> bool {
    let trimmed = id.trim();
    !trimmed.is_empty() && trimmed != "." && trimmed != "vm-438"
}

/// Validates an endorsed CVM `endorsement.v1...` notary token against:
/// 1. Unendorsed `delegation.*` tokens (require browser IndexedDB ECDSA `.endorse(token, "/v1/noise")`).
/// 2. Embedded `restrictions` `timeout:<unix_secs>` expiration (with 15s clock-skew margin).
/// 3. Embedded `restrictions` `hostname:<vm_id>.metaaivm.com` binding against `expected_vm_id`
///    so a VM migration never forwards a stale notary token bound to the old CVM (`HTTP 403`).
pub fn is_usable_ws_notary_token_at(
    token: &str,
    expected_vm_id: Option<&str>,
    now_epoch: u64,
) -> bool {
    use base64::Engine as _;

    let trimmed = token.trim();
    if trimmed.is_empty() || trimmed.starts_with("delegation.") {
        return false;
    }
    let Some(rest) = trimmed.strip_prefix("endorsement.v1.") else {
        return true;
    };
    let Some(claims_b64) = rest.split('.').next() else {
        return true;
    };
    let unpadded = claims_b64.trim_end_matches('=');
    let Ok(decoded) = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(unpadded)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(unpadded))
    else {
        return true;
    };
    let Ok(claims) = serde_json::from_slice::<serde_json::Value>(&decoded) else {
        return true;
    };
    let Some(restrictions) = claims.get("restrictions").and_then(|v| v.as_array()) else {
        return true;
    };
    let clean_vm = expected_vm_id
        .map(str::trim)
        .filter(|id| is_valid_vm_id(id));

    for item in restrictions.iter().filter_map(|v| v.as_str()) {
        if let Some(ts_str) = item.strip_prefix("timeout:") {
            let Ok(exp_epoch) = ts_str.trim().parse::<u64>() else {
                return false;
            };
            if now_epoch > 0 && exp_epoch <= now_epoch.saturating_add(NOTARY_EXPIRY_SKEW_SECS) {
                return false;
            }
        } else if let Some(host_raw) = item.strip_prefix("hostname:") {
            if let Some(vm) = clean_vm {
                let host = host_raw.trim().to_ascii_lowercase();
                if let Some(token_vm) = host.strip_suffix(".metaaivm.com") {
                    if !token_vm.is_empty()
                        && token_vm != "hatch"
                        && !token_vm.eq_ignore_ascii_case(vm)
                    {
                        return false;
                    }
                }
            }
        }
    }
    true
}

pub fn is_usable_ws_notary_token_for_vm(token: &str, expected_vm_id: Option<&str>) -> bool {
    is_usable_ws_notary_token_at(token, expected_vm_id, current_notary_unix_secs())
}

pub fn is_usable_ws_notary_token(token: &str) -> bool {
    is_usable_ws_notary_token_for_vm(token, None)
}

/// Returns the active notary token when usable for `config.museai_vm_id`, or `""` when expired or bound to a migrated VM.
pub fn effective_ws_notary_token(config: &Config) -> &str {
    let trimmed = config.museai_notary_token.trim();
    if is_usable_ws_notary_token_for_vm(trimmed, Some(&config.museai_vm_id)) {
        trimmed
    } else {
        ""
    }
}

pub fn build_museai_ws_url(config: &Config, request_id: &str) -> io::Result<String> {
    let configured = config.museai_ws_url.as_str();

    let (base_url, query_str) = if let Some(idx) = configured.find('?') {
        (&configured[..idx], &configured[idx + 1..])
    } else {
        (configured, "")
    };

    if !base_url.is_empty() {
        let (scheme, rest) = base_url.split_once("://").ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Invalid WebSocket URL scheme")
        })?;
        if !scheme.eq_ignore_ascii_case("wss") || !is_allowed_muse_ws_authority(rest) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Untrusted Muse WebSocket URL host",
            ));
        }
    }

    let mut parsed_query = std::collections::HashMap::new();
    for pair in query_str.split('&').filter(|s| !s.is_empty()) {
        let mut parts = pair.splitn(2, '=');
        if let (Some(k), Some(v)) = (parts.next(), parts.next()) {
            parsed_query.insert(k.to_string(), percent_decode_query_val(v));
        }
    }

    let base_lower = base_url.to_ascii_lowercase();
    let shared = base_lower.contains("metaaivm.com") && !base_lower.contains("hatch.metaaivm.com");
    let mut url = if shared || base_url.is_empty() {
        "wss://hatch.metaaivm.com/v1/noise".to_string()
    } else {
        base_url.to_string()
    };
    if url.ends_with('/') {
        url.pop();
    }
    if !url.ends_with("/v1/noise") {
        url.push_str("/v1/noise");
    }

    let vm_id = if is_valid_vm_id(&config.museai_vm_id) {
        config.museai_vm_id.trim().to_string()
    } else if let Some(v) = parsed_query.get("vm_id").filter(|v| is_valid_vm_id(v)) {
        v.trim().to_string()
    } else if shared {
        base_url
            .split("://")
            .nth(1)
            .unwrap_or("")
            .split('.')
            .next()
            .unwrap_or(".")
            .to_string()
    } else {
        ".".to_string()
    };

    let auth_token = if !config.museai_access_token.trim().is_empty() {
        config.museai_access_token.trim().to_string()
    } else if let Some(v) = parsed_query
        .get("auth_token")
        .or_else(|| parsed_query.get("access_token"))
    {
        v.trim().to_string()
    } else {
        String::new()
    };
    if auth_token.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Muse.ai WebSocket configuration is missing auth_token",
        ));
    }

    let vm_check = is_valid_vm_id(&vm_id).then_some(vm_id.as_str());
    let notary_token = if is_usable_ws_notary_token_for_vm(&config.museai_notary_token, vm_check) {
        config.museai_notary_token.trim().to_string()
    } else if let Some(v) = parsed_query
        .get("notary_token")
        .filter(|v| is_usable_ws_notary_token_for_vm(v, vm_check))
    {
        v.trim().to_string()
    } else {
        String::new()
    };

    let app_id = parsed_query
        .get("app_id")
        .map(|s| s.as_str())
        .unwrap_or("hatch-web");

    append_query_component(&mut url, "vm_id", &vm_id);
    append_query_component(&mut url, "auth_token", &auth_token);
    if !notary_token.is_empty() {
        append_query_component(&mut url, "notary_token", &notary_token);
    }
    append_query_component(&mut url, "app_id", app_id);
    append_query_component(&mut url, "request_id", request_id);

    Ok(url)
}

fn has_valid_session_vm_id(session: &serde_json::Value) -> bool {
    if session
        .get("vm_id")
        .and_then(|v| v.as_str())
        .is_some_and(is_valid_vm_id)
    {
        return true;
    }
    session
        .get("vms")
        .and_then(|v| v.as_array())
        .is_some_and(|vms| {
            vms.iter().any(|vm| {
                vm.get("vm_id")
                    .or_else(|| vm.get("id"))
                    .and_then(|v| v.as_str())
                    .is_some_and(is_valid_vm_id)
            })
        })
}

fn preferred_vm_state(session: &serde_json::Value) -> Option<&str> {
    session
        .get("vms")
        .and_then(|value| value.as_array())
        .and_then(|vms| {
            vms.iter()
                .find(|vm| vm.get("is_preferred").and_then(|value| value.as_bool()) == Some(true))
                .or_else(|| vms.iter().find(|vm| vm.get("endpoint_url").is_some()))
                .or_else(|| vms.first())
        })
        .and_then(|vm| vm.get("vm_state"))
        .and_then(|value| value.as_str())
}

pub fn validate_muse_session_readiness(session: &serde_json::Value) -> io::Result<()> {
    let status = session.get("status").and_then(|value| value.as_str());
    let state = session
        .get("vm_state")
        .and_then(|value| value.as_str())
        .or_else(|| preferred_vm_state(session));

    let Some(state) = state else {
        if status == Some("assigned") && has_valid_session_vm_id(session) {
            return Ok(());
        }
        let message = match status.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => format!("Muse VM session is missing readiness state (status={s})"),
            None => "Muse VM session is missing readiness state".to_string(),
        };
        return Err(io::Error::new(io::ErrorKind::InvalidData, message));
    };

    match state.to_ascii_uppercase().as_str() {
        "RUNNING" | "ASSIGNED" | "READY" => Ok(()),
        "UNKNOWN" => {
            if status == Some("assigned") || has_valid_session_vm_id(session) {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Muse VM session returned an unsupported readiness state",
                ))
            }
        }
        "UPDATING" | "STARTING" | "STOPPING" | "STOPPED" | "ERROR" => {
            Err(io::Error::other("Muse VM session is not ready"))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Muse VM session returned an unsupported readiness state",
        )),
    }
}

pub fn apply_muse_session_metadata(config: &mut Config, session: &serde_json::Value) {
    let selected_vm = session
        .get("vms")
        .and_then(|value| value.as_array())
        .and_then(|vms| {
            vms.iter()
                .find(|vm| vm.get("is_preferred").and_then(|value| value.as_bool()) == Some(true))
                .or_else(|| vms.iter().find(|vm| vm.get("endpoint_url").is_some()))
                .or_else(|| vms.first())
        });

    let resolved_vm_id = session
        .get("vm_id")
        .and_then(|value| value.as_str())
        .filter(|id| is_valid_vm_id(id))
        .or_else(|| {
            selected_vm.and_then(|vm| {
                vm.get("vm_id")
                    .or_else(|| vm.get("id"))
                    .and_then(|value| value.as_str())
                    .filter(|id| is_valid_vm_id(id))
            })
        });
    if let Some(vm_id) = resolved_vm_id {
        config.museai_vm_id = vm_id.trim().to_owned();
    }

    let resolved_ws_url = session
        .get("endpoint_url")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .or_else(|| {
            selected_vm
                .and_then(|vm| vm.get("endpoint_url").and_then(|value| value.as_str()))
                .map(str::trim)
                .filter(|u| !u.is_empty())
        });
    if let Some(ws_url) = resolved_ws_url {
        let trusted = ws_url.split_once("://").is_some_and(|(scheme, rest)| {
            scheme.eq_ignore_ascii_case("wss") && is_allowed_muse_ws_authority(rest)
        });
        if config.museai_ws_url.is_empty() || trusted {
            config.museai_ws_url = ws_url.to_owned();
        }
    }

    if config.museai_access_token.is_empty() {
        config.museai_access_token = session
            .get("auth_token")
            .or_else(|| session.get("access_token"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
    }

    let vm_opt = is_valid_vm_id(&config.museai_vm_id).then_some(config.museai_vm_id.as_str());
    if !is_usable_ws_notary_token_for_vm(&config.museai_notary_token, vm_opt) {
        config.museai_notary_token.clear();
    }
    if config.museai_notary_token.is_empty() {
        if let Some(notary) = session
            .get("notary_token")
            .or_else(|| selected_vm.and_then(|vm| vm.get("notary_token")))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|n| is_usable_ws_notary_token_for_vm(n, vm_opt))
        {
            config.museai_notary_token = notary.to_owned();
        }
    }
}
