//! Video job persistence, revision history, and lifecycle retention management.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const JOB_LOCK_STRIPES: usize = 64;
const INFLIGHT_ACTIVITY_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const MIN_ACTIVITY_TOUCH_DELTA_SECS: u64 = 5;

pub fn job_update_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn active_inflight_video_jobs() -> &'static Mutex<HashSet<String>> {
    static ACTIVE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

/// RAII registration guard keeping an enqueued/running video job marked active in this process
/// so `GET /muse-ai/v1/videos/{id}` and retention sweeps never prematurely mark a live render stale.
pub struct ActiveVideoJobGuard {
    job_id: Option<String>,
}

impl ActiveVideoJobGuard {
    pub fn disarm(&mut self) {
        if let Some(jid) = self.job_id.take() {
            active_inflight_video_jobs()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&jid);
        }
    }
}

impl Drop for ActiveVideoJobGuard {
    fn drop(&mut self) {
        self.disarm();
    }
}

pub fn register_active_video_job(job_id: &str) -> ActiveVideoJobGuard {
    let clean = job_id.trim();
    if clean.is_empty() {
        return ActiveVideoJobGuard { job_id: None };
    }
    active_inflight_video_jobs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(clean.to_string());
    ActiveVideoJobGuard {
        job_id: Some(clean.to_string()),
    }
}

pub fn is_video_job_active_in_process(job_id: &str) -> bool {
    active_inflight_video_jobs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(job_id.trim())
}

/// Resolves a multi-scene (`<parent>-s<N>`) or Video 2 continuation (`<parent>-v2cont-<N>`)
/// clip identifier back to its parent video job ID when present.
pub fn resolve_parent_video_job_id(job_or_clip_id: &str) -> &str {
    let trimmed = job_or_clip_id.trim();
    if let Some((parent, rest)) = trimmed.rsplit_once("-v2cont-") {
        if !parent.is_empty() && !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return parent;
        }
    }
    if let Some((parent, rest)) = trimmed.rsplit_once("-s") {
        if !parent.is_empty() && !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return parent;
        }
    }
    trimmed
}

/// Refreshes `last_activity_at` and `last_checked_at` on an in-flight video job record.
pub fn touch_inflight_video_job_activity(job_or_clip_id: &str) {
    let parent_id = resolve_parent_video_job_id(job_or_clip_id);
    if !is_valid_job_id(parent_id) {
        return;
    }
    let _guard = lock_video_job_stripe(parent_id);
    let Ok(mut record) = load_video_job_unlocked(parent_id) else {
        return;
    };
    if !matches!(
        record.status.as_str(),
        "submitting"
            | "queued"
            | "processing"
            | "running"
            | "in_progress"
            | "generating"
            | "validating"
    ) {
        return;
    }
    let now = now_secs();
    if now.saturating_sub(record.last_activity_at) < MIN_ACTIVITY_TOUCH_DELTA_SECS {
        return;
    }
    record.last_activity_at = now;
    record.last_checked_at = Some(now);
    let _ = save_video_job(&record);
}

