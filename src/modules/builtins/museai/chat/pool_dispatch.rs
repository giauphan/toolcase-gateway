//! Multi-account round-robin dispatch and retryable failover for Muse chat completions.

use super::executor::execute_museai_chat_attempt;
use super::proxy_routing::{
    expand_failover_attempts, is_proxy_transport_error, mark_proxy_cooldown,
    resolve_control_plane_proxies_for_attempt, sanitize_proxy_for_log,
};
use super::{extract_continuation_prompt, extract_thread_id, extract_user_prompt};
use crate::config::Config;
use crate::providers::museai::accounts::{MuseAccountLease, MuseAccountPool};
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
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|tok| tok.parse::<u16>().ok())
}

fn is_auth_refreshable_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied
        || matches!(extract_muse_http_status(err), Some(401 | 403))
}

pub(crate) const QUOTA_WEEKLY_COOLDOWN_SECS: u64 = 21_600;
pub(crate) const QUOTA_DAILY_COOLDOWN_SECS: u64 = 10_800;
pub(crate) const QUOTA_TRANSIENT_COOLDOWN_SECS: u64 = 1_800;

fn is_account_quota_or_missing_media_error(lower: &str) -> bool {
    lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("quota")
        || lower.contains("usage limit")
        || lower.contains("24-hour")
        || lower.contains("24 hour")
        || lower.contains("7-day")
        || lower.contains("7 day")
        || lower.contains("weekly limit")
        || lower.contains("daily limit")
        || lower.contains("generation limit")
        || lower.contains("limit reached")
        || lower.contains("limit has been reached")
        || lower.contains("reached your")
        || lower.contains("too many requests")
        || lower.contains("out of credits")
        || lower.contains("without a supported public https artifact")
        || lower.contains("unavailable on this account")
}

pub(crate) fn quota_cooldown_secs(err: &io::Error) -> Option<u64> {
    let lower = err.to_string().to_ascii_lowercase();
    if !is_account_quota_or_missing_media_error(&lower) {
        return None;
    }
    if lower.contains("7-day") || lower.contains("7 day") || lower.contains("weekly limit") {
        return Some(QUOTA_WEEKLY_COOLDOWN_SECS);
    }
    if lower.contains("24-hour")
        || lower.contains("24 hour")
        || lower.contains("daily limit")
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

pub(crate) fn is_retryable_account_error(err: &io::Error) -> bool {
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
    ) {
        return true;
    }
    if matches!(
        extract_muse_http_status(err),
        Some(401 | 403 | 407 | 429 | 500 | 502 | 503 | 504)
    ) {
        return true;
    }
    if is_proxy_transport_error(err) {
        return true;
    }
    let lower = err.to_string().to_ascii_lowercase();
    is_account_quota_or_missing_media_error(&lower)
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
}

pub(crate) fn should_mark_account_cooldown(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::WouldBlock
    ) {
        return true;
    }
    if matches!(
        extract_muse_http_status(err),
        Some(401 | 403 | 407 | 429 | 502 | 503)
    ) {
        return true;
    }
    if is_proxy_transport_error(err) {
        return true;
    }
    let lower = err.to_string().to_ascii_lowercase();
    is_account_quota_or_missing_media_error(&lower)
        || lower.contains("unauthorized")
        || lower.contains("vm offline")
}

fn acquire_account_with_wait(
    pool: &MuseAccountPool,
    exclude_ids: &[String],
    specific_id: Option<&str>,
) -> io::Result<MuseAccountLease> {
    let exclude_refs: Vec<&str> = exclude_ids.iter().map(String::as_str).collect();
    let wait_secs = pool.pool_wait_timeout_secs().max(1);
    pool.acquire_with_wait(&exclude_refs, specific_id, Duration::from_secs(wait_secs))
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
        return attempt_fn(base_cfg);
    }
    let attempts = expand_failover_attempts(candidates);
    let total = attempts.len();
    let mut last_err: Option<io::Error> = None;

    for (idx, candidate) in attempts.iter().enumerate() {
        let mut cfg = base_cfg.clone();
        cfg.museai_proxy_url = candidate.clone();
        match attempt_fn(&cfg) {
            Ok(resp) => return Ok(resp),
            Err(err) if is_proxy_transport_error(&err) => {
                mark_proxy_cooldown(candidate);
                let has_more = idx + 1 < total;
                if has_more {
                    crate::runtime::logger::log_message(
                        "WARN",
                        "museai_chat",
                        &format!(
                            "Muse proxy {} failed ({}); rotating to next static proxy ({}/{})",
                            sanitize_proxy_for_log(candidate),
                            err,
                            idx + 2,
                            total
                        ),
                    );
                }
                last_err = Some(err);
            }
            Err(err) => return Err(err),
        }
    }

    Err(last_err.unwrap_or_else(|| {
        io::Error::other("All configured Muse proxy candidates failed during round-robin failover")
    }))
}

