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

const DEFAULT_MEDIA_STATIC_POOL: &str = "static_ip";

fn split_proxy_host_port(hostport: &str) -> (&str, Option<u16>) {
    let authority = hostport.split(['/', '?', '#']).next().unwrap_or(hostport);
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let (host, rest) = after_bracket.split_once(']').unwrap_or((after_bracket, ""));
        let port = rest.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
        (host, port)
    } else if let Some((host, port_str)) = authority.rsplit_once(':') {
        if !host.contains(':') {
            return (host, port_str.parse::<u16>().ok());
        }
        (authority, None)
    } else {
        (authority, None)
    }
}

fn is_proxy_guard_host(hostport: &str) -> bool {
    let (host, port) = split_proxy_host_port(hostport);
    let lower = host.to_ascii_lowercase();
    lower == "localhost"
        || lower == "127.0.0.1"
        || lower == "::1"
        || lower == "proxy-guard"
        || lower == "proxy_guard"
        || lower == "proxyguard"
        || lower.starts_with("proxy-guard.")
        || lower.starts_with("proxy_guard.")
        || lower.ends_with(".proxy-guard")
        || port == Some(3128)
}

fn looks_like_direct_residential_upstream(user: &str, hostport: &str) -> bool {
    if user.contains('~') {
        return false;
    }
    let (host, _) = split_proxy_host_port(hostport);
    let host_lower = host.to_ascii_lowercase();
    let user_lower = user.to_ascii_lowercase();
    let resi_host = [
        "dataimpulse.com",
        "oxylabs.io",
        "brightdata.com",
        "superproxy.io",
        "smartproxy.com",
        "decodo.com",
        "iproyal.com",
        "netnut.io",
        "soax.com",
        "packetstream.io",
    ]
    .iter()
    .any(|d| host_lower == *d || host_lower.ends_with(&format!(".{d}")))
        || host_lower.starts_with("resi.")
        || host_lower.contains("residential");
    let resi_user = user_lower.contains("_cr.")
        || user_lower.contains("__cr.")
        || user_lower.contains("-cc-")
        || user_lower.contains("-country-")
        || user_lower.contains("sessid")
        || user_lower.contains("-session-")
        || user_lower.contains("_sid.");
    resi_host || resi_user
}

/// Rewrites a proxy URL for Muse video/image generation so it routes strictly through a static
/// proxy pool (e.g. `static_ip~~unmetered`) instead of `residential~<COUNTRY>~<session_id>~...`
/// or `~clean` (which can overflow to metered residential bandwidth in `proxy-guard`).
///
/// Fails closed if the URL points directly to a third-party metered residential proxy provider
/// without going through `proxy-guard` or `GW_MUSEAI_STATIC_PROXY_URL`.
pub fn rewrite_proxy_url_for_static_media(
    raw_proxy_url: &str,
    static_pool: &str,
) -> io::Result<String> {
    let trimmed = raw_proxy_url.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let pool = static_pool.trim().trim_matches('~');
    let target_pool = if pool.is_empty() {
        DEFAULT_MEDIA_STATIC_POOL
    } else {
        pool
    };
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Ok(trimmed.to_string());
    };
    let (authority, suffix) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if let Some((userinfo, hostport)) = authority.rsplit_once('@') {
        let (user, pass_opt) = match userinfo.split_once(':') {
            Some((u, p)) => (u, Some(p)),
            None => (userinfo, None),
        };
        if looks_like_direct_residential_upstream(user, hostport) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Muse video/image generation refuses direct residential upstream proxies; configure GW_MUSEAI_STATIC_PROXY_URL (or GW_MUSEAI_MEDIA_PROXY_URL) or route via proxy-guard",
            ));
        }
        let lower_user = user.to_ascii_lowercase();
        let needs_static_rewrite = user.contains('~')
            || lower_user.starts_with("residential")
            || lower_user.starts_with("resi")
            || lower_user.starts_with("clean")
            || is_proxy_guard_host(hostport);
        if needs_static_rewrite {
            // `static_ip~~unmetered` strips `~unmetered` into `tag = Some("unmetered")` (bypassing
            // `block_media: true` on fallback downloads) and parses remaining `static_ip~` as
            // `pool = Some(target_pool)`, `country = None`, `session_id = None`, `dynamic_clean = false`.
            let new_userinfo = match pass_opt {
                Some(pass) => format!("{target_pool}~~unmetered:{pass}"),
                None => format!("{target_pool}~~unmetered"),
            };
            return Ok(format!("{scheme}://{new_userinfo}@{hostport}{suffix}"));
        }
        return Ok(trimmed.to_string());
    }
    if looks_like_direct_residential_upstream("", authority) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Muse video/image generation refuses direct residential upstream proxies; configure GW_MUSEAI_STATIC_PROXY_URL (or GW_MUSEAI_MEDIA_PROXY_URL) or route via proxy-guard",
        ));
    }
    if is_proxy_guard_host(authority) {
        return Ok(format!(
            "{scheme}://{target_pool}~~unmetered@{authority}{suffix}"
        ));
    }
    Ok(trimmed.to_string())
}

