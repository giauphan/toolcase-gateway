//! Multi-account round-robin dispatch and capability-scoped failover for Muse completions.

use super::executor::execute_museai_chat_attempt;
use super::parser::{
    classify_muse_limit_text, is_muse_video_region_unsupported_text, MuseLimitKind,
};
use super::proxy_routing::{
    expand_failover_attempts, is_proxy_transport_error, mark_proxy_cooldown,
    resolve_control_plane_proxies_for_attempt, sanitize_proxy_for_log,
};
use super::{extract_continuation_prompt, extract_thread_id, extract_user_prompt};
use crate::config::Config;
use crate::providers::museai::accounts::{MuseAccountLease, MuseAccountPool, PoolCapability};
use crate::providers::museai::media::ArtifactWait;
use crate::providers::museai::session::{
    bootstrap_museai_config, bootstrap_museai_config_for_lease,
    bootstrap_museai_config_with_options,
};
use std::io;
use std::time::Duration;

fn extract_muse_http_status(err: &io::Error) -> Option<u16> {
    let msg = err.to_string();
    msg.strip_prefix("Muse chat returned HTTP ")
        .or_else(|| {
            msg.strip_prefix("Muse.ai session bootstrap failed: returned unexpected status HTTP ")
        })
        .or_else(|| msg.strip_prefix("Muse.ai session bootstrap returned unexpected status HTTP "))
        .or_else(|| msg.strip_prefix("Muse WebSocket connection failed: HTTP error: "))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|tok| tok.parse::<u16>().ok())
}

fn is_auth_refreshable_error(err: &io::Error) -> bool {
    if is_muse_video_region_unsupported_text(&err.to_string()) {
        return false;
    }
    err.kind() == io::ErrorKind::PermissionDenied
        || matches!(extract_muse_http_status(err), Some(401 | 403))
}

/// Detects transient CVM cold-wake `HTTP 502/503` responses while a freshly woken Muse container
/// finishes binding its internal `/chat/stream` daemon listener.
pub fn is_cold_wake_gateway_error(err: &io::Error) -> bool {
    matches!(extract_muse_http_status(err), Some(502 | 503))
}

fn is_session_or_cold_wake_retryable(err: &io::Error) -> bool {
    is_auth_refreshable_error(err) || is_cold_wake_gateway_error(err)
}

pub(crate) const QUOTA_WEEKLY_COOLDOWN_SECS: u64 = 21_600;
pub(crate) const QUOTA_DAILY_COOLDOWN_SECS: u64 = 10_800;
pub(crate) const QUOTA_TRANSIENT_COOLDOWN_SECS: u64 = 1_800;
const COLD_WAKE_AUTH_RETRY_BACKOFF_MS: u64 = 750;
const COLD_WAKE_DAEMON_502_RETRY_BACKOFF_MS: u64 = 1_250;

fn is_cvm_stream_or_handshake_reset_text(lower: &str) -> bool {
    lower.contains("muse chat reset")
        || lower.contains("sentinel stream reset")
        || lower.contains("reset stream with code")
        || lower.contains("cvm session")
        || lower.contains("noise handshake error")
        || lower.contains("muse websocket connection failed")
        || lower.contains("muse vm session is not ready")
}

fn is_account_quota_or_missing_media_error(lower: &str) -> bool {
    lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("quota")
        || lower.contains("usage limit")
        || lower.contains("24-hour")
        || lower.contains("24 hour")
        || lower.contains("7-day")
        || lower.contains("7 day")
        || lower.contains("last 7 days")
        || lower.contains("weekly limit")
        || lower.contains("weekly video generation limit")
        || lower.contains("daily limit")
        || lower.contains("generation limit")
        || lower.contains("limit reached")
        || lower.contains("limit has been reached")
        || lower.contains("reached your")
        || lower.contains("too many requests")
        || lower.contains("out of credits")
        || lower.contains("http 412")
        || lower.contains("without a supported public https artifact")
        || lower.contains("unavailable on this account")
        || is_muse_video_region_unsupported_text(lower)
}

