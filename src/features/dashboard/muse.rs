use std::io::{self, Write};
use std::net::TcpStream;

use crate::config::{is_valid_muse_approval_mode, parse_muse_approval_mode, Config, ConfigStore};
use crate::features::har::safe_ws_url;
use crate::http::write_error;

use super::service::mask_key;

#[derive(serde::Deserialize, Default)]
pub struct MuseApprovalPayload {
    pub mode: Option<String>,
    pub allowed_destinations: Option<Vec<String>>,
    pub allowed_types: Option<Vec<String>>,
    pub prefer_allow_once: Option<bool>,
    pub allow_always: Option<bool>,
    pub max_decisions: Option<usize>,
    pub timeout_secs: Option<u64>,
}

#[derive(serde::Deserialize)]
pub struct UpdateMuseConfigPayload {
    pub base_url: Option<String>,
    pub ws_url: Option<String>,
    pub vm_id: Option<String>,
    pub access_token: Option<String>,
    pub notary_token: Option<String>,
    pub cookie: Option<String>,
    pub default_video_prompt: Option<String>,
    pub approval: Option<MuseApprovalPayload>,
    pub approval_mode: Option<String>,
    pub allowed_destinations: Option<Vec<String>>,
    pub allowed_types: Option<Vec<String>>,
    pub prefer_allow_once: Option<bool>,
    pub allow_always: Option<bool>,
    pub max_decisions: Option<usize>,
    pub timeout_secs: Option<u64>,
    pub auto_cleanup_threads: Option<bool>,
    pub thread_retention_secs: Option<u64>,
    pub cleanup_interval_secs: Option<u64>,
    pub max_concurrent_per_account: Option<usize>,
    pub account_cooldown_secs: Option<u64>,
    pub session_cache_ttl_secs: Option<u64>,
    pub queue_workers: Option<usize>,
    pub max_queue_depth: Option<usize>,
    pub round_robin_enabled: Option<bool>,
    pub rotation_strategy: Option<String>,
    pub pool_wait_timeout_secs: Option<u64>,
    pub proxy_url: Option<String>,
}

fn is_masked_ws_url(candidate: &str, current: &str) -> bool {
    let trimmed = candidate.trim();
    trimmed.ends_with("?[credentials masked]")
        || (!current.is_empty() && trimmed == safe_ws_url(current))
}

fn has_ascii_scheme(url: &str, scheme: &str) -> bool {
    url.get(..scheme.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
}

fn validate_muse_config_payload(payload: &UpdateMuseConfigPayload) -> Result<(), String> {
    if let Some(ref base) = payload.base_url {
        let trimmed = base.trim();
        if !trimmed.is_empty()
            && !has_ascii_scheme(trimmed, "http://")
            && !has_ascii_scheme(trimmed, "https://")
        {
            return Err("base_url must start with http:// or https://".to_string());
        }
    }
    if let Some(ref ws) = payload.ws_url {
        let trimmed = ws.trim();
        if !trimmed.is_empty()
            && !has_ascii_scheme(trimmed, "ws://")
            && !has_ascii_scheme(trimmed, "wss://")
        {
            return Err("ws_url must start with ws:// or wss://".to_string());
        }
    }
    if let Some(ref proxy) = payload.proxy_url {
        let trimmed = proxy.trim();
        if !trimmed.is_empty() {
            crate::providers::museai::transport::validate_proxy_url(trimmed)
                .map_err(|e| e.to_string())?;
        }
    }
    let mode_candidate = payload
        .approval
        .as_ref()
        .and_then(|a| a.mode.as_ref())
        .or(payload.approval_mode.as_ref());
    if let Some(mode) = mode_candidate {
        let trimmed = mode.trim();
        if !trimmed.is_empty() && !is_valid_muse_approval_mode(trimmed) {
            return Err("approval_mode must be one of: 'off', 'observe', 'on'".to_string());
        }
    }
    if payload.max_concurrent_per_account == Some(0) {
        return Err("max_concurrent_per_account must be greater than 0".to_string());
    }
    if payload.account_cooldown_secs == Some(0) {
        return Err("account_cooldown_secs must be greater than 0".to_string());
    }
    if payload.queue_workers == Some(0) {
        return Err("queue_workers must be greater than 0".to_string());
    }
    if payload.max_queue_depth == Some(0) {
        return Err("max_queue_depth must be greater than 0".to_string());
    }
    if let Some(ref strategy) = payload.rotation_strategy {
        if crate::providers::museai::accounts::RotationStrategy::parse(strategy).is_none() {
            return Err(
                "rotation_strategy must be one of: 'least_loaded_round_robin', 'round_robin'"
                    .to_string(),
            );
        }
    }
    if payload.pool_wait_timeout_secs == Some(0) {
        return Err("pool_wait_timeout_secs must be greater than 0".to_string());
    }
    Ok(())
}

pub(crate) fn is_muse_configured(
    config: &Config,
    pool: &crate::providers::museai::accounts::MuseAccountPool,
) -> bool {
    !config.museai_cookie.is_empty()
        || !config.museai_access_token.is_empty()
        || pool.has_enabled_accounts()
}

fn update_non_empty_string(target: &mut String, val: Option<String>) {
    if let Some(v) = val {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            *target = trimmed.to_string();
        }
    }
}

