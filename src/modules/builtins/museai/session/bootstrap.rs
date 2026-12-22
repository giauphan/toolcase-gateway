use super::{
    apply_muse_session_metadata, debug_log, is_usable_ws_notary_token, is_valid_vm_id,
    validate_muse_session_readiness,
};
use crate::config::Config;
use std::io;

enum AuthCheckOutcome {
    Token(String),
    Unauthorized,
    Unavailable,
}

fn extract_subdomain_vm(url: &str) -> String {
    if url.contains("metaaivm.com") && !url.contains("hatch.metaaivm.com") {
        url.split("://")
            .nth(1)
            .unwrap_or("")
            .split('.')
            .next()
            .unwrap_or("")
            .to_string()
    } else {
        String::new()
    }
}

fn build_vm_address(config: &Config) -> String {
    if config.museai_ws_url.is_empty() {
        "wss://hatch.metaaivm.com/v1/noise".to_string()
    } else {
        let configured = config.museai_ws_url.clone();
        if let Some(idx) = configured.find('?') {
            configured[..idx].to_string()
        } else {
            configured
        }
    }
}

fn proxy_opt(config: &Config) -> Option<&str> {
    let trimmed = config.museai_proxy_url.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn wake_vm_if_needed(base_url: &str, active_vm_id: &str, cookie: &str, proxy_url: Option<&str>) {
    if !is_valid_vm_id(active_vm_id) {
        return;
    }
    let wake_body = serde_json::json!({
        "vm_id": active_vm_id,
        "retry_count": 0,
        "connect_attempt_id": uuid::Uuid::new_v4().to_string()
    });
    let Ok(agent) = crate::providers::museai::transport::ureq_agent_for_proxy_with_timeout(
        base_url,
        proxy_url,
        std::time::Duration::from_secs(10),
    ) else {
        return;
    };
    let mut wake_req = agent
        .post(&format!("{base_url}/api/hatch/vm/wake"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("Origin", base_url)
        .header("Referer", &format!("{base_url}/"))
        .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/154.0.0.0 Safari/537.36")
        .header("sec-ch-ua", r#""Chromium";v="154", "Brave";v="154", "Not A(Brand";v="99""#)
        .header("sec-ch-ua-mobile", "?0")
        .header("sec-ch-ua-platform", r#""Windows""#)
        .header("sec-fetch-dest", "empty")
        .header("sec-fetch-mode", "cors")
        .header("sec-fetch-site", "same-origin");

    if !cookie.is_empty() {
        wake_req = wake_req.header("Cookie", cookie);
    }

    match wake_req.send_json(wake_body) {
        Ok(response) => {
            if response.status() == 200 {
                let wake_status = response
                    .into_body()
                    .read_json::<serde_json::Value>()
                    .ok()
                    .and_then(|wake| {
                        wake.get("status")
                            .and_then(|value| value.as_str())
                            .map(str::to_owned)
                    });
                match wake_status.as_deref() {
                    Some("wake_requested" | "already_running" | "ready") => debug_log(
                        "Note: Muse VM wake acknowledged; readiness still requires RUNNING session",
                    ),
                    Some("failed") => {
                        debug_log("Note: Muse VM wake endpoint returned failed status");
                    }
                    _ => debug_log(
                        "Note: Muse VM wake returned HTTP 200; readiness still requires RUNNING session",
                    ),
                }
            }
        }
        Err(e) => {
            debug_log(&format!("Note: Failed to wake VM. Error: {e}"));
        }
    }
}

fn fetch_auth_check_token(
    base_url: &str,
    cookie: &str,
    proxy_url: Option<&str>,
) -> AuthCheckOutcome {
    let Ok(agent) = crate::providers::museai::transport::ureq_agent_for_proxy_with_timeout(
        base_url,
        proxy_url,
        std::time::Duration::from_secs(10),
    ) else {
        return AuthCheckOutcome::Unavailable;
    };
    let mut auth_request = agent
        .post(&format!("{base_url}/api/auth/check"))
        .header("Accept", "application/json")
        .header("Origin", base_url)
        .header("Referer", &format!("{base_url}/"))
        .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/154.0.0.0 Safari/537.36")
        .header("sec-ch-ua", r#""Chromium";v="154", "Brave";v="154", "Not A(Brand";v="99""#)
        .header("sec-ch-ua-mobile", "?0")
        .header("sec-ch-ua-platform", r#""Windows""#)
        .header("sec-fetch-dest", "empty")
        .header("sec-fetch-mode", "cors")
        .header("sec-fetch-site", "same-origin")
        .header("sec-gpc", "1")
        .header("cache-control", "no-cache")
        .header("pragma", "no-cache");
    if !cookie.is_empty() {
        auth_request = auth_request.header("Cookie", cookie);
    }
    match auth_request.send_empty() {
        Ok(response) => {
            let status = response.status().as_u16();
            if status == 401 || status == 403 {
                return AuthCheckOutcome::Unauthorized;
            }
            let Ok(auth) = response.into_body().read_json::<serde_json::Value>() else {
                return AuthCheckOutcome::Unavailable;
            };
            if let Some(tok) = auth
                .get("access_token")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return AuthCheckOutcome::Token(tok.to_owned());
            }
            if auth.get("ok") == Some(&serde_json::Value::Bool(false)) {
                return AuthCheckOutcome::Unauthorized;
            }
            AuthCheckOutcome::Unavailable
        }
        Err(ureq::Error::StatusCode(401 | 403)) => AuthCheckOutcome::Unauthorized,
        Err(error) => {
            debug_log(&format!("Note: POST /api/auth/check failed: {error}"));
            AuthCheckOutcome::Unavailable
        }
    }
}

fn fetch_hatch_token(
    base_url: &str,
    cookie: &str,
    proxy_url: Option<&str>,
    body: serde_json::Value,
    bootstrapped: &mut Config,
) {
    let Ok(agent) = crate::providers::museai::transport::ureq_agent_for_proxy_with_timeout(
        base_url,
        proxy_url,
        std::time::Duration::from_secs(10),
    ) else {
        return;
    };
    let mut request = agent
        .post(&format!("{base_url}/api/hatch/token"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("Origin", base_url)
        .header("Referer", &format!("{base_url}/"))
        .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/154.0.0.0 Safari/537.36")
        .header("sec-ch-ua", r#""Chromium";v="154", "Brave";v="154", "Not A(Brand";v="99""#)
        .header("sec-ch-ua-mobile", "?0")
        .header("sec-ch-ua-platform", r#""Windows""#)
        .header("sec-fetch-dest", "empty")
        .header("sec-fetch-mode", "cors")
        .header("sec-fetch-site", "same-origin");

    if !cookie.is_empty() {
        request = request.header("Cookie", cookie);
    }

    match request.send_json(body) {
        Ok(response) => {
            if let Ok(session) = response.into_body().read_json::<serde_json::Value>() {
                // VM-bound hatch edge JWTs (`muse-secret-edge-...`) always supersede browser
                // OAuth `ABRA...` tokens returned by `/api/auth/check`, which `hatch.metaaivm.com`
                // rejects with HTTP 403 Forbidden on WebSocket `/v1/noise` handshakes.
                if let Some(token) = session
                    .get("token")
                    .or_else(|| session.get("access_token"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    bootstrapped.museai_access_token = token.to_owned();
                }
                if let Some(notary) = session
                    .get("notary_token")
                    .or_else(|| session.get("notaryToken"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|n| is_usable_ws_notary_token(n))
                {
                    bootstrapped.museai_notary_token = notary.to_owned();
                }
            }
        }
        Err(e) => {
            debug_log(&format!("Note: POST /api/hatch/token failed: {e}"));
        }
    }
}

fn fetch_noise_notary_token(
    base_url: &str,
    cookie: &str,
    proxy_url: Option<&str>,
    bootstrapped: &mut Config,
) {
    let vm_id = bootstrapped.museai_vm_id.trim();
    if !is_valid_vm_id(vm_id) {
        return;
    }
    let body = serde_json::json!({ "vmName": vm_id });
    let Ok(agent) = crate::providers::museai::transport::ureq_agent_for_proxy_with_timeout(
        base_url,
        proxy_url,
        std::time::Duration::from_secs(10),
    ) else {
        return;
    };
    let mut request = agent
        .post(&format!("{base_url}/api/hatch/noise-notary-token"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("Origin", base_url)
        .header("Referer", &format!("{base_url}/"))
        .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/154.0.0.0 Safari/537.36")
        .header("sec-ch-ua", r#""Chromium";v="154", "Brave";v="154", "Not A(Brand";v="99""#)
        .header("sec-ch-ua-mobile", "?0")
        .header("sec-ch-ua-platform", r#""Windows""#)
        .header("sec-fetch-dest", "empty")
        .header("sec-fetch-mode", "cors")
        .header("sec-fetch-site", "same-origin");
    if !cookie.is_empty() {
        request = request.header("Cookie", cookie);
    }
    match request.send_json(body) {
        Ok(response) => {
            if let Ok(payload) = response.into_body().read_json::<serde_json::Value>() {
                if let Some(notary) = payload
                    .get("notaryToken")
                    .or_else(|| payload.get("notary_token"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|n| is_usable_ws_notary_token(n))
                {
                    bootstrapped.museai_notary_token = notary.to_owned();
                }
            }
        }
        Err(e) => {
            debug_log(&format!(
                "Note: POST /api/hatch/noise-notary-token failed: {e}"
            ));
        }
    }
}

fn can_fallback_on_retryable_session_unavailable(
    session: &serde_json::Value,
    bootstrapped: &Config,
) -> bool {
    let is_retryable_unavailable = session.get("status").and_then(|v| v.as_str())
        == Some("unavailable")
        && session
            .get("vm_resolution_issue")
            .and_then(|v| v.get("kind"))
            .and_then(|v| v.as_str())
            == Some("retryable");
    if !is_retryable_unavailable {
        return false;
    }
    is_valid_vm_id(&bootstrapped.museai_vm_id)
        && !bootstrapped.museai_ws_url.trim().is_empty()
        && !bootstrapped.museai_access_token.trim().is_empty()
}

fn fetch_session_metadata(
    base_url: &str,
    cookie: &str,
    proxy_url: Option<&str>,
) -> io::Result<serde_json::Value> {
    let agent = crate::providers::museai::transport::ureq_agent_for_proxy_with_timeout(
        base_url,
        proxy_url,
        std::time::Duration::from_secs(20),
    )?;
    let session_url = if crate::providers::museai::transport::is_loopback_url(base_url) {
        format!("{base_url}/api/session")
    } else {
        format!("{base_url}/api/session?vm_state=live")
    };
    let mut request = agent
        .get(&session_url)
        .header("Accept", "application/json")
        .header("Origin", base_url)
        .header("Referer", &format!("{base_url}/"))
        .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/154.0.0.0 Safari/537.36")
        .header("sec-fetch-dest", "empty")
        .header("sec-fetch-mode", "cors")
        .header("sec-fetch-site", "same-origin");
    if !cookie.is_empty() {
        request = request.header("Cookie", cookie);
    }
    let mut response = match request.call() {
        Ok(r) => r,
        Err(ureq::Error::StatusCode(401 | 403)) => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Muse.ai session bootstrap failed: authentication rejected (cookie expired or invalid, HTTP 401 Unauthorized). Please update your session cookie in settings.",
            ));
        }
        Err(ureq::Error::StatusCode(429)) => {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Muse.ai session bootstrap rate-limited (HTTP 429 Too Many Requests)",
            ));
        }
        Err(ureq::Error::StatusCode(code)) => {
            return Err(io::Error::other(format!(
                "Muse.ai session bootstrap failed: returned unexpected status HTTP {code}"
            )));
        }
        Err(ureq::Error::Timeout(kind)) => {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("Muse.ai session bootstrap failed: timeout: {kind:?}"),
            ));
        }
        Err(error) => {
            return Err(io::Error::other(format!(
                "Muse.ai session bootstrap failed: {error}"
            )));
        }
    };
    let status_code = response.status().as_u16();
    if status_code == 401 || status_code == 403 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Muse.ai session bootstrap failed: authentication rejected (cookie expired or invalid, HTTP 401 Unauthorized). Please update your session cookie in settings.",
        ));
    }
    if !(200..300).contains(&status_code) {
        return Err(io::Error::other(format!(
            "Muse.ai session bootstrap returned unexpected status HTTP {status_code}"
        )));
    }
    response
        .body_mut()
        .read_json()
        .map_err(|error| io::Error::other(format!("Muse.ai session response invalid: {error}")))
}

pub fn bootstrap_museai_config(config: &Config) -> io::Result<Config> {
    bootstrap_museai_config_with_options(config, false)
}

pub fn bootstrap_museai_config_with_options(
    config: &Config,
    force_refresh: bool,
) -> io::Result<Config> {
    use crate::providers::museai::chat::proxy_routing::{
        configured_static_proxy_urls, expand_failover_attempts, is_proxy_transport_error,
        mark_proxy_cooldown, order_proxies_round_robin, parse_proxy_list, sanitize_proxy_for_log,
    };

    let mut candidates = order_proxies_round_robin(&parse_proxy_list(&config.museai_proxy_url));
    for fallback in order_proxies_round_robin(&configured_static_proxy_urls()) {
        if !candidates.contains(&fallback) {
            candidates.push(fallback);
        }
    }
    let attempts = expand_failover_attempts(candidates);
    if attempts.is_empty() || (attempts.len() == 1 && attempts[0] == config.museai_proxy_url.trim())
    {
        return bootstrap_museai_config_single(config, force_refresh);
    }

    let total = attempts.len();
    let mut last_err: Option<io::Error> = None;
    for (idx, candidate) in attempts.iter().enumerate() {
        let mut attempt_cfg = config.clone();
        attempt_cfg.museai_proxy_url = candidate.clone();
        match bootstrap_museai_config_single(&attempt_cfg, force_refresh) {
            Ok(bootstrapped) => return Ok(bootstrapped),
            Err(err) if is_proxy_transport_error(&err) => {
                mark_proxy_cooldown(candidate);
                if idx + 1 < total {
                    debug_log(&format!(
                        "Note: Muse bootstrap proxy {} failed ({err}); rotating to next proxy ({}/{total})",
                        sanitize_proxy_for_log(candidate),
                        idx + 2,
                    ));
                }
                last_err = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::other("Muse.ai session bootstrap failed across all configured proxy candidates")
    }))
}

fn build_hatch_token_body(vm_address: &str, vm_id: &str, force_refresh: bool) -> serde_json::Value {
    let mut body = serde_json::Map::new();
    body.insert(
        "vmAddress".to_string(),
        serde_json::Value::String(vm_address.to_string()),
    );
    if !vm_id.is_empty() {
        body.insert(
            "vmName".to_string(),
            serde_json::Value::String(vm_id.to_string()),
        );
    }
    if force_refresh {
        body.insert("force_refresh".to_string(), serde_json::Value::Bool(true));
    }
    serde_json::Value::Object(body)
}

fn bootstrap_museai_config_single(config: &Config, force_refresh: bool) -> io::Result<Config> {
    let base_url = if config.museai_base_url.is_empty() {
        "https://muse.ai"
    } else {
        config.museai_base_url.trim_end_matches('/')
    };
    let is_loopback = crate::providers::museai::transport::is_loopback_url(base_url);
    let proxy_url = proxy_opt(config);
    if let Some(raw_proxy) = proxy_url {
        if !is_loopback {
            crate::providers::museai::transport::validate_proxy_url(raw_proxy)?;
        }
    }

    let vm_address = build_vm_address(config);
    let shared_vm = if config.museai_ws_url.is_empty() {
        extract_subdomain_vm(&config.museai_base_url)
    } else {
        extract_subdomain_vm(&config.museai_ws_url)
    };

    let active_vm_id = if is_valid_vm_id(&config.museai_vm_id) {
        config.museai_vm_id.trim().to_string()
    } else {
        shared_vm
    };

    // Sanitized HAR fast-path: browser HAR exports without `Cookie` headers still carry a
    // valid short-lived `access_token` + `vm_id`. Skip cookie-authenticated REST endpoints
    // until that token expires, then surface an actionable cookie-missing diagnostic.
    let has_cookie = !config.museai_cookie.trim().is_empty();
    let has_direct_token_and_vm =
        !config.museai_access_token.trim().is_empty() && is_valid_vm_id(&active_vm_id);
    if !has_cookie && has_direct_token_and_vm {
        if force_refresh {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Muse.ai access_token expired and cannot be auto-refreshed because session cookie is missing (HAR was exported sanitized without cookies). Please export HAR 'with sensitive data' or configure cookie.",
            ));
        }
        let mut ready = config.clone();
        ready.museai_vm_id = active_vm_id;
        if ready.museai_ws_url.trim().is_empty() {
            ready.museai_ws_url = "wss://hatch.metaaivm.com/v1/noise".to_string();
        }
        if !is_usable_ws_notary_token(&ready.museai_notary_token) {
            ready.museai_notary_token.clear();
        }
        return Ok(ready);
    }

    if !active_vm_id.is_empty() {
        wake_vm_if_needed(base_url, &active_vm_id, &config.museai_cookie, proxy_url);
    }

    let mut bootstrapped = config.clone();
    if force_refresh || !is_usable_ws_notary_token(&bootstrapped.museai_notary_token) {
        bootstrapped.museai_notary_token.clear();
    }
    let prior_access_token = std::mem::take(&mut bootstrapped.museai_access_token);

    let auth_rejected = match fetch_auth_check_token(base_url, &config.museai_cookie, proxy_url) {
        AuthCheckOutcome::Token(token) => {
            bootstrapped.museai_access_token = token;
            false
        }
        AuthCheckOutcome::Unauthorized => true,
        AuthCheckOutcome::Unavailable => false,
    };

    let has_non_ws_oauth_token = bootstrapped.museai_access_token.starts_with("ABRA");
    let should_mint_pre_session_hatch = force_refresh
        || bootstrapped.museai_access_token.is_empty()
        || bootstrapped.museai_notary_token.is_empty()
        || has_non_ws_oauth_token
        || (!is_loopback && !active_vm_id.is_empty());
    if should_mint_pre_session_hatch {
        let body = build_hatch_token_body(&vm_address, &active_vm_id, force_refresh);
        fetch_hatch_token(
            base_url,
            &config.museai_cookie,
            proxy_url,
            body,
            &mut bootstrapped,
        );
    }

    let session = fetch_session_metadata(base_url, &config.museai_cookie, proxy_url)?;
    if !force_refresh
        && !auth_rejected
        && bootstrapped.museai_access_token.is_empty()
        && !prior_access_token.trim().is_empty()
    {
        bootstrapped.museai_access_token = prior_access_token;
    }
    if let Err(err) = validate_muse_session_readiness(&session) {
        if can_fallback_on_retryable_session_unavailable(&session, &bootstrapped) {
            debug_log(
                "Note: /api/session returned retryable status=unavailable; proceeding with configured VM endpoint and validated tokens",
            );
        } else {
            return Err(err);
        }
    }
    apply_muse_session_metadata(&mut bootstrapped, &session);

    // Re-mint a VM-scoped hatch edge JWT (`muse-secret-edge-...`) whenever `/api/session`
    // discovers or migrates to a different `vm_id`, or when only an `ABRA...` OAuth token is held.
    let needs_vm_scoped_remint = force_refresh
        || !active_vm_id.is_empty()
        || bootstrapped.museai_access_token.is_empty()
        || bootstrapped.museai_access_token.starts_with("ABRA")
        || !is_loopback;
    if is_valid_vm_id(&bootstrapped.museai_vm_id)
        && bootstrapped.museai_vm_id != active_vm_id
        && needs_vm_scoped_remint
    {
        let refreshed_addr = build_vm_address(&bootstrapped);
        let body = build_hatch_token_body(&refreshed_addr, &bootstrapped.museai_vm_id, true);
        fetch_hatch_token(
            base_url,
            &config.museai_cookie,
            proxy_url,
            body,
            &mut bootstrapped,
        );
    }
    if !is_loopback
        && bootstrapped.museai_notary_token.is_empty()
        && is_valid_vm_id(&bootstrapped.museai_vm_id)
    {
        fetch_noise_notary_token(
            base_url,
            &config.museai_cookie,
            proxy_url,
            &mut bootstrapped,
        );
    }

    if session.get("vm_state").and_then(|v| v.as_str()) != Some("RUNNING")
        && !bootstrapped.museai_vm_id.is_empty()
    {
        wake_vm_if_needed(
            base_url,
            &bootstrapped.museai_vm_id,
            &config.museai_cookie,
            proxy_url,
        );
    }
    if bootstrapped.museai_access_token.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Muse.ai authentication did not return an access token",
        ));
    }
    Ok(bootstrapped)
}

/// Bootstraps Muse session metadata using `MuseAccountPool` cache when fresh.
pub fn bootstrap_museai_config_cached(
    config: &Config,
    pool: Option<&crate::providers::museai::accounts::MuseAccountPool>,
    account_id: Option<&str>,
    force_refresh: bool,
) -> io::Result<(Config, bool)> {
    let start_gen = pool
        .zip(account_id)
        .and_then(|(p, id)| p.session_generation(id));
    bootstrap_museai_config_with_generation(config, pool, account_id, start_gen, force_refresh)
}

/// Bootstraps Muse session metadata bound to the `MuseAccountLease` session generation.
pub fn bootstrap_museai_config_for_lease(
    config: &Config,
    pool: &crate::providers::museai::accounts::MuseAccountPool,
    lease: &crate::providers::museai::accounts::MuseAccountLease,
    force_refresh: bool,
) -> io::Result<(Config, bool)> {
    bootstrap_museai_config_with_generation(
        config,
        Some(pool),
        Some(lease.account_id()),
        Some(lease.session_generation()),
        force_refresh,
    )
}

const BOOTSTRAP_LOCK_STRIPES: usize = 64;

fn account_bootstrap_lock(account_id: &str) -> &'static std::sync::Mutex<()> {
    static STRIPES: std::sync::OnceLock<[std::sync::Mutex<()>; BOOTSTRAP_LOCK_STRIPES]> =
        std::sync::OnceLock::new();
    let stripes = STRIPES.get_or_init(|| std::array::from_fn(|_| std::sync::Mutex::new(())));
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in account_id.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let idx = usize::try_from(hash & ((BOOTSTRAP_LOCK_STRIPES - 1) as u64)).unwrap_or(0);
    &stripes[idx]
}

fn bootstrap_museai_config_with_generation(
    config: &Config,
    pool: Option<&crate::providers::museai::accounts::MuseAccountPool>,
    account_id: Option<&str>,
    session_generation: Option<u64>,
    force_refresh: bool,
) -> io::Result<(Config, bool)> {
    let Some((p, acc_id)) = pool.zip(account_id) else {
        let bootstrapped = bootstrap_museai_config_with_options(config, force_refresh)?;
        return Ok((bootstrapped, false));
    };

    if !force_refresh {
        if let Some(cached) = p.get_fresh_cached_session(acc_id) {
            let mut ready = config.clone();
            cached.apply_to_config(&mut ready);
            return Ok((ready, true));
        }
    }

    let pre_lock_cached_at = p.get_fresh_cached_session(acc_id).map(|c| c.cached_at);
    let _singleflight = account_bootstrap_lock(acc_id)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    if let Some(cached) = p.get_fresh_cached_session(acc_id) {
        let refreshed_by_peer = pre_lock_cached_at.map_or(true, |before| cached.cached_at > before);
        if !force_refresh || refreshed_by_peer {
            let mut ready = config.clone();
            cached.apply_to_config(&mut ready);
            return Ok((ready, true));
        }
    }

    let bootstrapped = bootstrap_museai_config_with_options(config, force_refresh)?;
    p.update_session_cache_for_generation(acc_id, session_generation, &bootstrapped);
    Ok((bootstrapped, false))
}