/// Applies static-only proxy routing for Muse video and image generation flows.
/// Chat requests (`ArtifactWait::None`) keep their configured proxy unchanged.
pub(crate) fn apply_static_media_proxy(
    config: &mut Config,
    artifact_wait: ArtifactWait,
) -> io::Result<()> {
    if !matches!(artifact_wait, ArtifactWait::Video | ArtifactWait::Image) {
        return Ok(());
    }
    if let Some(explicit_static) = std::env::var("GW_MUSEAI_MEDIA_PROXY_URL")
        .ok()
        .or_else(|| std::env::var("GW_MUSEAI_STATIC_PROXY_URL").ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    {
        config.museai_proxy_url = explicit_static;
        return Ok(());
    }
    if config.museai_proxy_url.trim().is_empty() {
        return Ok(());
    }
    let static_pool = std::env::var("GW_MUSEAI_MEDIA_STATIC_POOL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_MEDIA_STATIC_POOL.to_string());
    config.museai_proxy_url =
        rewrite_proxy_url_for_static_media(&config.museai_proxy_url, &static_pool)?;
    Ok(())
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
        let mut effective_cfg = config.clone();
        apply_static_media_proxy(&mut effective_cfg, artifact_wait)?;
        let bootstrapped = bootstrap_museai_config(&effective_cfg)?;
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
    let (mut acc_cfg, _) = lease.effective_config(base_config);
    apply_static_media_proxy(&mut acc_cfg, artifact_wait)?;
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

    #[test]
    fn video_and_image_flows_rewrite_residential_proxy_to_static_only() {
        let resi_url = "http://residential~US~muse-acc-01~muse~clean:guard@127.0.0.1:3128";
        assert_eq!(
            rewrite_proxy_url_for_static_media(resi_url, "static_ip").unwrap(),
            "http://static_ip~~unmetered:guard@127.0.0.1:3128"
        );
        assert_eq!(
            rewrite_proxy_url_for_static_media("http://127.0.0.1:3128", "static_ip").unwrap(),
            "http://static_ip~~unmetered@127.0.0.1:3128"
        );
        assert_eq!(
            rewrite_proxy_url_for_static_media("http://proxy-guard:3128", "static_ip").unwrap(),
            "http://static_ip~~unmetered@proxy-guard:3128"
        );
        assert_eq!(
            rewrite_proxy_url_for_static_media(
                "http://static_isp_us~US~acc-1~muse~clean:guard@127.0.0.1:3128",
                "static_ip"
            )
            .unwrap(),
            "http://static_ip~~unmetered:guard@127.0.0.1:3128"
        );

        // Direct third-party metered residential upstreams fail closed for Video/Image
        for direct_resi in [
            "http://user__cr.us_sid.acc1:pass@gw.dataimpulse.com:823",
            "http://customer-x-cc-us-sessid-acc1:pass@pr.oxylabs.io:7777",
        ] {
            let err = rewrite_proxy_url_for_static_media(direct_resi, "static_ip")
                .expect_err("must refuse direct residential upstream");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }

        // Chat keeps residential sticky session unchanged
        let mut chat_cfg = Config {
            museai_proxy_url: resi_url.to_string(),
            ..Config::default()
        };
        apply_static_media_proxy(&mut chat_cfg, ArtifactWait::None).unwrap();
        assert_eq!(chat_cfg.museai_proxy_url, resi_url);

        // Video and Image both enforce static_ip~~unmetered without residential/country/session_id/clean
        for wait in [ArtifactWait::Video, ArtifactWait::Image] {
            let mut media_cfg = Config {
                museai_proxy_url: resi_url.to_string(),
                ..Config::default()
            };
            apply_static_media_proxy(&mut media_cfg, wait).unwrap();
            assert_eq!(
                media_cfg.museai_proxy_url,
                "http://static_ip~~unmetered:guard@127.0.0.1:3128"
            );
            assert!(!media_cfg.museai_proxy_url.contains("residential"));
            assert!(!media_cfg.museai_proxy_url.contains("US"));
            assert!(!media_cfg.museai_proxy_url.contains("muse-acc-01"));
            assert!(!media_cfg.museai_proxy_url.contains("clean"));
        }
    }
}