/// Scoped 15-second background heartbeat refreshing `last_activity_at` while a worker executes.
pub struct VideoJobActivityHeartbeat {
    signal: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for VideoJobActivityHeartbeat {
    fn drop(&mut self) {
        {
            let mut stopped = self
                .signal
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *stopped = true;
            self.signal.1.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub fn start_video_job_activity_heartbeat(job_id: &str) -> VideoJobActivityHeartbeat {
    let signal = Arc::new((Mutex::new(false), Condvar::new()));
    let clean = resolve_parent_video_job_id(job_id).to_string();
    if clean.is_empty() {
        return VideoJobActivityHeartbeat {
            signal,
            handle: None,
        };
    }
    let sig_clone = Arc::clone(&signal);
    let handle = std::thread::Builder::new()
        .name("muse-vid-hb".to_string())
        .spawn(move || {
            let mut guard = sig_clone
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*guard {
                let (next_guard, _) = sig_clone
                    .1
                    .wait_timeout(guard, INFLIGHT_ACTIVITY_HEARTBEAT_INTERVAL)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard = next_guard;
                if *guard {
                    break;
                }
                drop(guard);
                touch_inflight_video_job_activity(&clean);
                guard = sig_clone
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        })
        .ok();
    VideoJobActivityHeartbeat { signal, handle }
}

fn job_stripe_index(job_id: &str) -> usize {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in job_id.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    usize::try_from(hash & ((JOB_LOCK_STRIPES - 1) as u64)).unwrap_or(0)
}

pub fn job_stripe_lock(job_id: &str) -> &'static Mutex<()> {
    static STRIPES: OnceLock<[Mutex<()>; JOB_LOCK_STRIPES]> = OnceLock::new();
    let stripes = STRIPES.get_or_init(|| std::array::from_fn(|_| Mutex::new(())));
    &stripes[job_stripe_index(job_id)]
}

pub fn lock_video_job_stripe(job_id: &str) -> std::sync::MutexGuard<'static, ()> {
    job_stripe_lock(job_id)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn video_submission_index() -> &'static crate::providers::museai::media::SubmissionKeyIndex {
    static INDEX: OnceLock<crate::providers::museai::media::SubmissionKeyIndex> = OnceLock::new();
    INDEX.get_or_init(crate::providers::museai::media::SubmissionKeyIndex::new)
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct VideoRevision {
    pub revision_id: String,
    pub prompt: String,
    pub created_at: u64,
    pub video_url: String,
    pub status: String,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct VideoJobRecord {
    pub job_id: String,
    pub owner_id: String,
    pub model: String,
    pub requested_model: String,
    #[serde(default)]
    pub prompt: String,
    pub aspect_ratio: String,
    pub duration: u64,
    pub thread_id: Option<String>,
    pub created_at: u64,
    pub last_activity_at: u64,
    pub pinned: bool,
    pub status: String,
    pub media_validated: bool,
    pub output_verified: bool,
    pub video_url: String,
    pub revisions: Vec<VideoRevision>,
    #[serde(default)]
    pub approval_status: Option<String>,
    #[serde(default)]
    pub approval_id: Option<String>,
    #[serde(default)]
    pub submission_key: Option<String>,
    #[serde(default)]
    pub last_checked_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachment_urls: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
}

pub fn state_dir() -> PathBuf {
    std::env::var("GW_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(".gw_state"))
}

pub fn ensure_state_dir() -> io::Result<PathBuf> {
    let dir = state_dir().join("video_jobs");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub fn is_valid_job_id(job_id: &str) -> bool {
    !job_id.is_empty()
        && job_id.len() <= 128
        && job_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn job_file_path(job_id: &str) -> io::Result<PathBuf> {
    let dir = ensure_state_dir()?;
    if !is_valid_job_id(job_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid job id",
        ));
    }
    Ok(dir.join(format!("{job_id}.json")))
}

pub fn save_video_job(record: &VideoJobRecord) -> io::Result<()> {
    let path = job_file_path(&record.job_id)?;
    let temp_path = path.with_extension("tmp");
    let json = serde_json::to_string_pretty(record)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    fs::write(&temp_path, json)?;
    fs::rename(temp_path, &path)?;
    if let Some(dir) = path.parent() {
        let priority = crate::providers::museai::media::submission_status_priority(&record.status);
        video_submission_index().insert_with_priority(
            dir,
            record.submission_key.as_deref(),
            &record.job_id,
            priority,
        );
    }
    Ok(())
}

pub fn update_video_job_with_error(
    job_id: &str,
    status: &str,
    approval_status: Option<&str>,
    thread_id: Option<&str>,
    error: Option<&str>,
) -> io::Result<()> {
    let _guard = lock_video_job_stripe(job_id);
    let mut record = load_video_job_unlocked(job_id)?;
    record.status = status.to_string();
    record.approval_status = approval_status.map(str::to_string);
    if let Some(tid) = thread_id {
        record.thread_id = Some(tid.to_string());
    }
    if let Some(err) = error {
        record.error = Some(err.to_string());
    }
    record.last_activity_at = now_secs();
    record.last_checked_at = Some(record.last_activity_at);
    save_video_job(&record)
}

pub fn update_video_job(
    job_id: &str,
    status: &str,
    approval_status: Option<&str>,
    thread_id: Option<&str>,
) -> io::Result<()> {
    update_video_job_with_error(job_id, status, approval_status, thread_id, None)
}

pub const STALE_SUBMITTING_SECS: u64 = 300;

pub fn is_submitting_stale(record: &VideoJobRecord, now: u64) -> bool {
    if !matches!(
        record.status.as_str(),
        "submitting" | "processing" | "generating" | "queued"
    ) {
        return false;
    }
    if is_video_job_active_in_process(&record.job_id) {
        return false;
    }
    let ref_time = record
        .last_activity_at
        .max(record.last_checked_at.unwrap_or(record.created_at));
    if ref_time == 0 {
        return false;
    }
    now.saturating_sub(ref_time) >= STALE_SUBMITTING_SECS
}

pub fn recover_stale_submitting_job(record: &mut VideoJobRecord, now: u64) -> bool {
    if is_submitting_stale(record, now) {
        record.status = "submission_unknown".to_string();
        record.last_activity_at = now;
        record.last_checked_at = Some(now);
        true
    } else {
        false
    }
}

pub(crate) fn load_video_job_unlocked(job_id: &str) -> io::Result<VideoJobRecord> {
    let path = job_file_path(job_id)?;
    let data = fs::read_to_string(&path).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => io::Error::new(io::ErrorKind::NotFound, "video job not found"),
        _ => e,
    })?;
    serde_json::from_str(&data).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn load_video_job(job_id: &str) -> io::Result<VideoJobRecord> {
    let record = load_video_job_unlocked(job_id)?;
    let now = now_secs();
    if !is_submitting_stale(&record, now) {
        return Ok(record);
    }
    let _guard = lock_video_job_stripe(job_id);
    let mut locked_record = load_video_job_unlocked(job_id)?;
    let locked_now = now_secs();
    if recover_stale_submitting_job(&mut locked_record, locked_now) {
        let _ = save_video_job(&locked_record);
    }
    Ok(locked_record)
}

pub fn list_video_jobs() -> io::Result<Vec<VideoJobRecord>> {
    scan_video_jobs()
}

fn scan_video_jobs() -> io::Result<Vec<VideoJobRecord>> {
    let dir = ensure_state_dir()?;
    let mut jobs = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().and_then(std::ffi::OsStr::to_str) == Some("json") {
            match fs::read_to_string(&path).and_then(|data| {
                serde_json::from_str::<VideoJobRecord>(&data).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "Invalid video job record")
                })
            }) {
                Ok(record) => jobs.push(record),
                Err(_) => eprintln!("[museai_lifecycle] Skipping unreadable video job record"),
            }
        }
    }
    Ok(jobs)
}

fn seed_video_submission_keys_checked(
    dir: &Path,
) -> io::Result<crate::providers::museai::media::ScanSeedResult> {
    crate::providers::museai::media::scan_dir_submission_keys_checked(dir, |content| {
        let job = serde_json::from_str::<VideoJobRecord>(content).map_err(|_| ())?;
        let priority = crate::providers::museai::media::submission_status_priority(&job.status);
        Ok(Some((job.submission_key, job.job_id, priority)))
    })
}

pub fn reserve_video_job(record: &VideoJobRecord) -> io::Result<Option<VideoJobRecord>> {
    let _guard = job_update_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    if let Some(submission_key) =
        crate::providers::museai::media::normalize_submission_key(record.submission_key.as_deref())
    {
        let dir = ensure_state_dir()?;
        let mut seen_stale = HashSet::new();
        let mut deferred_read_err: Option<io::Error> = None;
        while let Some(existing_id) = video_submission_index().lookup_or_seed_excluding(
            &dir,
            submission_key,
            &seen_stale,
            seed_video_submission_keys_checked,
        )? {
            let path = job_file_path(&existing_id)?;
            let raw_existing = match fs::read_to_string(&path) {
                Ok(data) => match serde_json::from_str::<VideoJobRecord>(&data) {
                    Ok(existing) => Some(existing),
                    Err(err) => {
                        debug_log_lifecycle(&format!(
                            "Ignoring undecodable indexed video job {}: {err}",
                            existing_id
                        ));
                        None
                    }
                },
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                    debug_log_lifecycle(&format!(
                        "Ignoring non-UTF-8 indexed video job {}: {err}",
                        existing_id
                    ));
                    None
                }
                Err(err) => {
                    debug_log_lifecycle(&format!(
                        "Skipping transiently unreadable indexed video job {}: {err}",
                        existing_id
                    ));
                    if deferred_read_err.is_none() {
                        deferred_read_err = Some(err);
                    }
                    if !seen_stale.insert(existing_id) {
                        break;
                    }
                    continue;
                }
            };
            if let Some(existing) = raw_existing {
                if crate::providers::museai::media::normalize_submission_key(
                    existing.submission_key.as_deref(),
                ) == Some(submission_key)
                {
                    if existing.status != "failed" {
                        return Ok(Some(existing));
                    }
                    let _stripe_guard = job_stripe_lock(&existing.job_id)
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Ok(reloaded_data) = fs::read_to_string(&path) {
                        if let Ok(reloaded) = serde_json::from_str::<VideoJobRecord>(&reloaded_data)
                        {
                            if crate::providers::museai::media::normalize_submission_key(
                                reloaded.submission_key.as_deref(),
                            ) == Some(submission_key)
                                && reloaded.status != "failed"
                            {
                                return Ok(Some(reloaded));
                            }
                        }
                    }
                    if let Err(err) = fs::remove_file(&path) {
                        if err.kind() != io::ErrorKind::NotFound {
                            debug_log_lifecycle(&format!(
                                "Failed to remove failed video job {}: {err}",
                                existing.job_id
                            ));
                        }
                    }
                }
            }
            video_submission_index().remove_if_job_id(&dir, Some(submission_key), &existing_id);
            if !seen_stale.insert(existing_id) {
                break;
            }
        }
        if let Some(err) = deferred_read_err {
            return Err(err);
        }
    }

