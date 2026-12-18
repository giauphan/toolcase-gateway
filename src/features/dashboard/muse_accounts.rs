//! Dashboard HTTP handlers for Muse AI multi-account pool management.

use crate::config::ConfigStore;
use crate::http::write_error;
use crate::providers::museai::accounts::{
    parse_labeled_cookie_line, CooldownResetScope, MuseAccount,
};
use std::io::{self, Write};
use std::net::TcpStream;

fn write_json(client: &mut TcpStream, value: &serde_json::Value) -> io::Result<()> {
    let bytes =
        serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write!(
        client,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    )?;
    client.write_all(&bytes)?;
    client.flush()
}

fn has_ascii_scheme(url: &str, scheme: &str) -> bool {
    url.get(..scheme.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
}

fn validate_account_endpoints(acc: &MuseAccount) -> Result<(), String> {
    if !has_ascii_scheme(&acc.base_url, "http://") && !has_ascii_scheme(&acc.base_url, "https://") {
        return Err("base_url must start with http:// or https://".to_string());
    }
    if !acc.ws_url.is_empty()
        && !has_ascii_scheme(&acc.ws_url, "ws://")
        && !has_ascii_scheme(&acc.ws_url, "wss://")
    {
        return Err("ws_url must start with ws:// or wss://".to_string());
    }
    if let Some(ref raw_proxy) = acc.proxy_url {
        crate::providers::museai::transport::validate_proxy_url(raw_proxy)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn muse_pool_snapshot_json(store: &ConfigStore) -> serde_json::Value {
    let pool = store.muse_pool();
    let queue = store.muse_queue();
    let summaries = pool.summaries();
    serde_json::json!({
        "ok": true,
        "total_accounts": summaries.len(),
        "healthy_accounts": pool.healthy_account_count(),
        "cooldown_accounts": pool.cooldown_count(),
        "video_eligible_accounts": pool.video_eligible_account_count(),
        "video_cooldown_accounts": pool.video_cooldown_count(),
        "video_region_blocked_accounts": pool.video_region_blocked_count(),
        "total_in_flight": pool.total_in_flight(),
        "total_capacity": pool.total_capacity(),
        "max_concurrent_per_account": pool.max_concurrent_per_account(),
        "round_robin_enabled": pool.round_robin_enabled(),
        "rotation_strategy": pool.rotation_strategy().as_str(),
        "pool_wait_timeout_secs": pool.pool_wait_timeout_secs(),
        "queue_depth": queue.queued_len(),
        "queue_max_depth": queue.max_depth(),
        "queue_active_workers": queue.active_workers(),
        "queue_workers": queue.worker_count(),
        "accounts": summaries,
    })
}

pub fn handle_list_muse_accounts(client: &mut TcpStream, store: &ConfigStore) -> io::Result<()> {
    write_json(client, &muse_pool_snapshot_json(store))
}

#[derive(serde::Deserialize)]
struct UpsertMuseAccountsPayload {
    accounts: Option<serde_json::Value>,
    cookies: Option<serde_json::Value>,
    label: Option<String>,
    cookie: Option<String>,
    base_url: Option<String>,
    ws_url: Option<String>,
    vm_id: Option<String>,
    access_token: Option<String>,
    notary_token: Option<String>,
    proxy_url: Option<String>,
}

pub fn handle_upsert_muse_accounts(
    client: &mut TcpStream,
    body: &[u8],
    store: &ConfigStore,
) -> io::Result<()> {
    let payload: UpsertMuseAccountsPayload = match serde_json::from_slice(body) {
        Ok(p) => p,
        Err(err) => {
            return write_error(client, 400, "Bad Request", &format!("Invalid JSON: {err}"));
        }
    };

    let mut accounts = Vec::new();
    let default_base = payload
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("https://muse.ai");

    if let Some(ref val) = payload.accounts {
        extract_muse_accounts_value(
            val,
            payload.label.as_deref(),
            default_base,
            payload.proxy_url.as_deref(),
            &mut accounts,
        );
    }
    if let Some(ref val) = payload.cookies {
        extract_muse_accounts_value(
            val,
            payload.label.as_deref(),
            default_base,
            payload.proxy_url.as_deref(),
            &mut accounts,
        );
    }
    let top_cookie = payload
        .cookie
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    let top_token = payload
        .access_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    if !top_cookie.is_empty() || !top_token.is_empty() {
        accounts.push(
            MuseAccount {
                id: String::new(),
                label: payload
                    .label
                    .clone()
                    .unwrap_or_else(|| "muse-1".to_string()),
                base_url: default_base.to_string(),
                cookie: top_cookie.to_string(),
                ws_url: payload.ws_url.clone().unwrap_or_default(),
                vm_id: payload.vm_id.clone().unwrap_or_default(),
                access_token: top_token.to_string(),
                notary_token: payload.notary_token.clone().unwrap_or_default(),
                proxy_url: payload.proxy_url.clone(),
                enabled: true,
            }
            .normalized(accounts.len()),
        );
    }

    if accounts.is_empty() {
        return write_error(
            client,
            400,
            "Bad Request",
            "No valid Muse accounts or cookies provided",
        );
    }

    for acc in &accounts {
        if let Err(msg) = validate_account_endpoints(acc) {
            return write_error(client, 400, "Bad Request", &msg);
        }
    }

    let added_count = match store.add_muse_accounts_persisted(accounts) {
        Ok(added) => added,
        Err(err) => return write_error(client, 500, "Internal Server Error", &err),
    };
    let mut snapshot = muse_pool_snapshot_json(store);
    snapshot["added_count"] = serde_json::json!(added_count);
    write_json(client, &snapshot)
}

fn extract_muse_accounts_value(
    val: &serde_json::Value,
    default_label: Option<&str>,
    default_base: &str,
    default_proxy: Option<&str>,
    out: &mut Vec<MuseAccount>,
) {
    match val {
        serde_json::Value::Array(arr) => {
            for item in arr {
                extract_muse_accounts_value(item, default_label, default_base, default_proxy, out);
            }
        }
        serde_json::Value::Object(map) => {
            if let Ok(mut acc) =
                serde_json::from_value::<MuseAccount>(serde_json::Value::Object(map.clone()))
            {
                if acc.label.trim().is_empty() {
                    if let Some(lbl) = default_label {
                        acc.label = lbl.to_string();
                    }
                }
                if acc.base_url.trim().is_empty() {
                    acc.base_url = default_base.to_string();
                }
                if acc.proxy_url.is_none() {
                    acc.proxy_url = default_proxy.map(str::to_string);
                }
                let norm = acc.normalized(out.len());
                if norm.has_credentials() {
                    out.push(norm);
                }
            }
        }
        serde_json::Value::String(raw) => {
            for line in raw
                .split(['\r', '\n'])
                .map(str::trim)
                .filter(|l| !l.is_empty())
            {
                let (label, cookie) = parse_labeled_cookie_line(line, out.len(), default_label);
                let acc = MuseAccount {
                    id: String::new(),
                    label,
                    base_url: default_base.to_string(),
                    cookie,
                    ws_url: String::new(),
                    vm_id: String::new(),
                    access_token: String::new(),
                    notary_token: String::new(),
                    proxy_url: default_proxy.map(str::to_string),
                    enabled: true,
                }
                .normalized(out.len());
                if acc.has_credentials() {
                    out.push(acc);
                }
            }
        }
        _ => {}
    }
}

#[derive(serde::Deserialize)]
struct AccountActionPayload {
    id: Option<String>,
    account_id: Option<String>,
    enabled: Option<bool>,
}

fn parse_account_action_payload(body: &[u8]) -> Result<(AccountActionPayload, String), String> {
    let payload: AccountActionPayload =
        serde_json::from_slice(body).map_err(|err| format!("Invalid JSON: {err}"))?;
    let id = payload
        .id
        .as_deref()
        .or(payload.account_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "missing 'id' field".to_string())?;
    Ok((payload, id))
}

pub fn handle_remove_muse_account(
    client: &mut TcpStream,
    body: &[u8],
    store: &ConfigStore,
) -> io::Result<()> {
    let (_, id) = match parse_account_action_payload(body) {
        Ok(parsed) => parsed,
        Err(msg) => return write_error(client, 400, "Bad Request", &msg),
    };

    match store.remove_muse_account_persisted(&id) {
        Ok(true) => write_json(client, &muse_pool_snapshot_json(store)),
        Ok(false) => write_error(client, 404, "Not Found", "Muse account not found"),
        Err(err) => write_error(client, 500, "Internal Server Error", &err),
    }
}

pub fn handle_toggle_muse_account(
    client: &mut TcpStream,
    body: &[u8],
    store: &ConfigStore,
) -> io::Result<()> {
    let (payload, id) = match parse_account_action_payload(body) {
        Ok(parsed) => parsed,
        Err(msg) => return write_error(client, 400, "Bad Request", &msg),
    };
    let enabled = payload.enabled.unwrap_or(true);
    match store.set_muse_account_enabled_persisted(&id, enabled) {
        Ok(true) => write_json(client, &muse_pool_snapshot_json(store)),
        Ok(false) => write_error(client, 404, "Not Found", "Muse account not found"),
        Err(err) => write_error(client, 500, "Internal Server Error", &err),
    }
}

fn parse_reset_cooldown_target(
    body: &[u8],
) -> Result<(Option<String>, CooldownResetScope), String> {
    let trimmed = std::str::from_utf8(body)
        .map_err(|_| "Invalid UTF-8 request body".to_string())?
        .trim();
    if trimmed.is_empty() {
        return Ok((None, CooldownResetScope::All));
    }
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|err| format!("Invalid JSON: {err}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "Expected JSON object payload".to_string())?;
    if obj.is_empty() {
        return Ok((None, CooldownResetScope::All));
    }
    for key in obj.keys() {
        if key != "id" && key != "account_id" && key != "scope" {
            return Err(format!("Unsupported cooldown selector field '{key}'"));
        }
    }
    let scope = match obj.get("scope") {
        None => CooldownResetScope::All,
        Some(v) => {
            let raw = v
                .as_str()
                .ok_or_else(|| "Expected string 'scope' field".to_string())?;
            CooldownResetScope::parse_strict(raw)
                .ok_or_else(|| format!("Unsupported cooldown scope '{raw}'"))?
        }
    };
    let id = if obj.contains_key("id") || obj.contains_key("account_id") {
        let raw = obj
            .get("id")
            .or_else(|| obj.get("account_id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Expected string 'id' or 'account_id' selector".to_string())?;
        let s = raw.trim();
        if s.is_empty() {
            return Err("blank account selector is invalid".to_string());
        }
        Some(s.to_string())
    } else {
        None
    };
    Ok((id, scope))
}

#[derive(serde::Deserialize)]
struct UpdateMuseAccountPayload {
    id: Option<String>,
    account_id: Option<String>,
    label: Option<String>,
    base_url: Option<String>,
    ws_url: Option<String>,
    vm_id: Option<String>,
    cookie: Option<String>,
    access_token: Option<String>,
    notary_token: Option<String>,
    proxy_url: Option<String>,
    clear_proxy: Option<bool>,
    enabled: Option<bool>,
}

pub fn handle_update_muse_account(
    client: &mut TcpStream,
    body: &[u8],
    store: &ConfigStore,
) -> io::Result<()> {
    let payload: UpdateMuseAccountPayload = match serde_json::from_slice(body) {
        Ok(p) => p,
        Err(err) => {
            return write_error(client, 400, "Bad Request", &format!("Invalid JSON: {err}"));
        }
    };
    let Some(id) = payload
        .id
        .as_deref()
        .or(payload.account_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return write_error(client, 400, "Bad Request", "missing 'id' field");
    };

    let Some(mut existing) = store
        .muse_pool()
        .accounts()
        .into_iter()
        .find(|acc| acc.id == id)
    else {
        return write_error(client, 404, "Not Found", "Muse account not found");
    };

    if let Some(label) = payload
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        existing.label = label.to_string();
    }
    if let Some(base_url) = payload
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        existing.base_url = base_url.trim_end_matches('/').to_string();
    }
    if let Some(ws_url) = payload.ws_url.as_deref().map(str::trim) {
        if !ws_url.is_empty() && !ws_url.contains("[credentials masked]") {
            existing.ws_url = ws_url.to_string();
        }
    }
    if let Some(vm_id) = payload.vm_id.as_deref() {
        existing.vm_id = vm_id.trim().to_string();
    }
    if let Some(cookie) = payload
        .cookie
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let duplicate = store
            .muse_pool()
            .accounts()
            .iter()
            .any(|acc| acc.id != id && acc.cookie == cookie);
        if duplicate {
            return write_error(
                client,
                409,
                "Conflict",
                "Another Muse account already uses this session cookie",
            );
        }
        existing.cookie = cookie.to_string();
    }
    if let Some(token) = payload
        .access_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        existing.access_token = token.to_string();
    }
    if let Some(notary) = payload
        .notary_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        existing.notary_token = notary.to_string();
    }
    if payload.clear_proxy == Some(true)
        || payload
            .proxy_url
            .as_deref()
            .is_some_and(|s| s.trim().is_empty())
    {
        existing.proxy_url = None;
    } else if let Some(raw_proxy) = payload.proxy_url.as_deref().map(str::trim) {
        existing.proxy_url = Some(raw_proxy.to_string());
    }
    if let Some(enabled) = payload.enabled {
        existing.enabled = enabled;
    }

    if let Err(msg) = validate_account_endpoints(&existing) {
        return write_error(client, 400, "Bad Request", &msg);
    }

    if let Err(err) = store.add_muse_accounts_persisted(vec![existing]) {
        return write_error(client, 500, "Internal Server Error", &err);
    }
    write_json(client, &muse_pool_snapshot_json(store))
}

pub fn handle_reset_muse_cooldown(
    client: &mut TcpStream,
    body: &[u8],
    store: &ConfigStore,
) -> io::Result<()> {
    let (id, scope) = match parse_reset_cooldown_target(body) {
        Ok(parsed) => parsed,
        Err(msg) => return write_error(client, 400, "Bad Request", &msg),
    };
    store
        .muse_pool()
        .clear_cooldown_scoped(id.as_deref(), scope);
    write_json(client, &muse_pool_snapshot_json(store))
}
