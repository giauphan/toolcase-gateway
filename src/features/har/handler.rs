use std::io::{self, Write};
use std::net::TcpStream;

use crate::config::{Config, ConfigStore};
use crate::rewrite::escape_json_string;

use super::parser::extract_muse_config_from_har;
use super::storage::persist_muse_env_with_removed;
use super::types::{
    mask_secret, safe_ws_url, AppliedField, ApplyReport, EnvReport, HarExtractError,
    SANITIZED_HAR_COOKIE_WARNING,
};

pub fn write_current_config(client: &mut TcpStream, config: &Config) -> io::Result<()> {
    let fields = vec![
        (!config.museai_ws_url.is_empty()).then(|| AppliedField {
            key: "ws_url",
            value: safe_ws_url(&config.museai_ws_url),
            masked: config.museai_ws_url.contains('?'),
        }),
        (!config.museai_base_url.is_empty()).then(|| AppliedField {
            key: "base_url",
            value: config.museai_base_url.clone(),
            masked: false,
        }),
        (!config.museai_access_token.is_empty()).then(|| AppliedField {
            key: "access_token",
            value: mask_secret(&config.museai_access_token),
            masked: true,
        }),
        (!config.museai_notary_token.is_empty()).then(|| AppliedField {
            key: "notary_token",
            value: mask_secret(&config.museai_notary_token),
            masked: true,
        }),
        (!config.museai_vm_id.is_empty()).then(|| AppliedField {
            key: "vm_id",
            value: config.museai_vm_id.clone(),
            masked: false,
        }),
        (!config.museai_cookie.is_empty()).then(|| AppliedField {
            key: "cookie",
            value: mask_secret(&config.museai_cookie),
            masked: true,
        }),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    let body = serde_json::json!({
        "source": "current",
        "config": fields,
        "pool": {
            "round_robin_enabled": config.museai_round_robin_enabled,
            "rotation_strategy": config.museai_rotation_strategy,
            "max_concurrent_per_account": config.museai_max_concurrent_per_account,
            "pool_wait_timeout_secs": config.museai_pool_wait_timeout_secs,
            "account_cooldown_secs": config.museai_account_cooldown_secs,
            "session_cache_ttl_secs": config.museai_session_cache_ttl_secs,
            "queue_workers": config.museai_queue_workers,
            "max_queue_depth": config.museai_max_queue_depth,
            "thread_retention_secs": config.museai_thread_retention_secs,
        }
    });
    let body = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
    write!(
        client,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )?;
    client.flush()
}

pub fn apply_har_config(
    client: &mut TcpStream,
    body: &[u8],
    store: &ConfigStore,
) -> io::Result<()> {
    apply_har_config_for_path(client, "", body, store)
}

fn extract_query_param(path: &str, key: &str) -> Option<String> {
    let query = path.split_once('?')?.1;
    let parsed = super::parser::parse_query(query);
    parsed
        .into_iter()
        .find(|(k, v)| k.eq_ignore_ascii_case(key) && !v.trim().is_empty())
        .map(|(_, v)| v.trim().to_string())
}

pub fn apply_har_config_for_path(
    client: &mut TcpStream,
    request_path: &str,
    body: &[u8],
    store: &ConfigStore,
) -> io::Result<()> {
    let extracted = match extract_muse_config_from_har(body) {
        Ok(v) => v,
        Err(e) => {
            let msg = match e {
                HarExtractError::InvalidJson(_) => "HAR is not valid JSON".to_string(),
                HarExtractError::NotHar => "Not a HAR file (missing log.entries)".to_string(),
                HarExtractError::NoMuseEntries => {
                    "No Muse WebSocket or REST entries found in HAR".to_string()
                }
            };
            return write_json_error(client, 400, "Bad Request", &msg);
        }
    };

    let account_label = extract_query_param(request_path, "account")
        .or_else(|| extract_query_param(request_path, "label"));
    let is_pool_add = account_label.is_some()
        || extract_query_param(request_path, "mode").is_some_and(|m| m.eq_ignore_ascii_case("add"));

    let mut cleared_env_keys: Vec<&'static str> = Vec::new();
    let (kept, effective, pool_account_label) = if is_pool_add {
        let label = account_label
            .unwrap_or_else(|| format!("muse-{}", store.muse_pool().account_count() + 1));
        let snap = store.snapshot();
        let acc = crate::providers::museai::accounts::MuseAccount {
            id: String::new(),
            label,
            base_url: extracted
                .base_url
                .clone()
                .unwrap_or_else(|| snap.museai_base_url.clone()),
            cookie: extracted.cookie.clone().unwrap_or_default(),
            ws_url: extracted.ws_url.clone().unwrap_or_default(),
            vm_id: extracted.vm_id.clone().unwrap_or_default(),
            access_token: extracted.access_token.clone().unwrap_or_default(),
            notary_token: extracted.notary_token.clone().unwrap_or_default(),
            proxy_url: None,
            enabled: true,
        }
        .normalized(store.muse_pool().account_count());
        let effective = std::sync::Arc::new(acc.apply_to_config(&snap));
        let saved_label = acc.label.clone();
        if let Err(err) = store.add_muse_accounts_persisted(vec![acc]) {
            return write_json_error(client, 500, "Internal Server Error", &err);
        }
        (Vec::new(), effective, Some(saved_label))
    } else {
        let kept = {
            let mut guard = store.write_guard();
            // Prevent cross-account Frankensessions: if a sanitized HAR (`cookie == None`) switches
            // to a different `vm_id`, clear the old account's cookie & notary_token so Account A's
            // cookie never pairs with Account B's VM (which triggers WebSocket HTTP 403).
            let vm_switched_without_cookie = extracted.cookie.is_none()
                && extracted.vm_id.as_deref().is_some_and(|new_vm| {
                    !guard.museai_vm_id.is_empty() && new_vm != guard.museai_vm_id
                });
            let mut kept = extracted.keep_fields(&guard);
            if vm_switched_without_cookie {
                guard.museai_cookie.clear();
                kept.retain(|k| *k != "cookie");
                cleared_env_keys.push("GW_MUSEAI_COOKIE");
                if extracted.notary_token.is_none() {
                    guard.museai_notary_token.clear();
                    kept.retain(|k| *k != "notary_token");
                    cleared_env_keys.push("GW_MUSEAI_NOTARY_TOKEN");
                }
            }
            if let Some(v) = &extracted.ws_url {
                guard.museai_ws_url = v.clone();
            }
            if let Some(v) = &extracted.base_url {
                guard.museai_base_url = v.clone();
            }
            if let Some(v) = &extracted.access_token {
                guard.museai_access_token = v.clone();
            }
            if let Some(v) = &extracted.notary_token {
                guard.museai_notary_token = v.clone();
            }
            if let Some(v) = &extracted.vm_id {
                guard.museai_vm_id = v.clone();
            }
            if let Some(v) = &extracted.cookie {
                guard.museai_cookie = v.clone();
            }
            kept
        };
        store.sync_default_muse_account_from_config();
        (kept, store.snapshot(), None)
    };

    let applied = vec![
        extracted.ws_url.as_ref().map(|v| AppliedField {
            key: "ws_url",
            value: safe_ws_url(v),
            masked: v.contains('?'),
        }),
        extracted.base_url.as_ref().map(|v| AppliedField {
            key: "base_url",
            value: v.clone(),
            masked: false,
        }),
        extracted.access_token.as_ref().map(|v| AppliedField {
            key: "access_token",
            value: mask_secret(v),
            masked: true,
        }),
        extracted.notary_token.as_ref().map(|v| AppliedField {
            key: "notary_token",
            value: mask_secret(v),
            masked: true,
        }),
        extracted.vm_id.as_ref().map(|v| AppliedField {
            key: "vm_id",
            value: v.clone(),
            masked: false,
        }),
        extracted.cookie.as_ref().map(|v| AppliedField {
            key: "cookie",
            value: mask_secret(v),
            masked: true,
        }),
    ]
    .into_iter()
    .flatten()
    .collect();

    let config = vec![
        (!effective.museai_ws_url.is_empty()).then(|| AppliedField {
            key: "ws_url",
            value: safe_ws_url(&effective.museai_ws_url),
            masked: effective.museai_ws_url.contains('?'),
        }),
        (!effective.museai_base_url.is_empty()).then(|| AppliedField {
            key: "base_url",
            value: effective.museai_base_url.clone(),
            masked: false,
        }),
        (!effective.museai_access_token.is_empty()).then(|| AppliedField {
            key: "access_token",
            value: mask_secret(&effective.museai_access_token),
            masked: true,
        }),
        (!effective.museai_notary_token.is_empty()).then(|| AppliedField {
            key: "notary_token",
            value: mask_secret(&effective.museai_notary_token),
            masked: true,
        }),
        (!effective.museai_vm_id.is_empty()).then(|| AppliedField {
            key: "vm_id",
            value: effective.museai_vm_id.clone(),
            masked: false,
        }),
        (!effective.museai_cookie.is_empty()).then(|| AppliedField {
            key: "cookie",
            value: mask_secret(&effective.museai_cookie),
            masked: true,
        }),
    ]
    .into_iter()
    .flatten()
    .collect();

    let env = if is_pool_add {
        EnvReport::SkippedNoFields
    } else {
        let env_pairs: Vec<(&str, &str)> = [
            ("GW_MUSEAI_WS_URL", effective.museai_ws_url.as_str()),
            ("GW_MUSEAI_BASE_URL", effective.museai_base_url.as_str()),
            (
                "GW_MUSEAI_ACCESS_TOKEN",
                effective.museai_access_token.as_str(),
            ),
            (
                "GW_MUSEAI_NOTARY_TOKEN",
                effective.museai_notary_token.as_str(),
            ),
            ("GW_MUSEAI_VM_ID", effective.museai_vm_id.as_str()),
            ("GW_MUSEAI_COOKIE", effective.museai_cookie.as_str()),
        ]
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .collect();

        if env_pairs.is_empty() && cleared_env_keys.is_empty() {
            EnvReport::SkippedNoFields
        } else {
            let path = &store.env_file;
            match persist_muse_env_with_removed(path, &env_pairs, &cleared_env_keys) {
                Ok(()) => EnvReport::Written {
                    path: path.display().to_string(),
                    keys: env_pairs.into_iter().map(|(k, _)| k.to_string()).collect(),
                },
                Err(e) => EnvReport::Failed {
                    path: path.display().to_string(),
                    message: e.to_string(),
                },
            }
        }
    };

    if !is_pool_add {
        if let Err(e) = store.save_to_persistent_file() {
            eprintln!("[warn] failed to save persistent config after HAR apply: {e}");
        }
    }

    let warning = (extracted.cookie.is_none() && effective.museai_cookie.is_empty())
        .then(|| SANITIZED_HAR_COOKIE_WARNING.to_string());

    let report = ApplyReport {
        applied,
        config,
        kept,
        env,
        account: pool_account_label,
        warning,
    };
    let body = serde_json::to_string(&report).unwrap_or_else(|_| "{}".to_string());
    write!(
        client,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )?;
    client.flush()
}

pub fn write_json_error(
    client: &mut TcpStream,
    status: u16,
    reason: &str,
    message: &str,
) -> io::Result<()> {
    let body = format!(
        r#"{{"error":{{"message":"{}"}}}}"#,
        escape_json_string(message)
    );
    write!(
        client,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )?;
    client.flush()
}
