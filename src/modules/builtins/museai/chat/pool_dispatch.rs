//! Multi-account round-robin dispatch and retryable failover for Muse chat completions.

use super::executor::execute_museai_chat_attempt;
use super::{extract_continuation_prompt, extract_thread_id, extract_user_prompt};
use crate::config::Config;
use crate::providers::museai::accounts::{MuseAccountLease, MuseAccountPool};
use crate::providers::museai::media::ArtifactWait;
use crate::providers::museai::session::{
    bootstrap_museai_config, bootstrap_museai_config_for_lease,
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

fn is_retryable_account_error(err: &io::Error) -> bool {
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
    let lower = err.to_string().to_ascii_lowercase();
    lower.contains("connect proxy failed")
        || lower.contains("proxy server responded")
        || lower.contains("407")
        || lower.contains("proxy authentication")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
}

/// Determines whether a retryable error reflects account/session/proxy health (warranting cooldown)
/// vs. a transient single-stream network hiccup (failover without burning the account for 120s).
pub(crate) fn should_mark_account_cooldown(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    if matches!(
        extract_muse_http_status(err),
        Some(401 | 403 | 407 | 429 | 502 | 503)
    ) {
        return true;
    }
    let lower = err.to_string().to_ascii_lowercase();
    lower.contains("connect proxy failed")
        || lower.contains("proxy server responded")
        || lower.contains("proxy authentication")
        || lower.contains("407")
        || lower.contains("rate limit")
        || lower.contains("quota")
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
        let bootstrapped = bootstrap_museai_config(config)?;
        return execute_museai_chat_attempt(
            request_body,
            &prompt,
            existing_thread_id,
            job_id_hint.as_deref(),
            &bootstrapped,
            artifact_wait,
            None,
        );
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
                last_err = Some(e);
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
                if should_mark_account_cooldown(&err) {
                    pool.mark_cooldown(&acc_id, &err.to_string());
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
    let (acc_cfg, _) = lease.effective_config(base_config);
    let (bootstrapped, used_cache) =
        bootstrap_museai_config_for_lease(&acc_cfg, pool, lease, false)?;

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
        Err(err) if used_cache && is_auth_refreshable_error(&err) => {
            pool.invalidate_session_cache(acc_id);
            let (fresh_cfg, _) = bootstrap_museai_config_for_lease(&acc_cfg, pool, lease, true)?;
            execute_museai_chat_attempt(
                request_body,
                prompt,
                existing_thread_id,
                job_id_hint,
                &fresh_cfg,
                artifact_wait,
                Some(acc_id),
            )
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_407_and_connect_failures_trigger_round_robin_retry() {
        let err_407 = io::Error::other(
            "Muse.ai session bootstrap failed: CONNECT proxy failed: proxy server responded 407/407",
        );
        assert!(is_retryable_account_error(&err_407));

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
}