fn clean_string_list(list: Option<Vec<String>>) -> Option<Vec<String>> {
    list.map(|items| {
        items
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

fn apply_muse_approval_settings(
    approval_conf: &mut crate::config::MuseApprovalConfig,
    app: MuseApprovalPayload,
) {
    if let Some(m) = app.mode {
        let trimmed = m.trim();
        if !trimmed.is_empty() {
            approval_conf.mode = parse_muse_approval_mode(trimmed);
        }
    }
    if let Some(clean_dests) = clean_string_list(app.allowed_destinations) {
        approval_conf.allowed_destinations = clean_dests;
    }
    if let Some(clean_types) = clean_string_list(app.allowed_types) {
        approval_conf.allowed_types = clean_types;
    }
    if let Some(pref) = app.prefer_allow_once {
        approval_conf.prefer_allow_once = pref;
    }
    if let Some(always) = app.allow_always {
        approval_conf.allow_always = always;
    }
    if let Some(max) = app.max_decisions {
        approval_conf.max_decisions_per_job = max;
    }
    if let Some(timeout) = app.timeout_secs {
        approval_conf.approval_timeout_secs = timeout;
    }
}

fn update_muse_vm_id(conf: &mut Config, vm_id: Option<String>) {
    if let Some(vm) = vm_id {
        let trimmed = vm.trim();
        if trimmed.is_empty() || trimmed == "vm-438" {
            conf.museai_vm_id.clear();
        } else {
            conf.museai_vm_id = trimmed.to_string();
        }
    }
}

fn apply_muse_payload(conf: &mut Config, payload: UpdateMuseConfigPayload) {
    let UpdateMuseConfigPayload {
        base_url,
        ws_url,
        vm_id,
        access_token,
        notary_token,
        cookie,
        default_video_prompt,
        approval,
        approval_mode,
        allowed_destinations,
        allowed_types,
        prefer_allow_once,
        allow_always,
        max_decisions,
        timeout_secs,
        auto_cleanup_threads,
        thread_retention_secs,
        cleanup_interval_secs,
        max_concurrent_per_account,
        account_cooldown_secs,
        session_cache_ttl_secs,
        queue_workers,
        max_queue_depth,
        round_robin_enabled,
        rotation_strategy,
        pool_wait_timeout_secs,
        proxy_url,
    } = payload;

    update_non_empty_string(&mut conf.museai_base_url, base_url);
    let effective_ws_url = ws_url.filter(|u| !is_masked_ws_url(u, &conf.museai_ws_url));
    update_non_empty_string(&mut conf.museai_ws_url, effective_ws_url);
    update_muse_vm_id(conf, vm_id);
    update_non_empty_string(&mut conf.museai_access_token, access_token);
    update_non_empty_string(&mut conf.museai_notary_token, notary_token);
    update_non_empty_string(&mut conf.museai_cookie, cookie);
    update_non_empty_string(&mut conf.default_video_prompt, default_video_prompt);
    if let Some(proxy) = proxy_url {
        conf.museai_proxy_url = proxy.trim().to_string();
    }
    if let Some(max_c) = max_concurrent_per_account.filter(|&n| n > 0) {
        conf.museai_max_concurrent_per_account = max_c;
    }
    if let Some(cd) = account_cooldown_secs.filter(|&n| n > 0) {
        conf.museai_account_cooldown_secs = cd;
    }
    if let Some(ttl) = session_cache_ttl_secs {
        conf.museai_session_cache_ttl_secs = ttl;
    }
    if let Some(workers) = queue_workers.filter(|&n| n > 0) {
        conf.museai_queue_workers = workers;
    }
    if let Some(depth) = max_queue_depth.filter(|&n| n > 0) {
        conf.museai_max_queue_depth = depth;
    }
    if let Some(rr) = round_robin_enabled {
        conf.museai_round_robin_enabled = rr;
    }
    if let Some(ref strategy) = rotation_strategy {
        if let Some(parsed) = crate::providers::museai::accounts::RotationStrategy::parse(strategy)
        {
            conf.museai_rotation_strategy = parsed.as_str().to_string();
        }
    }
    if let Some(wait_secs) = pool_wait_timeout_secs.filter(|&n| n > 0) {
        conf.museai_pool_wait_timeout_secs = wait_secs;
    }

    if let Some(cleanup) = auto_cleanup_threads {
        conf.museai_auto_cleanup_threads = cleanup;
    }
    if let Some(retention) = thread_retention_secs.filter(|&n| n > 0) {
        conf.museai_thread_retention_secs = retention;
    }
    if let Some(interval) = cleanup_interval_secs.filter(|&n| n > 0) {
        conf.museai_cleanup_interval_secs = interval;
    }

    let mut app = approval.unwrap_or_default();
    app.mode = app.mode.or(approval_mode);
    app.allowed_destinations = app.allowed_destinations.or(allowed_destinations);
    app.allowed_types = app.allowed_types.or(allowed_types);
    app.prefer_allow_once = app.prefer_allow_once.or(prefer_allow_once);
    app.allow_always = app.allow_always.or(allow_always);
    app.max_decisions = app.max_decisions.or(max_decisions);
    app.timeout_secs = app.timeout_secs.or(timeout_secs);

    apply_muse_approval_settings(&mut conf.muse_approval, app);
}

pub fn handle_update_muse_config(
    client: &mut TcpStream,
    body: &[u8],
    store: &ConfigStore,
) -> io::Result<()> {
    let payload: UpdateMuseConfigPayload = match serde_json::from_slice(body) {
        Ok(p) => p,
        Err(err) => {
            return write_error(client, 400, "Bad Request", &format!("Invalid JSON: {err}"));
        }
    };

    if let Err(msg) = validate_muse_config_payload(&payload) {
        return write_error(client, 400, "Bad Request", &msg);
    }

    let ws_url_changed = payload
        .ws_url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty() && !u.trim().ends_with("?[credentials masked]"));
    let touched_default_creds = payload.cookie.is_some()
        || payload.access_token.is_some()
        || payload.notary_token.is_some()
        || ws_url_changed
        || payload.vm_id.is_some();

    {
        let mut conf = store.write_guard();
        apply_muse_payload(&mut conf, payload);
    }

    if touched_default_creds || store.muse_pool().account_count() == 0 {
        store.sync_default_muse_account_from_config();
    } else {
        store.sync_muse_accounts_to_config_and_storage();
    }
    if let Err(err) = store.save_to_persistent_file() {
        return write_error(
            client,
            500,
            "Internal Server Error",
            &format!(
                "Muse AI runtime configuration updated and remains in effect, but failed to save persistent config file: {err}"
            ),
        );
    }

    let snapshot = store.snapshot();
    let resp = serde_json::json!({
        "ok": true,
        "message": "Muse AI configuration updated and saved to persistent storage",
        "museai": {
            "base_url": snapshot.museai_base_url,
            "ws_url": safe_ws_url(&snapshot.museai_ws_url),
            "vm_id": snapshot.museai_vm_id,
            "configured": is_muse_configured(&snapshot, &store.muse_pool()),
            "has_proxy": !snapshot.museai_proxy_url.is_empty(),
            "masked_cookie": mask_key(&snapshot.museai_cookie),
            "masked_access_token": mask_key(&snapshot.museai_access_token),
            "masked_notary_token": mask_key(&snapshot.museai_notary_token),
            "has_cookie": !snapshot.museai_cookie.is_empty(),
            "has_access_token": !snapshot.museai_access_token.is_empty(),
            "has_notary_token": !snapshot.museai_notary_token.is_empty(),
            "default_video_prompt": snapshot.default_video_prompt,
            "approval": {
                "mode": snapshot.muse_approval.mode.as_str(),
                "allowed_destinations": snapshot.muse_approval.allowed_destinations,
                "allowed_types": snapshot.muse_approval.allowed_types,
                "prefer_allow_once": snapshot.muse_approval.prefer_allow_once,
                "allow_always": snapshot.muse_approval.allow_always,
                "max_decisions": snapshot.muse_approval.max_decisions_per_job,
                "timeout_secs": snapshot.muse_approval.approval_timeout_secs,
            },
            "auto_cleanup_threads": snapshot.museai_auto_cleanup_threads,
            "thread_retention_secs": snapshot.museai_thread_retention_secs,
            "cleanup_interval_secs": snapshot.museai_cleanup_interval_secs,
            "round_robin_enabled": snapshot.museai_round_robin_enabled,
            "rotation_strategy": snapshot.museai_rotation_strategy,
            "pool_wait_timeout_secs": snapshot.museai_pool_wait_timeout_secs,
            "max_concurrent_per_account": snapshot.museai_max_concurrent_per_account,
            "account_cooldown_secs": snapshot.museai_account_cooldown_secs,
            "session_cache_ttl_secs": snapshot.museai_session_cache_ttl_secs,
            "queue_workers": snapshot.museai_queue_workers,
            "max_queue_depth": snapshot.museai_max_queue_depth,
            "cleanup_stats": crate::museai::get_cleanup_stats(),
            "config_storage": store.config_file.file_name().unwrap_or_default().to_string_lossy(),
        }
    });

    let resp_bytes = serde_json::to_vec(&resp).unwrap_or_default();
    write!(
        client,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp_bytes.len()
    )?;
    client.write_all(&resp_bytes)?;
    client.flush()
}

pub fn handle_muse_manual_cleanup(
    client: &mut TcpStream,
    body: &[u8],
    store: &ConfigStore,
) -> io::Result<()> {
    let req_ttl = if !body.iter().all(u8::is_ascii_whitespace) {
        let v: serde_json::Value = match serde_json::from_slice(body) {
            Ok(val) => val,
            Err(err) => {
                return write_error(client, 400, "Bad Request", &format!("Invalid JSON: {err}"));
            }
        };
        v.get("older_than_secs")
            .or_else(|| v.get("ttl_secs"))
            .or_else(|| v.get("retention_secs"))
            .and_then(|n| n.as_u64())
    } else {
        None
    };

    let snapshot = store.snapshot();
    let ttl_secs = req_ttl.unwrap_or(snapshot.museai_thread_retention_secs);

    let (threads_purged, jobs_purged) =
        crate::museai::cleanup_cycle_with_config(ttl_secs, &snapshot);

    let stats = crate::museai::get_cleanup_stats();
    let resp = serde_json::json!({
        "ok": true,
        "status": "completed",
        "message": format!("Muse AI cleanup cycle completed: {threads_purged} thread(s) and {jobs_purged} job(s) purged"),
        "auto_cleanup_threads": snapshot.museai_auto_cleanup_threads,
        "thread_retention_secs": snapshot.museai_thread_retention_secs,
        "cleanup_interval_secs": snapshot.museai_cleanup_interval_secs,
        "retention_secs": ttl_secs,
        "threads_purged": threads_purged,
        "jobs_purged": jobs_purged,
        "stats": stats,
    });

    let resp_bytes = serde_json::to_vec(&resp).unwrap_or_default();
    write!(
        client,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp_bytes.len()
    )?;
    client.write_all(&resp_bytes)?;
    client.flush()
}

#[cfg(test)]
mod tests {
    use super::{apply_muse_payload, UpdateMuseConfigPayload};
    use crate::config::Config;

    #[test]
    fn masked_ws_url_submission_preserves_existing_ws_credentials() {
        let mut conf = Config {
            museai_ws_url: "wss://vm.metaaivm.com/socket?auth_token=secret123".to_string(),
            ..Config::default()
        };
        let payload: UpdateMuseConfigPayload = serde_json::from_str(
            r#"{"ws_url":"wss://vm.metaaivm.com/socket?[credentials masked]","max_concurrent_per_account":4}"#,
        )
        .expect("valid payload");
        apply_muse_payload(&mut conf, payload);
        assert_eq!(
            conf.museai_ws_url,
            "wss://vm.metaaivm.com/socket?auth_token=secret123"
        );
        assert_eq!(conf.museai_max_concurrent_per_account, 4);
    }
}