pub(crate) fn quota_cooldown_secs(err: &io::Error) -> Option<u64> {
    let raw = err.to_string();
    let lower = raw.to_ascii_lowercase();
    if !is_account_quota_or_missing_media_error(&lower) {
        return None;
    }
    if lower.contains("7-day")
        || lower.contains("7 day")
        || lower.contains("last 7 days")
        || lower.contains("weekly limit")
        || lower.contains("weekly video generation limit")
        || (lower.contains("weekly") && lower.contains("video") && lower.contains("limit"))
    {
        return Some(QUOTA_WEEKLY_COOLDOWN_SECS);
    }
    if lower.contains("24-hour")
        || lower.contains("24 hour")
        || lower.contains("daily limit")
        || lower.contains("http 412")
        || lower.contains("quota")
        || lower.contains("usage limit")
        || lower.contains("generation limit")
        || lower.contains("limit reached")
        || lower.contains("limit has been reached")
        || lower.contains("out of credits")
    {
        return Some(QUOTA_DAILY_COOLDOWN_SECS);
    }
    Some(QUOTA_TRANSIENT_COOLDOWN_SECS)
}

pub fn is_retryable_account_error(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData
    ) {
        return false;
    }
    if matches!(
        err.kind(),
        io::ErrorKind::PermissionDenied
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::TimedOut
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::Unsupported
    ) {
        return true;
    }
    if matches!(
        extract_muse_http_status(err),
        Some(401 | 403 | 407 | 412 | 429 | 500 | 502 | 503 | 504)
    ) {
        return true;
    }
    if is_proxy_transport_error(err) {
        return true;
    }
    let lower = err.to_string().to_ascii_lowercase();
    is_account_quota_or_missing_media_error(&lower)
        || is_cvm_stream_or_handshake_reset_text(&lower)
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
}

pub fn should_mark_account_cooldown(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::PermissionDenied
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::ConnectionReset
    ) {
        return true;
    }
    if matches!(
        extract_muse_http_status(err),
        Some(401 | 403 | 407 | 412 | 429 | 502 | 503)
    ) {
        return true;
    }
    if is_proxy_transport_error(err) {
        return true;
    }
    let lower = err.to_string().to_ascii_lowercase();
    is_account_quota_or_missing_media_error(&lower)
        || is_cvm_stream_or_handshake_reset_text(&lower)
        || lower.contains("unauthorized")
        || lower.contains("vm offline")
}

fn apply_capability_scoped_cooldown(
    pool: &MuseAccountPool,
    account_id: &str,
    artifact_wait: ArtifactWait,
    err: &io::Error,
) {
    let raw = err.to_string();
    let lower = raw.to_ascii_lowercase();
    if let Some(kind) = classify_muse_limit_text(&raw, artifact_wait) {
        match kind {
            MuseLimitKind::VideoRegionUnsupported => {
                pool.mark_video_region_blocked(account_id, &raw);
                return;
            }
            MuseLimitKind::VideoRolling7DayCap => {
                pool.mark_video_7d_limit_reached(account_id, &raw);
                return;
            }
            MuseLimitKind::VideoDaily24hCap | MuseLimitKind::VideoScopedCap => {
                pool.mark_video_cooldown_for(account_id, QUOTA_DAILY_COOLDOWN_SECS, &raw);
                return;
            }
            MuseLimitKind::GlobalTokenOrRateLimit => {
                let secs = if lower.contains("http 412") || lower.contains("weekly") {
                    QUOTA_WEEKLY_COOLDOWN_SECS
                } else {
                    QUOTA_DAILY_COOLDOWN_SECS
                };
                pool.mark_cooldown_for(account_id, secs, &raw);
                return;
            }
        }
    }

    if artifact_wait == ArtifactWait::Video
        && (lower.contains("without a supported public https artifact")
            || lower.contains("unavailable on this account"))
    {
        pool.mark_video_cooldown_for(account_id, QUOTA_TRANSIENT_COOLDOWN_SECS, &raw);
        return;
    }

    if let Some(secs) = quota_cooldown_secs(err) {
        pool.mark_cooldown_for(account_id, secs, &raw);
    } else {
        pool.mark_cooldown(account_id, &raw);
    }
}