pub fn request_museai_chat_completion_with_pool(
    request_body: &[u8],
    config: &Config,
    artifact_wait: ArtifactWait,
    pool: Option<&MuseAccountPool>,
) -> io::Result<String> {
    let existing_thread_id = extract_thread_id(request_body)?;
    let prompt = if existing_thread_id.is_some() {
        extract_continuation_prompt(request_body)?
    } else {
        extract_user_prompt(request_body)?
    };
    let job_id_hint = serde_json::from_slice::<serde_json::Value>(request_body)
        .ok()
        .and_then(|v| v.get("job_id").and_then(|j| j.as_str()).map(str::to_string));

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
                Err(err)
                    if is_auth_refreshable_error(&err)
                        && !effective_cfg.museai_cookie.trim().is_empty() =>
                {
                    let fresh_cfg = bootstrap_museai_config_with_options(effective_cfg, true)?;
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

    if let Some(ref tid) = existing_thread_id {
        if let Some(owner_acc) = crate::providers::museai::threads::lookup_thread_account(tid) {
            let lease = acquire_account_with_wait(pool, &[], Some(&owner_acc))?;
            return run_leased_attempt(
                pool,
                &lease,
                request_body,
                &prompt,
                Some(tid.clone()),
                job_id_hint.as_deref(),
                config,
                artifact_wait,
            );
        }
    }

    let max_attempts = pool.healthy_account_count().clamp(1, 16);
    let mut tried_ids = Vec::with_capacity(max_attempts);
    let mut last_err: Option<io::Error> = None;

    for _ in 0..max_attempts {
        let lease = match acquire_account_with_wait(pool, &tried_ids, None) {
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
                "Acquired pooled Muse account id={} label='{}' strategy={} rr_enabled={}",
                acc_id,
                acc_label,
                pool.rotation_strategy().as_str(),
                pool.round_robin_enabled()
            ),
        );
        match run_leased_attempt(
            pool,
            &lease,
            request_body,
            &prompt,
            existing_thread_id.clone(),
            job_id_hint.as_deref(),
            config,
            artifact_wait,
        ) {
            Ok(resp) => return Ok(resp),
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
                    if let Some(secs) = quota_cooldown_secs(&err) {
                        pool.mark_cooldown_for(&acc_id, secs, &err.to_string());
                    } else {
                        pool.mark_cooldown(&acc_id, &err.to_string());
                    }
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
            Err(err) if is_auth_refreshable_error(&err) => {
                pool.invalidate_session_cache(acc_id);
                if effective_cfg.museai_cookie.trim().is_empty() {
                    return Err(err);
                }
                let (fresh_cfg, _) =
                    bootstrap_museai_config_for_lease(effective_cfg, pool, lease, true)?;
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
        apply_static_media_proxy, rewrite_proxy_url_for_static_media,
    };

    #[test]
    fn quota_and_missing_media_errors_trigger_account_cooldown_and_pool_failover() {
        let err_quota = io::Error::new(
            io::ErrorKind::WouldBlock,
            "Muse account quota or rate limit reached during video generation",
        );
        assert!(is_retryable_account_error(&err_quota));
        assert!(should_mark_account_cooldown(&err_quota));

        let err_missing_artifact = io::Error::new(
            io::ErrorKind::Unsupported,
            "Muse video generation completed without a supported public HTTPS artifact",
        );
        assert!(is_retryable_account_error(&err_missing_artifact));
        assert!(should_mark_account_cooldown(&err_missing_artifact));
        assert_eq!(
            quota_cooldown_secs(&err_quota),
            Some(QUOTA_DAILY_COOLDOWN_SECS)
        );
        assert_eq!(
            quota_cooldown_secs(&err_missing_artifact),
            Some(QUOTA_TRANSIENT_COOLDOWN_SECS)
        );
        let err_weekly = io::Error::new(
            io::ErrorKind::WouldBlock,
            "You reached your 7-day video limit on Muse",
        );
        assert_eq!(
            quota_cooldown_secs(&err_weekly),
            Some(QUOTA_WEEKLY_COOLDOWN_SECS)
        );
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

        let err_ureq_global = io::Error::other("Muse.ai session bootstrap failed: timeout: global");
        assert!(is_retryable_account_error(&err_ureq_global));

        let err_ureq_connect =
            io::Error::other("Muse.ai session bootstrap failed: timeout: connect");
        assert!(is_retryable_account_error(&err_ureq_connect));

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
        assert_eq!(
            rewrite_proxy_url_for_static_media("http://127.0.0.1:3128", "static_ip")
                .expect("rewrite loopback"),
            "http://static_ip~~unmetered~rr@127.0.0.1:3128"
        );
        assert_eq!(
            rewrite_proxy_url_for_static_media("http://proxy-guard:3128", "static_ip")
                .expect("rewrite proxy-guard"),
            "http://static_ip~~unmetered~rr@proxy-guard:3128"
        );
        assert_eq!(
            rewrite_proxy_url_for_static_media(
                "http://static_isp_us~US~acc-1~muse~clean:guard@127.0.0.1:3128",
                "static_ip"
            )
            .expect("rewrite static_isp_us"),
            "http://static_ip~~unmetered~rr:guard@127.0.0.1:3128"
        );

        for direct_resi in [
            "http://user__cr.us_sid.acc1:pass@gw.dataimpulse.com:823",
            "http://customer-x-cc-us-sessid-acc1:pass@pr.oxylabs.io:7777",
        ] {
            let err = rewrite_proxy_url_for_static_media(direct_resi, "static_ip")
                .expect_err("must refuse direct residential upstream");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }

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
            assert!(!media_cfg.museai_proxy_url.contains("residential"));
            assert!(!media_cfg.museai_proxy_url.contains("US"));
            assert!(!media_cfg.museai_proxy_url.contains("muse-acc-01"));
            assert!(!media_cfg.museai_proxy_url.contains("clean"));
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
        assert!(
            tried.iter().any(|u| u.contains("healthy-static")),
            "must succeed via healthy static proxy"
        );
    }
}