    if job_file_path(&record.job_id)?.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "video job id already exists",
        ));
    }
    save_video_job(record)?;
    Ok(None)
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn debug_log_lifecycle(msg: &str) {
    if std::env::var("MUSEAI_DEBUG").is_ok() {
        crate::runtime::logger::log_message("DEBUG", "museai_lifecycle", msg);
    }
}

pub fn evaluate_job_retention(record: &VideoJobRecord, now: u64, ttl_secs: u64) -> bool {
    if record.pinned || is_video_job_active_in_process(&record.job_id) {
        return false;
    }
    match record.status.as_str() {
        "queued" | "submitting" | "processing" | "running" | "in_progress" | "generating"
        | "validating" | "approval_pending" | "approval_required" => return false,
        _ => {}
    }
    let age = now.saturating_sub(record.last_activity_at);
    age >= ttl_secs
}

fn remove_image_media_by_id(image_id: &str) {
    while let Some((frame_path, _)) = crate::providers::museai::image::find_image_media(image_id) {
        if fs::remove_file(frame_path).is_err() {
            break;
        }
    }
}

fn sweep_multiscene_clip_prefix(job_id: &str) {
    let clip_prefix = format!("{job_id}-s");
    let vdir = crate::providers::museai::video::media_dir();
    let Ok(entries) = fs::read_dir(&vdir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Some(stem) = p.file_stem().and_then(std::ffi::OsStr::to_str) else {
            continue;
        };
        let Some(rest) = stem.strip_prefix(&clip_prefix) else {
            continue;
        };
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            let _ = fs::remove_file(&p);
            remove_image_media_by_id(&format!("img-cont-{stem}"));
        }
    }
}