fn extract_video_ledger_meta(
    request_body: &[u8],
    job_id_hint: Option<&str>,
) -> (String, usize, u64) {
    let parsed = serde_json::from_slice::<serde_json::Value>(request_body).ok();
    let job_id = job_id_hint
        .map(str::to_string)
        .or_else(|| {
            parsed
                .as_ref()
                .and_then(|v| v.get("job_id").and_then(|j| j.as_str()))
                .map(str::to_string)
        })
        .unwrap_or_else(|| "video-clip".to_string());
    let scene_index = parsed
        .as_ref()
        .and_then(|v| v.get("scene_index").and_then(|n| n.as_u64()))
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(1)
        .max(1);
    let duration_secs = parsed
        .as_ref()
        .and_then(|v| v.get("duration").and_then(|n| n.as_u64()))
        .unwrap_or(10)
        .clamp(1, 60);
    (job_id, scene_index, duration_secs)
}

fn acquire_account_with_wait(
    pool: &MuseAccountPool,
    exclude_ids: &[String],
    specific_id: Option<&str>,
    capability: PoolCapability,
) -> io::Result<MuseAccountLease> {
    let exclude_refs: Vec<&str> = exclude_ids.iter().map(String::as_str).collect();
    let wait_secs = pool.pool_wait_timeout_secs().max(1);
    pool.acquire_with_wait_for_capability(
        &exclude_refs,
        specific_id,
        capability,
        Duration::from_secs(wait_secs),
    )
}

