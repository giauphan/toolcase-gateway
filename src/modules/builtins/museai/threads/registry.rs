use crate::config::Config;
use crate::providers::museai::accounts::MuseAccountPool;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

fn global_cleanup_pool() -> &'static RwLock<Weak<MuseAccountPool>> {
    static POOL: OnceLock<RwLock<Weak<MuseAccountPool>>> = OnceLock::new();
    POOL.get_or_init(|| RwLock::new(Weak::new()))
}

/// Registers the active `MuseAccountPool` so background and post-restart thread cleanup
/// can hydrate per-account cookies, tokens, and proxy settings for persisted thread records.
pub fn register_cleanup_account_pool(pool: &Arc<MuseAccountPool>) {
    if let Ok(mut guard) = global_cleanup_pool().write() {
        *guard = Arc::downgrade(pool);
    }
}

pub fn active_cleanup_account_pool() -> Option<Arc<MuseAccountPool>> {
    global_cleanup_pool().read().ok().and_then(|w| w.upgrade())
}

fn config_has_muse_credentials(cfg: &Config) -> bool {
    !cfg.museai_cookie.trim().is_empty()
        || !cfg.museai_access_token.trim().is_empty()
        || !cfg.museai_notary_token.trim().is_empty()
}

/// Resolves `(base_url, effective_config)` for deleting `thread_id`, hydrating credentials
/// and `museai_proxy_url` from the owning pooled account even after a process restart.
pub fn resolve_thread_cleanup_config(
    thread_id: &str,
    tracked_base_url: Option<&str>,
    tracked_cfg: Option<&Config>,
    account_id: Option<&str>,
    fallback_cfg: &Config,
    pool: Option<&MuseAccountPool>,
) -> (String, Config) {
    let global_pool = active_cleanup_account_pool();
    let effective_pool = pool.or(global_pool.as_deref());

    let resolved_acc_id = account_id
        .map(str::to_string)
        .or_else(|| lookup_thread_account(thread_id));

    let mut cfg = if let (Some(p), Some(ref acc_id)) = (effective_pool, resolved_acc_id) {
        p.effective_config_for_account(acc_id, fallback_cfg)
            .unwrap_or_else(|| tracked_cfg.cloned().unwrap_or_else(|| fallback_cfg.clone()))
    } else if let Some(tc) = tracked_cfg.filter(|c| config_has_muse_credentials(c)) {
        let mut merged = tc.clone();
        if merged.museai_proxy_url.trim().is_empty()
            && !fallback_cfg.museai_proxy_url.trim().is_empty()
        {
            merged.museai_proxy_url = fallback_cfg.museai_proxy_url.clone();
        }
        merged
    } else if config_has_muse_credentials(fallback_cfg) {
        fallback_cfg.clone()
    } else if let Some(p) = effective_pool {
        p.enabled_account_configs(fallback_cfg)
            .into_iter()
            .next()
            .map(|(_, c)| c)
            .unwrap_or_else(|| fallback_cfg.clone())
    } else {
        tracked_cfg.cloned().unwrap_or_else(|| fallback_cfg.clone())
    };

    if let Some(tc) = tracked_cfg {
        if tc.museai_thread_retention_secs > 0 {
            cfg.museai_thread_retention_secs = tc.museai_thread_retention_secs;
        }
    }

    let base_url = tracked_base_url
        .filter(|u| !u.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if cfg.museai_base_url.trim().is_empty() {
                "https://muse.ai".to_string()
            } else {
                cfg.museai_base_url.clone()
            }
        });
    (base_url, cfg)
}

fn debug_log(msg: &str) {
    if std::env::var("MUSEAI_DEBUG").is_ok() {
        crate::runtime::logger::log_message("DEBUG", "museai_threads", msg);
    }
}