fn cleanup_multiscene_artifacts(job_id: &str) {
    if let Some(manifest) = crate::providers::museai::video::load_scene_manifest(job_id) {
        for scene in &manifest.scenes {
            if let Ok(clip_path) =
                crate::providers::museai::video::checked_video_media_path(&scene.clip_job_id)
            {
                let _ = fs::remove_file(clip_path);
            }
            remove_image_media_by_id(&format!("img-cont-{}", scene.clip_job_id));
            if let Some(fid) = scene.continuity_frame_id.as_deref() {
                remove_image_media_by_id(fid);
            }
        }
    }
    if let Ok(manifest_path) = crate::providers::museai::video::scene_manifest_path(job_id) {
        let _ = fs::remove_file(&manifest_path);
        let _ = fs::remove_file(manifest_path.with_extension("scenes.tmp"));
        let _ = fs::remove_file(manifest_path.with_extension("scenes.json"));
    }
    sweep_multiscene_clip_prefix(job_id);
}

pub fn cleanup_expired_video_jobs(ttl_secs: u64) -> io::Result<usize> {
    cleanup_expired_video_jobs_with_callback(ttl_secs, |_| {})
}

pub fn cleanup_expired_video_jobs_with_callback<F>(
    ttl_secs: u64,
    mut on_delete: F,
) -> io::Result<usize>
where
    F: FnMut(&VideoJobRecord),
{
    let jobs = list_video_jobs()?;
    let now = now_secs();
    let mut cleaned = 0;
    for mut job in jobs {
        let _ = recover_stale_submitting_job(&mut job, now);
        if !evaluate_job_retention(&job, now, ttl_secs) {
            continue;
        }
        let path = job_file_path(&job.job_id)?;
        let removed_job = {
            let _guard = job_stripe_lock(&job.job_id)
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Ok(data) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(mut current) = serde_json::from_str::<VideoJobRecord>(&data) else {
                continue;
            };
            let current_now = now_secs();
            let _ = recover_stale_submitting_job(&mut current, current_now);
            if !evaluate_job_retention(&current, current_now, ttl_secs) {
                continue;
            }
            let media_path = crate::providers::museai::video::video_media_path(&current.job_id);
            let thumb_path = media_path.with_extension("thumb.jpg");
            let vmeta_path = media_path.with_extension("vmeta.json");
            if media_path.is_file() {
                let _ = fs::remove_file(media_path);
            }
            if thumb_path.is_file() {
                let _ = fs::remove_file(thumb_path);
            }
            if vmeta_path.is_file() {
                let _ = fs::remove_file(vmeta_path);
            }
            cleanup_multiscene_artifacts(&current.job_id);
            if fs::remove_file(&path).is_ok() {
                if let Some(dir) = path.parent() {
                    video_submission_index().remove_if_job_id(
                        dir,
                        current.submission_key.as_deref(),
                        &current.job_id,
                    );
                }
                Some(current)
            } else {
                None
            }
        };
        if let Some(removed) = removed_job {
            on_delete(&removed);
            cleaned += 1;
            debug_log_lifecycle(&format!("Cleaned up expired video job: {}", removed.job_id));
        }
    }
    Ok(cleaned)
}

pub fn append_job_revision(
    job_id: &str,
    new_prompt: &str,
    video_url: &str,
    status: &str,
) -> io::Result<VideoJobRecord> {
    let _guard = lock_video_job_stripe(job_id);

    let mut record = load_video_job_unlocked(job_id)?;
    let now = now_secs();
    let rev_count = record.revisions.len() + 1;
    let revision = VideoRevision {
        revision_id: format!("rev-{rev_count}"),
        prompt: new_prompt.to_string(),
        created_at: now,
        video_url: video_url.to_string(),
        status: status.to_string(),
    };
    record.revisions.push(revision);
    record.last_activity_at = now;
    record.prompt = new_prompt.to_string();
    record.video_url = video_url.to_string();
    record.status = status.to_string();
    save_video_job(&record)?;
    Ok(record)
}

pub fn update_job_prompt(job_id: &str, prompt: &str) -> io::Result<VideoJobRecord> {
    let _guard = lock_video_job_stripe(job_id);

    let mut record = load_video_job_unlocked(job_id)?;
    let now = now_secs();
    let _ = recover_stale_submitting_job(&mut record, now);
    record.prompt = prompt.to_string();
    record.last_activity_at = now;
    save_video_job(&record)?;
    Ok(record)
}