fn run_with_proxy_failover<F>(
    base_cfg: &Config,
    artifact_wait: ArtifactWait,
    mut attempt_fn: F,
) -> io::Result<String>
where
    F: FnMut(&Config) -> io::Result<String>,
{
    let candidates = resolve_control_plane_proxies_for_attempt(base_cfg, artifact_wait)?;
    if candidates.is_empty() {
        let mut cfg = base_cfg.clone();
        cfg.museai_proxy_url.clear();
        return attempt_fn(&cfg);
    }

    let attempts = expand_failover_attempts(candidates);
    let total = attempts.len();
    let mut last_err: Option<io::Error> = None;

    for (idx, candidate) in attempts.iter().enumerate() {
        let mut attempt_cfg = base_cfg.clone();
        attempt_cfg.museai_proxy_url = candidate.clone();
        match attempt_fn(&attempt_cfg) {
            Ok(resp) => return Ok(resp),
            Err(err) => {
                if is_proxy_transport_error(&err) {
                    mark_proxy_cooldown(candidate);
                }
                if idx + 1 < total && is_proxy_transport_error(&err) {
                    let safe_proxy = sanitize_proxy_for_log(candidate);
                    let safe_err =
                        crate::providers::museai::media::sanitize_api_error(&err.to_string());
                    crate::runtime::logger::log_message(
                        "WARN",
                        "museai_proxy",
                        &format!(
                            "Muse proxy attempt {}/{total} ({safe_proxy}) failed ({safe_err}); rotating to next candidate",
                            idx + 1
                        ),
                    );
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        io::Error::other("All configured Muse proxy candidates failed during round-robin failover")
    }))
}

/// Executes a request across eligible accounts in `pool`, automatically marking capability-scoped
/// or transient cooldowns and failing over on retryable errors (including CVM stream resets).
pub fn dispatch_across_pool_with_runner<F>(
    pool: &MuseAccountPool,
    request_body: &[u8],
    job_id_hint: Option<&str>,
    artifact_wait: ArtifactWait,
    mut runner: F,
) -> io::Result<String>
where
    F: FnMut(&MuseAccountLease) -> io::Result<String>,
{
    let capability = PoolCapability::from(artifact_wait);
    let max_attempts = pool.eligible_account_count(capability).clamp(1, 64);
    let mut tried_ids = Vec::with_capacity(max_attempts);
    let mut last_err: Option<io::Error> = None;

    for _ in 0..max_attempts {
        let lease = match acquire_account_with_wait(pool, &tried_ids, None, capability) {
            Ok(l) => l,
            Err(e) => {
                if last_err.is_none() {
                    last_err = Some(e);
                }
                break;
            }
        };
        let acc_id = lease.account_id().to_string();
        let acc_label = lease.account().label.clone();
        crate::runtime::logger::log_message(
            "INFO",
            "museai_chat",
            &format!(
                "Acquired pooled Muse account id={} label='{}' cap={:?} strategy={} rr_enabled={}",
                acc_id,
                acc_label,
                capability,
                pool.rotation_strategy().as_str(),
                pool.round_robin_enabled()
            ),
        );
        match runner(&lease) {
            Ok(resp) => {
                if artifact_wait == ArtifactWait::Video {
                    let (jid, sidx, dur) = extract_video_ledger_meta(request_body, job_id_hint);
                    pool.record_video_clip_generated(&acc_id, &jid, sidx, dur);
                }
                return Ok(resp);
            }
            Err(err) if is_retryable_account_error(&err) => {
                let mark_cd = should_mark_account_cooldown(&err);
                let safe_err =
                    crate::providers::museai::media::sanitize_api_error(&err.to_string());
                crate::runtime::logger::log_message(
                    "WARN",
                    "museai_chat",
                    &format!(
                        "Pooled Muse account id={acc_id} label='{acc_label}' failed (cooldown={mark_cd}): {safe_err}; failing over to next account"
                    ),
                );
                if mark_cd {
                    apply_capability_scoped_cooldown(pool, &acc_id, artifact_wait, &err);
                }
                tried_ids.push(acc_id);
                last_err = Some(err);
            }
            Err(err) => return Err(err),
        }
    }

    Err(last_err.unwrap_or_else(|| {
        io::Error::other("All Muse accounts failed during round-robin execution")
    }))
}

pub fn request_museai_chat_completion_with_pool(
    request_body: &[u8],
    config: &Config,
    artifact_wait: ArtifactWait,
    pool: Option<&MuseAccountPool>,
) -> io::Result<String> {
    let existing_thread_id = extract_thread_id(request_body)?;
    let job_id_hint = serde_json::from_slice::<serde_json::Value>(request_body)
        .ok()
        .and_then(|v| {
            v.get("job_id")
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    let prompt = if existing_thread_id.is_some() {
        extract_continuation_prompt(request_body)?
    } else {
        extract_user_prompt(request_body)?
    };

    let Some(pool) = pool.filter(|p| p.has_enabled_accounts()) else {
        return run_with_proxy_failover(config, artifact_wait, |effective_cfg| {
            let bootstrapped = bootstrap_museai_config(effective_cfg)?;
            crate::providers::museai::memory::record_thread_last_leased_account(Some("default"));
            let _ = crate::providers::museai::skills::ensure_account_skills_bootstrapped(
                "default",
                &bootstrapped.museai_vm_id,
            );
            match execute_museai_chat_attempt(
                request_body,
                &prompt,
                existing_thread_id.clone(),
                job_id_hint.as_deref(),
                &bootstrapped,
                artifact_wait,
                None,
            ) {
                Ok(ok) => Ok(ok),
                Err(err) if is_session_or_cold_wake_retryable(&err) => {
                    let is_cold_502 = is_cold_wake_gateway_error(&err);
                    if effective_cfg.museai_cookie.trim().is_empty() && !is_cold_502 {
                        return Err(err);
                    }
                    maybe_pause_before_session_or_wake_retry(effective_cfg, is_cold_502);
                    let fresh_cfg = if effective_cfg.museai_cookie.trim().is_empty() {
                        bootstrapped
                    } else {
                        bootstrap_museai_config_with_options(effective_cfg, true)?
                    };
                    let _ = crate::providers::museai::skills::ensure_account_skills_bootstrapped(
                        "default",
                        &fresh_cfg.museai_vm_id,
                    );
                    execute_museai_chat_attempt(
                        request_body,
                        &prompt,
                        existing_thread_id.clone(),
                        job_id_hint.as_deref(),
                        &fresh_cfg,
                        artifact_wait,
                        None,
                    )
                }
                Err(err) => Err(err),
            }
        });
    };

    let capability = PoolCapability::from(artifact_wait);

    if let Some(ref tid) = existing_thread_id {
        if let Some(owner_acc) = crate::providers::museai::threads::lookup_thread_account(tid) {
            let lease = acquire_account_with_wait(pool, &[], Some(&owner_acc), capability)?;
            let res = run_leased_attempt(
                pool,
                &lease,
                request_body,
                &prompt,
                Some(tid.clone()),
                job_id_hint.as_deref(),
                config,
                artifact_wait,
            );
            if res.is_ok() && artifact_wait == ArtifactWait::Video {
                let (jid, sidx, dur) =
                    extract_video_ledger_meta(request_body, job_id_hint.as_deref());
                pool.record_video_clip_generated(lease.account_id(), &jid, sidx, dur);
            }
            return res;
        }
    }

    dispatch_across_pool_with_runner(
        pool,
        request_body,
        job_id_hint.as_deref(),
        artifact_wait,
        |lease| {
            run_leased_attempt(
                pool,
                lease,
                request_body,
                &prompt,
                existing_thread_id.clone(),
                job_id_hint.as_deref(),
                config,
                artifact_wait,
            )
        },
    )
}

fn maybe_pause_before_session_or_wake_retry(cfg: &Config, is_cold_wake_502: bool) {
    let base_check = if cfg.museai_base_url.trim().is_empty() {
        "https://muse.ai"
    } else {
        cfg.museai_base_url.trim()
    };
    if !crate::providers::museai::transport::is_loopback_url(base_check) {
        let backoff_ms = if is_cold_wake_502 {
            COLD_WAKE_DAEMON_502_RETRY_BACKOFF_MS
        } else {
            COLD_WAKE_AUTH_RETRY_BACKOFF_MS
        };
        std::thread::sleep(Duration::from_millis(backoff_ms));
    }
}

#[allow(clippy::too_many_arguments)]
fn run_leased_attempt(
    pool: &MuseAccountPool,
    lease: &MuseAccountLease,
    request_body: &[u8],
    prompt: &str,
    existing_thread_id: Option<String>,
    job_id_hint: Option<&str>,
    base_config: &Config,
    artifact_wait: ArtifactWait,
) -> io::Result<String> {
    let acc_id = lease.account_id();
    crate::providers::museai::memory::record_thread_last_leased_account(Some(acc_id));
    let _ = crate::providers::museai::skills::ensure_account_skills_bootstrapped(
        acc_id,
        &lease.account().vm_id,
    );
    let acc_cfg = lease.account().apply_to_config(base_config);

    run_with_proxy_failover(&acc_cfg, artifact_wait, |effective_cfg| {
        let (bootstrapped, _) =
            bootstrap_museai_config_for_lease(effective_cfg, pool, lease, false)?;
        let _ = crate::providers::museai::skills::ensure_account_skills_bootstrapped(
            acc_id,
            &bootstrapped.museai_vm_id,
        );

        match execute_museai_chat_attempt(
            request_body,
            prompt,
            existing_thread_id.clone(),
            job_id_hint,
            &bootstrapped,
            artifact_wait,
            Some(acc_id),
        ) {
            Ok(ok) => Ok(ok),
            Err(err) if is_session_or_cold_wake_retryable(&err) => {
                let is_cold_502 = is_cold_wake_gateway_error(&err);
                pool.invalidate_session_cache(acc_id);
                if effective_cfg.museai_cookie.trim().is_empty() && !is_cold_502 {
                    return Err(err);
                }
                maybe_pause_before_session_or_wake_retry(effective_cfg, is_cold_502);
                let fresh_cfg = if effective_cfg.museai_cookie.trim().is_empty() {
                    bootstrapped
                } else {
                    let (refreshed, _) =
                        bootstrap_museai_config_for_lease(effective_cfg, pool, lease, true)?;
                    refreshed
                };
                let _ = crate::providers::museai::skills::ensure_account_skills_bootstrapped(
                    acc_id,
                    &fresh_cfg.museai_vm_id,
                );
                execute_museai_chat_attempt(
                    request_body,
                    prompt,
                    existing_thread_id.clone(),
                    job_id_hint,
                    &fresh_cfg,
                    artifact_wait,
                    Some(acc_id),
                )
            }
            Err(err) => Err(err),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::museai::chat::{
        apply_static_media_proxy, classify_chat_stream_reset, rewrite_proxy_url_for_static_media,
    };

    #[test]
    fn cvm_reset_code_5_and_stream_resets_classify_retryable_and_cooldown() {
        let typed_reset = classify_chat_stream_reset(5, "");
        assert_eq!(typed_reset.kind(), io::ErrorKind::ConnectionReset);
        assert_eq!(typed_reset.to_string(), "Muse chat reset code=5");
        assert!(is_retryable_account_error(&typed_reset));
        assert!(should_mark_account_cooldown(&typed_reset));

        let legacy_other_reset = io::Error::other("Muse chat reset code=5");
        assert!(is_retryable_account_error(&legacy_other_reset));
        assert!(should_mark_account_cooldown(&legacy_other_reset));

        let quota_reset = classify_chat_stream_reset(
            5,
            "You’ve reached your weekly video generation limit. Upgrade now to create more videos.",
        );
        assert_eq!(quota_reset.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(
            quota_cooldown_secs(&quota_reset),
            Some(QUOTA_WEEKLY_COOLDOWN_SECS)
        );

        let region_reset = classify_chat_stream_reset(
            5,
            "video generation is not available for the country/region this account is in",
        );
        assert_eq!(region_reset.kind(), io::ErrorKind::Unsupported);
        assert!(is_retryable_account_error(&region_reset));

        for msg in [
            "Sentinel stream reset: code=5, reason=daemon restart",
            "fs.raw reset stream with code 5: stream closed",
            "Noise handshake error: WebSocket closed mid-handshake",
            "Muse WebSocket connection failed: HTTP error: 503 Service Unavailable",
        ] {
            let err = io::Error::other(msg);
            assert!(is_retryable_account_error(&err), "must retry on: {msg}");
            assert!(
                should_mark_account_cooldown(&err),
                "must mark transient cooldown on: {msg}"
            );
        }

        let cold_502 = io::Error::other("Muse chat returned HTTP 502");
        assert!(is_cold_wake_gateway_error(&cold_502));
        assert!(is_session_or_cold_wake_retryable(&cold_502));
    }

    #[test]
    fn quota_412_7d_and_region_errors_classify_and_fail_over_cleanly() {
        let err_quota = io::Error::new(
            io::ErrorKind::WouldBlock,
            "Muse account quota or rate limit reached during video generation",
        );
        assert!(is_retryable_account_error(&err_quota));
        assert!(should_mark_account_cooldown(&err_quota));

        let err_412 = io::Error::other("Muse chat returned HTTP 412");
        assert!(is_retryable_account_error(&err_412));
        assert!(should_mark_account_cooldown(&err_412));

        let err_verbatim_7d = io::Error::new(
            io::ErrorKind::WouldBlock,
            "You’ve reached your weekly video generation limit. Upgrade now to create more videos.",
        );
        assert_eq!(
            quota_cooldown_secs(&err_verbatim_7d),
            Some(QUOTA_WEEKLY_COOLDOWN_SECS)
        );

        let err_last_7d = io::Error::new(
            io::ErrorKind::WouldBlock,
            "Your video limit for the last 7 days has been reached. Please try again later.",
        );
        assert_eq!(
            quota_cooldown_secs(&err_last_7d),
            Some(QUOTA_WEEKLY_COOLDOWN_SECS)
        );

        let err_region = io::Error::new(
            io::ErrorKind::Unsupported,
            "Muse video region blocked: video generation is not available for the country/region this account is in",
        );
        assert!(is_retryable_account_error(&err_region));
        assert!(should_mark_account_cooldown(&err_region));
        assert!(!is_auth_refreshable_error(&err_region));
    }

    #[test]
    fn proxy_407_and_connect_failures_trigger_round_robin_retry() {
        let err_407 = io::Error::other(
            "Muse.ai session bootstrap failed: CONNECT proxy failed: proxy server responded 407/407",
        );
        assert!(is_retryable_account_error(&err_407));
        assert!(is_proxy_transport_error(&err_407));

        let err_timeout = io::Error::other("Muse.ai session bootstrap failed: operation timed out");
        assert!(is_retryable_account_error(&err_timeout));

        let err_invalid = io::Error::new(io::ErrorKind::InvalidInput, "bad prompt");
        assert!(!is_retryable_account_error(&err_invalid));
    }

    #[test]
    fn video_and_image_flows_rewrite_residential_proxy_to_static_only_with_rr() {
        let resi_url = "http://residential~US~muse-acc-01~muse~clean:guard@127.0.0.1:3128";
        assert_eq!(
            rewrite_proxy_url_for_static_media(resi_url, "static_ip").expect("rewrite resi"),
            "http://static_ip~~unmetered~rr:guard@127.0.0.1:3128"
        );
        let mut chat_cfg = Config {
            museai_proxy_url: resi_url.to_string(),
            ..Config::default()
        };
        apply_static_media_proxy(&mut chat_cfg, ArtifactWait::None).expect("chat proxy");
        assert_eq!(chat_cfg.museai_proxy_url, resi_url);

        for wait in [ArtifactWait::Video, ArtifactWait::Image] {
            let mut media_cfg = Config {
                museai_proxy_url: resi_url.to_string(),
                ..Config::default()
            };
            apply_static_media_proxy(&mut media_cfg, wait).expect("media proxy");
            assert_eq!(
                media_cfg.museai_proxy_url,
                "http://static_ip~~unmetered~rr:guard@127.0.0.1:3128"
            );
        }
    }

    #[test]
    fn run_with_proxy_failover_rotates_past_407_to_healthy_static_proxy() {
        let cfg = Config {
            museai_proxy_url: "http://bad-407.invalid:8080,http://healthy-static.invalid:8080"
                .to_string(),
            ..Config::default()
        };
        let mut tried = Vec::new();
        let res = run_with_proxy_failover(&cfg, ArtifactWait::Video, |attempt_cfg| {
            tried.push(attempt_cfg.museai_proxy_url.clone());
            if attempt_cfg.museai_proxy_url.contains("bad-407") {
                Err(io::Error::other(
                    "Muse.ai session bootstrap failed: CONNECT proxy failed: proxy server responded 407/407",
                ))
            } else {
                Ok("ok-via-healthy-static".to_string())
            }
        });
        assert_eq!(
            res.expect("must fail over to healthy proxy"),
            "ok-via-healthy-static"
        );
        assert!(tried.iter().any(|u| u.contains("healthy-static")));
    }
}
