use crate::config::Config;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod purge;
pub use purge::*;
mod registry;
pub use registry::*;
mod remote;
pub use remote::*;
mod spawn;
pub use spawn::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub struct CleanupStats {
    pub last_run_timestamp: u64,
    pub last_threads_purged: usize,
    pub last_jobs_purged: usize,
    pub total_cycles_run: u64,
}

static CLEANUP_STATS: Mutex<CleanupStats> = Mutex::new(CleanupStats {
    last_run_timestamp: 0,
    last_threads_purged: 0,
    last_jobs_purged: 0,
    total_cycles_run: 0,
});

static CLEANUP_RUNNING: AtomicBool = AtomicBool::new(false);
static WORKER_SPAWNED: AtomicBool = AtomicBool::new(false);

pub fn get_cleanup_stats() -> CleanupStats {
    CLEANUP_STATS
        .lock()
        .map(|s| *s)
        .unwrap_or_else(|e| *e.into_inner())
}

pub fn update_cleanup_stats(threads: usize, jobs: usize) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut s = match CLEANUP_STATS.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    s.last_run_timestamp = now;
    s.last_threads_purged = threads;
    s.last_jobs_purged = jobs;
    s.total_cycles_run = s.total_cycles_run.saturating_add(1);
}

pub fn cleanup_tracked_threads_once() -> usize {
    let global_ttl = std::env::var("GW_MUSEAI_THREAD_RETENTION_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(7200);

    cleanup_tracked_threads_with_ttl(global_ttl)
}

pub fn cleanup_tracked_threads_with_ttl(global_ttl: u64) -> usize {
    let fallback_cfg = config_from_env();
    cleanup_tracked_threads_with_ttl_and_config(global_ttl, &fallback_cfg, None)
}

pub fn cleanup_tracked_threads_with_ttl_and_config(
    global_ttl: u64,
    fallback_cfg: &Config,
    pool: Option<&crate::providers::museai::accounts::MuseAccountPool>,
) -> usize {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    sync_threads_from_disk();

    let mut to_delete = Vec::new();
    if let Ok(mut threads) = tracked_threads().lock() {
        let mut i = 0;
        while i < threads.len() {
            let thread_ttl = if threads[i].config.museai_thread_retention_secs == 0 {
                0
            } else {
                std::cmp::min(threads[i].config.museai_thread_retention_secs, global_ttl)
            };
            if now >= threads[i].created_at.saturating_add(thread_ttl) {
                to_delete.push(threads.remove(i));
            } else {
                i += 1;
            }
        }
    }

    let deleted_count = to_delete.len();
    for thread in to_delete {
        let (base_url, effective_cfg) = resolve_thread_cleanup_config(
            &thread.id,
            Some(&thread.base_url),
            Some(&thread.config),
            thread.account_id.as_deref(),
            fallback_cfg,
            pool,
        );
        remove_thread_from_disk(&thread.id);
        let _ = delete_muse_thread(&base_url, &thread.id, &effective_cfg);
    }
    deleted_count
}

pub fn config_from_env() -> Config {
    Config {
        museai_base_url: std::env::var("GW_MUSEAI_BASE_URL")
            .unwrap_or_else(|_| "https://muse.ai".to_string()),
        museai_cookie: std::env::var("GW_MUSEAI_COOKIE").unwrap_or_default(),
        museai_ws_url: std::env::var("GW_MUSEAI_WS_URL")
            .unwrap_or_else(|_| "wss://hatch.metaaivm.com/v1/noise".to_string()),
        museai_access_token: std::env::var("GW_MUSEAI_ACCESS_TOKEN").unwrap_or_default(),
        museai_notary_token: std::env::var("GW_MUSEAI_NOTARY_TOKEN").unwrap_or_default(),
        museai_vm_id: std::env::var("GW_MUSEAI_VM_ID").unwrap_or_default(),
        museai_auto_cleanup_threads: std::env::var("GW_MUSEAI_AUTO_CLEANUP_THREADS")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(true),
        museai_thread_retention_secs: std::env::var("GW_MUSEAI_THREAD_RETENTION_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(7200),
        museai_proxy_url: std::env::var("GW_MUSEAI_PROXY_URL").unwrap_or_default(),
        museai_cleanup_interval_secs: std::env::var("GW_MUSEAI_CLEANUP_INTERVAL_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(300),
        ..Default::default()
    }
}

pub fn cleanup_cycle_once() -> (usize, usize) {
    let ttl_secs = std::env::var("GW_MUSEAI_THREAD_RETENTION_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(7200);

    let cfg = config_from_env();
    cleanup_cycle_with_config(ttl_secs, &cfg)
}

pub fn cleanup_cycle_with_ttl(ttl_secs: u64) -> (usize, usize) {
    let cfg = config_from_env();
    cleanup_cycle_with_config(ttl_secs, &cfg)
}

pub fn cleanup_cycle_with_config(ttl_secs: u64, config: &Config) -> (usize, usize) {
    if CLEANUP_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        crate::runtime::logger::log_message(
            "INFO",
            "museai:cleanup",
            "cleanup cycle already in progress, skipping concurrent run",
        );
        return (0, 0);
    }
    struct RunGuard;
    impl Drop for RunGuard {
        fn drop(&mut self) {
            CLEANUP_RUNNING.store(false, Ordering::SeqCst);
        }
    }
    let _guard = RunGuard;

    let global_pool = active_cleanup_account_pool();
    let mut remote_purged = 0usize;
    let owned_threads = gateway_owned_thread_ids();
    if !owned_threads.is_empty() {
        let (owned_accounts, has_unscoped) = gateway_owned_account_ids();
        let mut seen_identities = std::collections::HashSet::new();
        let mut candidate_configs = Vec::new();
        if let Some(ref pool) = global_pool {
            for (acc_id, acc_cfg) in pool.enabled_account_configs(config) {
                if has_unscoped || owned_accounts.contains(&acc_id) {
                    candidate_configs.push(acc_cfg);
                }
            }
        }
        if has_unscoped || global_pool.is_none() {
            candidate_configs.push(config.clone());
        }
        for cand in candidate_configs {
            if cand.museai_cookie.trim().is_empty()
                && cand.museai_access_token.trim().is_empty()
                && cand.museai_notary_token.trim().is_empty()
            {
                continue;
            }
            let key = format!(
                "{}|{}|{}",
                cand.museai_base_url, cand.museai_cookie, cand.museai_access_token
            );
            if seen_identities.insert(key) {
                remote_purged += purge_remote_cvm_threads_older_than(ttl_secs, &cand).unwrap_or(0);
            }
        }
    }

    if let Some(ref pool) = global_pool {
        let _ = pool.purge_expired_ledger_clips();
    }

    let threads_cleaned =
        cleanup_tracked_threads_with_ttl_and_config(ttl_secs, config, global_pool.as_deref());

    let cfg_for_video = config.clone();
    let pool_for_video = global_pool.clone();
    let video_jobs_cleaned =
        super::lifecycle::cleanup_expired_video_jobs_with_callback(ttl_secs, move |job| {
            if let Some(ref tid) = job.thread_id {
                let (base_url, eff_cfg) = resolve_thread_cleanup_config(
                    tid,
                    None,
                    None,
                    None,
                    &cfg_for_video,
                    pool_for_video.as_deref(),
                );
                unregister_thread(tid);
                let _ = delete_muse_thread(&base_url, tid, &eff_cfg);
            }
        })
        .unwrap_or(0);

    let cfg_for_image = config.clone();
    let pool_for_image = global_pool;
    let image_jobs_cleaned =
        super::image::lifecycle::cleanup_expired_image_jobs_with_callback(ttl_secs, move |job| {
            if let Some(ref tid) = job.thread_id {
                let (base_url, eff_cfg) = resolve_thread_cleanup_config(
                    tid,
                    None,
                    None,
                    None,
                    &cfg_for_image,
                    pool_for_image.as_deref(),
                );
                unregister_thread(tid);
                let _ = delete_muse_thread(&base_url, tid, &eff_cfg);
            }
        })
        .unwrap_or(0);

    let jobs_cleaned = video_jobs_cleaned + image_jobs_cleaned;

    let logs_cleaned = crate::runtime::logger::cleanup_expired_logs_default().unwrap_or(0);
    let total_threads_cleaned = threads_cleaned + remote_purged;
    update_cleanup_stats(total_threads_cleaned, jobs_cleaned);
    if total_threads_cleaned > 0 || jobs_cleaned > 0 || logs_cleaned > 0 {
        crate::runtime::logger::log_message(
            "INFO",
            "museai:cleanup",
            &format!(
                "cycle purged {total_threads_cleaned} threads ({remote_purged} remote CVM, {threads_cleaned} local tracked), {jobs_cleaned} expired jobs, and {logs_cleaned} expired log files (TTL: {ttl_secs}s)"
            ),
        );
    }

    (total_threads_cleaned, jobs_cleaned)
}

pub fn start_cleanup_worker() {
    start_cleanup_worker_with_interval(Duration::from_secs(300));
}

pub fn start_cleanup_worker_with_interval(interval: Duration) {
    start_cleanup_worker_with_store_and_interval(None, interval);
}

pub fn start_cleanup_worker_with_store(store: crate::config::ConfigStore) {
    let initial_interval = {
        let cfg = store.snapshot();
        Duration::from_secs(cfg.museai_cleanup_interval_secs.max(10))
    };
    start_cleanup_worker_with_store_and_interval(Some(store), initial_interval);
}

pub fn start_cleanup_worker_with_store_and_interval(
    store: Option<crate::config::ConfigStore>,
    interval: Duration,
) {
    if WORKER_SPAWNED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    crate::runtime::logger::log_message(
        "INFO",
        "museai:cleanup",
        &format!(
            "background cleanup daemon worker started (interval: {:?})",
            interval
        ),
    );
    thread::spawn(move || {
        let run_cycle = |store_ref: &Option<crate::config::ConfigStore>| {
            if let Some(store) = store_ref {
                let cfg = store.snapshot();
                if cfg.museai_auto_cleanup_threads && cfg.museai_thread_retention_secs > 0 {
                    cleanup_cycle_with_config(cfg.museai_thread_retention_secs, &cfg);
                }
            } else {
                cleanup_cycle_once();
            }
        };

        run_cycle(&store);
        loop {
            let sleep_interval = if let Some(ref s) = store {
                let cfg = s.snapshot();
                Duration::from_secs(cfg.museai_cleanup_interval_secs.max(10))
            } else {
                interval
            };
            thread::sleep(sleep_interval);
            run_cycle(&store);
        }
    });
}