pub struct TrackedThread {
    pub id: String,
    pub created_at: u64,
    pub base_url: String,
    pub config: Config,
    pub account_id: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PersistedThreadRecord {
    pub id: String,
    pub created_at: u64,
    pub base_url: String,
    #[serde(default)]
    pub retention_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

pub fn thread_state_dir() -> PathBuf {
    std::env::var("GW_STATE_DIR")
        .map(|s| PathBuf::from(s).join("threads"))
        .unwrap_or_else(|_| PathBuf::from(".gw_state").join("threads"))
}

pub fn sanitize_thread_filename(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn save_thread_to_disk(thread: &TrackedThread) {
    let dir = thread_state_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        debug_log(&format!("Failed to create thread state directory: {e}"));
        return;
    }
    let filename = format!("thread-{}.json", sanitize_thread_filename(&thread.id));
    let path = dir.join(filename);
    let record = PersistedThreadRecord {
        id: thread.id.clone(),
        created_at: thread.created_at,
        base_url: thread.base_url.clone(),
        retention_secs: thread.config.museai_thread_retention_secs,
        account_id: thread.account_id.clone(),
    };
    if let Ok(bytes) = serde_json::to_vec(&record) {
        let _ = std::fs::write(path, bytes);
    }
}

pub fn remove_thread_from_disk(id: &str) {
    let dir = thread_state_dir();
    let filename = format!("thread-{}.json", sanitize_thread_filename(id));
    let path = dir.join(filename);
    let _ = std::fs::remove_file(path);
}

pub fn sync_threads_from_disk() {
    let dir = thread_state_dir();
    if !dir.exists() {
        return;
    }
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    let mut loaded = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(std::ffi::OsStr::to_str) != Some("json") {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(record) = serde_json::from_slice::<PersistedThreadRecord>(&bytes) {
                let config = Config {
                    museai_thread_retention_secs: record.retention_secs,
                    ..Default::default()
                };
                loaded.push(TrackedThread {
                    id: record.id,
                    created_at: record.created_at,
                    base_url: record.base_url,
                    config,
                    account_id: record.account_id,
                });
            }
        }
    }
    if let Ok(mut threads) = tracked_threads().lock() {
        for item in loaded {
            if !threads.iter().any(|t| t.id == item.id) {
                threads.push(item);
            }
        }
    }
}

pub fn clear_in_memory_tracked_threads() {
    if let Ok(mut threads) = tracked_threads().lock() {
        threads.clear();
    }
}

pub fn unregister_thread(thread_id: &str) {
    remove_thread_from_disk(thread_id);
    if let Ok(mut threads) = tracked_threads().lock() {
        threads.retain(|t| t.id != thread_id);
    }
}

pub fn tracked_threads() -> &'static Mutex<Vec<TrackedThread>> {
    static TRACKED_THREADS: OnceLock<Mutex<Vec<TrackedThread>>> = OnceLock::new();
    TRACKED_THREADS.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn register_thread(thread_id: String, base_url: String, config: Config) {
    register_thread_with_account(thread_id, base_url, config, None);
}

pub fn register_thread_with_account(
    thread_id: String,
    base_url: String,
    config: Config,
    account_id: Option<String>,
) {
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let thread = TrackedThread {
        id: thread_id,
        created_at,
        base_url,
        config,
        account_id,
    };
    save_thread_to_disk(&thread);
    if let Ok(mut threads) = tracked_threads().lock() {
        threads.retain(|t| t.id != thread.id);
        threads.push(thread);
    }
}

/// Looks up the Muse account ID associated with a thread ID (for CVM affinity).
pub fn lookup_thread_account(thread_id: &str) -> Option<String> {
    if thread_id.trim().is_empty() {
        return None;
    }
    if let Ok(threads) = tracked_threads().lock() {
        if let Some(found) = threads.iter().find(|t| t.id == thread_id) {
            if found.account_id.is_some() {
                return found.account_id.clone();
            }
        }
    }
    let dir = thread_state_dir();
    let filename = format!("thread-{}.json", sanitize_thread_filename(thread_id));
    let path = dir.join(filename);
    let bytes = std::fs::read(path).ok()?;
    let record = serde_json::from_slice::<PersistedThreadRecord>(&bytes).ok()?;
    (record.id == thread_id)
        .then_some(record.account_id)
        .flatten()
}

/// Returns the strict allowlist of CVM thread/session IDs explicitly created and tracked
/// by this gateway (in-memory/disk tracked threads + persisted video/image job records).
/// Remote CVM cleanup MUST never delete any session absent from this set.
pub fn gateway_owned_thread_ids() -> HashSet<String> {
    sync_threads_from_disk();
    let mut owned = HashSet::new();
    if let Ok(threads) = tracked_threads().lock() {
        for t in threads.iter() {
            let tid = t.id.trim();
            if !tid.is_empty() {
                owned.insert(tid.to_string());
            }
        }
    }
    if let Ok(vjobs) = super::super::lifecycle::list_video_jobs() {
        for job in vjobs {
            if let Some(tid) = job
                .thread_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                owned.insert(tid.to_string());
            }
        }
    }
    if let Ok(ijobs) = super::super::image::lifecycle::list_image_jobs() {
        for job in ijobs {
            if let Some(tid) = job
                .thread_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                owned.insert(tid.to_string());
            }
            if let Some(tid) = job
                .requested_thread_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                owned.insert(tid.to_string());
            }
        }
    }
    owned
}

/// Returns `(owned_account_ids, has_unscoped_threads)` across all gateway-owned threads
/// so multi-account cleanup cycles only dial CVM WebSockets on accounts that actually own
/// tracked gateway threads.
pub fn gateway_owned_account_ids() -> (HashSet<String>, bool) {
    sync_threads_from_disk();
    let mut accounts = HashSet::new();
    let mut scoped_tids = HashSet::new();
    let mut has_unscoped = false;

    if let Ok(threads) = tracked_threads().lock() {
        for t in threads.iter() {
            let tid = t.id.trim();
            if tid.is_empty() {
                continue;
            }
            if let Some(acc) = t
                .account_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                accounts.insert(acc.to_string());
                scoped_tids.insert(tid.to_string());
            } else {
                has_unscoped = true;
            }
        }
    }

    let mut check_job_tid = |raw_tid: Option<&str>| {
        let Some(tid) = raw_tid.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        if scoped_tids.contains(tid) {
            return;
        }
        if let Some(acc) = lookup_thread_account(tid)
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        {
            accounts.insert(acc);
            scoped_tids.insert(tid.to_string());
        } else {
            has_unscoped = true;
        }
    };

    if let Ok(vjobs) = super::super::lifecycle::list_video_jobs() {
        for job in vjobs {
            check_job_tid(job.thread_id.as_deref());
        }
    }
    if let Ok(ijobs) = super::super::image::lifecycle::list_image_jobs() {
        for job in ijobs {
            check_job_tid(job.thread_id.as_deref());
            check_job_tid(job.requested_thread_id.as_deref());
        }
    }

    (accounts, has_unscoped)
}
