//! Muse image generation job persistence and state tracking.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const IMAGE_LOCK_STRIPES: usize = 64;
const INFLIGHT_IMAGE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const MIN_IMAGE_TOUCH_DELTA_SECS: u64 = 5;

pub fn image_job_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn active_inflight_image_jobs() -> &'static Mutex<HashSet<String>> {
    static ACTIVE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

/// RAII guard keeping an enqueued/running image job registered in-process so polling and
/// retention sweeps never mark a live worker render as `submission_unknown`.
pub struct ActiveImageJobGuard {
    job_id: Option<String>,
}

impl ActiveImageJobGuard {
    pub fn disarm(&mut self) {
        if let Some(jid) = self.job_id.take() {
            active_inflight_image_jobs()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&jid);
        }
    }
}

impl Drop for ActiveImageJobGuard {
    fn drop(&mut self) {
        self.disarm();
    }
}

pub fn register_active_image_job(job_id: &str) -> ActiveImageJobGuard {
    let clean = job_id.trim();
    if clean.is_empty() {
        return ActiveImageJobGuard { job_id: None };
    }
    active_inflight_image_jobs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(clean.to_string());
    ActiveImageJobGuard {
        job_id: Some(clean.to_string()),
    }
}

pub fn is_image_job_active_in_process(job_id: &str) -> bool {
    active_inflight_image_jobs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(job_id.trim())
}

pub fn touch_inflight_image_job_activity(job_id: &str) {
    let clean = job_id.trim();
    if !is_valid_job_id(clean) {
        return;
    }
    let _guard = lock_image_job_stripe(clean);
    let Ok(mut record) = load_image_job_unlocked(clean) else {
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
    if now.saturating_sub(record.last_activity_at) < MIN_IMAGE_TOUCH_DELTA_SECS {
        return;
    }
    record.last_activity_at = now;
    let _ = save_image_job(&record);
}

pub struct ImageJobActivityHeartbeat {
    signal: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ImageJobActivityHeartbeat {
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

pub fn start_image_job_activity_heartbeat(job_id: &str) -> ImageJobActivityHeartbeat {
    let signal = Arc::new((Mutex::new(false), Condvar::new()));
    let clean = job_id.trim().to_string();
    if clean.is_empty() {
        return ImageJobActivityHeartbeat {
            signal,
            handle: None,
        };
    }
    let sig_clone = Arc::clone(&signal);
    let handle = std::thread::Builder::new()
        .name("muse-img-hb".to_string())
        .spawn(move || {
            let mut guard = sig_clone
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*guard {
                let (next_guard, _) = sig_clone
                    .1
                    .wait_timeout(guard, INFLIGHT_IMAGE_HEARTBEAT_INTERVAL)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard = next_guard;
                if *guard {
                    break;
                }
                drop(guard);
                touch_inflight_image_job_activity(&clean);
                guard = sig_clone
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        })
        .ok();
    ImageJobActivityHeartbeat { signal, handle }
}

fn image_stripe_index(job_id: &str) -> usize {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in job_id.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    usize::try_from(hash & ((IMAGE_LOCK_STRIPES - 1) as u64)).unwrap_or(0)
}

pub fn image_job_stripe_lock(job_id: &str) -> &'static Mutex<()> {
    static STRIPES: OnceLock<[Mutex<()>; IMAGE_LOCK_STRIPES]> = OnceLock::new();
    let stripes = STRIPES.get_or_init(|| std::array::from_fn(|_| Mutex::new(())));
    &stripes[image_stripe_index(job_id)]
}

pub fn lock_image_job_stripe(job_id: &str) -> std::sync::MutexGuard<'static, ()> {
    image_job_stripe_lock(job_id)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn abandoned_image_reservations() -> &'static Mutex<HashSet<String>> {
    static ABANDONED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    ABANDONED.get_or_init(|| Mutex::new(HashSet::new()))
}

fn image_submission_index() -> &'static crate::providers::museai::media::SubmissionKeyIndex {
    static INDEX: OnceLock<crate::providers::museai::media::SubmissionKeyIndex> = OnceLock::new();
    INDEX.get_or_init(crate::providers::museai::media::SubmissionKeyIndex::new)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ImageJobRecord {
    pub job_id: String,
    pub owner_id: String,
    pub model: String,
    pub requested_model: String,
    #[serde(default)]
    pub prompt: String,
    pub aspect_ratio: String,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub requested_thread_id: Option<String>,
    pub created_at: u64,
    pub last_activity_at: u64,
    pub status: String,
    pub media_validated: bool,
    pub output_verified: bool,
    #[serde(default)]
    pub image_url: String,
    #[serde(default)]
    pub submission_key: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

pub fn state_dir() -> PathBuf {
    std::env::var("GW_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(".gw_state"))
}

pub fn is_valid_job_id(job_id: &str) -> bool {
    !job_id.is_empty()
        && job_id.len() <= 128
        && job_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn ensure_image_state_dir() -> io::Result<PathBuf> {
    let dir = state_dir().join("image_jobs");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub fn image_job_file_path(job_id: &str) -> io::Result<PathBuf> {
    let dir = ensure_image_state_dir()?;
    if !is_valid_job_id(job_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid job id",
        ));
    }
    Ok(dir.join(format!("{job_id}.json")))
}

pub fn save_image_job(record: &ImageJobRecord) -> io::Result<()> {
    let path = image_job_file_path(&record.job_id)?;
    let temp_path = path.with_extension("tmp");
    let json = serde_json::to_string_pretty(record)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    fs::write(&temp_path, json)?;
    fs::rename(temp_path, &path)?;
    if let Some(dir) = path.parent() {
        let priority = crate::providers::museai::media::submission_status_priority(&record.status);
        image_submission_index().insert_with_priority(
            dir,
            record.submission_key.as_deref(),
            &record.job_id,
            priority,
        );
    }
    Ok(())
}

pub const STALE_IMAGE_SUBMITTING_SECS: u64 = 300;

pub fn is_image_submitting_stale(record: &ImageJobRecord, now: u64) -> bool {
    if !matches!(
        record.status.as_str(),
        "submitting" | "processing" | "generating" | "queued"
    ) {
        return false;
    }
    if is_image_job_active_in_process(&record.job_id) {
        return false;
    }
    let ref_time = if record.last_activity_at > 0 {
        record.last_activity_at
    } else {
        record.created_at
    };
    ref_time > 0 && now.saturating_sub(ref_time) >= STALE_IMAGE_SUBMITTING_SECS
}

pub fn recover_stale_submitting_image_job(record: &mut ImageJobRecord, now: u64) -> bool {
    if is_image_submitting_stale(record, now) {
        record.status = "submission_unknown".to_string();
        record.last_activity_at = now;
        true
    } else {
        false
    }
}

pub(crate) fn load_image_job_unlocked(job_id: &str) -> io::Result<ImageJobRecord> {
    let path = image_job_file_path(job_id)?;
    let data = fs::read_to_string(&path).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => io::Error::new(io::ErrorKind::NotFound, "image job not found"),
        _ => e,
    })?;
    serde_json::from_str::<ImageJobRecord>(&data)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn load_image_job(job_id: &str) -> io::Result<ImageJobRecord> {
    let record = load_image_job_unlocked(job_id)?;
    let now = now_secs();
    if !is_image_submitting_stale(&record, now) {
        return Ok(record);
    }
    let _guard = lock_image_job_stripe(job_id);
    let mut locked_record = load_image_job_unlocked(job_id)?;
    let locked_now = now_secs();
    if recover_stale_submitting_image_job(&mut locked_record, locked_now) {
        let _ = save_image_job(&locked_record);
    }
    Ok(locked_record)
}

pub fn list_image_jobs() -> io::Result<Vec<ImageJobRecord>> {
    let dir = ensure_image_state_dir()?;
    let mut jobs = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().and_then(std::ffi::OsStr::to_str) == Some("json") {
            if let Ok(data) = fs::read_to_string(&path) {
                if let Ok(record) = serde_json::from_str::<ImageJobRecord>(&data) {
                    jobs.push(record);
                }
            }
        }
    }
    Ok(jobs)
}

pub fn evaluate_image_job_retention(record: &ImageJobRecord, now: u64, ttl_secs: u64) -> bool {
    if is_image_job_active_in_process(&record.job_id) {
        return false;
    }
    match record.status.as_str() {
        "queued" | "submitting" | "processing" | "running" | "in_progress" | "generating"
        | "validating" | "approval_pending" | "approval_required" => return false,
        _ => {}
    }
    let ref_time = if record.last_activity_at > 0 {
        record.last_activity_at
    } else {
        record.created_at
    };
    now.saturating_sub(ref_time) >= ttl_secs
}

pub fn cleanup_expired_image_jobs(ttl_secs: u64) -> io::Result<usize> {
    cleanup_expired_image_jobs_with_callback(ttl_secs, |_| {})
}

fn try_remove_expired_image_job(
    job_id: &str,
    ttl_secs: u64,
    active_ids: &mut HashSet<String>,
) -> io::Result<Option<ImageJobRecord>> {
    let path = image_job_file_path(job_id)?;
    let _guard = image_job_stripe_lock(job_id)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Ok(data) = fs::read_to_string(&path) else {
        return Ok(None);
    };
    let Ok(mut current) = serde_json::from_str::<ImageJobRecord>(&data) else {
        return Ok(None);
    };
    let current_now = now_secs();
    let _ = recover_stale_submitting_image_job(&mut current, current_now);
    if !evaluate_image_job_retention(&current, current_now, ttl_secs) {
        active_ids.insert(current.job_id);
        return Ok(None);
    }
    while let Some((media_path, _)) = super::media::find_image_media(&current.job_id) {
        if fs::remove_file(&media_path).is_err() {
            break;
        }
    }
    let converted_jpg = super::media::media_dir().join(format!("{}.converted.jpg", current.job_id));
    if converted_jpg.is_file() {
        let _ = fs::remove_file(converted_jpg);
    }
    if fs::remove_file(&path).is_err() {
        return Ok(None);
    }
    if let Some(dir) = path.parent() {
        image_submission_index().remove_if_job_id(
            dir,
            current.submission_key.as_deref(),
            &current.job_id,
        );
    }
    abandoned_image_reservations()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&current.job_id);
    Ok(Some(current))
}

fn is_orphan_media_file(fname: &str, stem: &str, active_ids: &HashSet<String>) -> bool {
    if fname.starts_with(".tmp-img-")
        || fname.starts_with(".tmp-vmeta-")
        || fname.starts_with(".tmp-stitch-")
    {
        return true;
    }
    if active_ids.contains(stem) {
        return false;
    }
    if stem.starts_with("img-cont-")
        || stem.starts_with("img-upload-")
        || stem.starts_with("img-datauri-")
    {
        return true;
    }
    if fname.ends_with(".mp4") || fname.ends_with(".thumb.jpg") || fname.ends_with(".vmeta.json") {
        let v_id = fname
            .strip_suffix(".thumb.jpg")
            .or_else(|| fname.strip_suffix(".vmeta.json"))
            .or_else(|| fname.strip_suffix(".mp4"))
            .unwrap_or(stem);
        return !crate::providers::museai::lifecycle::job_file_path(v_id)
            .ok()
            .is_some_and(|vp| vp.is_file());
    }
    if let Some(base_job) = stem.strip_suffix(".converted") {
        return !active_ids.contains(base_job)
            && !image_job_file_path(base_job)
                .ok()
                .is_some_and(|jp| jp.is_file());
    }
    !image_job_file_path(stem)
        .ok()
        .is_some_and(|jp| jp.is_file())
}

fn sweep_orphaned_image_media(ttl_secs: u64, now: u64, active_ids: &HashSet<String>) {
    let mdir = super::media::media_dir();
    if !mdir.is_dir() {
        return;
    }
    let orphan_ttl = ttl_secs.max(60);
    let Ok(entries) = fs::read_dir(&mdir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let Some(fname) = p.file_name().and_then(std::ffi::OsStr::to_str) else {
            continue;
        };
        let stem = p
            .file_stem()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or("");
        if !is_orphan_media_file(fname, stem, active_ids) {
            continue;
        }
        let is_expired = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .is_some_and(|mtime| now.saturating_sub(mtime.as_secs()) >= orphan_ttl);
        if is_expired {
            let _ = fs::remove_file(&p);
        }
    }
}

pub fn cleanup_expired_image_jobs_with_callback<F>(
    ttl_secs: u64,
    mut on_delete: F,
) -> io::Result<usize>
where
    F: FnMut(&ImageJobRecord),
{
    let jobs = list_image_jobs()?;
    let now = now_secs();
    let mut active_ids = HashSet::new();
    let mut cleaned = 0usize;

    for mut job in jobs {
        let _ = recover_stale_submitting_image_job(&mut job, now);
        if !evaluate_image_job_retention(&job, now, ttl_secs) {
            active_ids.insert(job.job_id);
            continue;
        }
        if let Some(removed) = try_remove_expired_image_job(&job.job_id, ttl_secs, &mut active_ids)?
        {
            on_delete(&removed);
            cleaned += 1;
        }
    }

    sweep_orphaned_image_media(ttl_secs, now, &active_ids);
    Ok(cleaned)
}

fn seed_image_submission_keys_checked(
    dir: &Path,
) -> io::Result<crate::providers::museai::media::ScanSeedResult> {
    crate::providers::museai::media::scan_dir_submission_keys_checked(dir, |content| {
        let existing = serde_json::from_str::<ImageJobRecord>(content).map_err(|_| ())?;
        let priority =
            crate::providers::museai::media::submission_status_priority(&existing.status);
        Ok(Some((existing.submission_key, existing.job_id, priority)))
    })
}

pub fn reserve_image_job(record: &ImageJobRecord) -> io::Result<Option<ImageJobRecord>> {
    let _guard = image_job_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    if let Some(sub_key) =
        crate::providers::museai::media::normalize_submission_key(record.submission_key.as_deref())
    {
        let dir = ensure_image_state_dir()?;
        let mut seen_stale = HashSet::new();
        let mut deferred_read_err: Option<io::Error> = None;
        while let Some(existing_id) = image_submission_index().lookup_or_seed_excluding(
            &dir,
            sub_key,
            &seen_stale,
            seed_image_submission_keys_checked,
        )? {
            let path = image_job_file_path(&existing_id)?;
            let existing_opt = match fs::read_to_string(&path) {
                Ok(data) => match serde_json::from_str::<ImageJobRecord>(&data) {
                    Ok(existing) => Some(existing),
                    Err(err) => {
                        crate::runtime::logger::log_message(
                            "WARN",
                            "museai_image",
                            &format!("Ignoring undecodable indexed image job {existing_id}: {err}"),
                        );
                        None
                    }
                },
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                    crate::runtime::logger::log_message(
                        "WARN",
                        "museai_image",
                        &format!("Ignoring non-UTF-8 indexed image job {existing_id}: {err}"),
                    );
                    None
                }
                Err(err) => {
                    crate::runtime::logger::log_message(
                        "WARN",
                        "museai_image",
                        &format!(
                            "Skipping transiently unreadable indexed image job {existing_id}: {err}"
                        ),
                    );
                    if deferred_read_err.is_none() {
                        deferred_read_err = Some(err);
                    }
                    if !seen_stale.insert(existing_id) {
                        break;
                    }
                    continue;
                }
            };
            if let Some(existing) = existing_opt {
                if crate::providers::museai::media::normalize_submission_key(
                    existing.submission_key.as_deref(),
                ) == Some(sub_key)
                {
                    return Ok(Some(existing));
                }
            }
            image_submission_index().remove_if_job_id(&dir, Some(sub_key), &existing_id);
            if !seen_stale.insert(existing_id) {
                break;
            }
        }
        if let Some(err) = deferred_read_err {
            return Err(err);
        }
    }

    if let Ok(existing) = load_image_job(&record.job_id) {
        return Ok(Some(existing));
    }

    save_image_job(record)?;
    Ok(None)
}

pub fn mark_image_reservation_abandoned(job_id: &str) {
    let _guard = image_job_stripe_lock(job_id)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Ok(path) = image_job_file_path(job_id) {
        let existing_key = fs::read_to_string(&path)
            .ok()
            .and_then(|d| serde_json::from_str::<ImageJobRecord>(&d).ok())
            .and_then(|r| r.submission_key);
        if fs::remove_file(&path).is_ok() {
            if let Some(dir) = path.parent() {
                image_submission_index().remove_if_job_id(dir, existing_key.as_deref(), job_id);
            }
            return;
        }
    }
    let mut set = abandoned_image_reservations()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    set.insert(job_id.to_string());
}

pub fn is_image_reservation_abandoned(job_id: &str) -> bool {
    abandoned_image_reservations()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(job_id)
}

#[doc(hidden)]
pub fn mark_image_abandoned_marker_only_for_test(job_id: &str) {
    abandoned_image_reservations()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(job_id.to_string());
}

pub fn update_image_job(
    job_id: &str,
    status: &str,
    image_url: Option<&str>,
    error: Option<&str>,
) -> io::Result<()> {
    update_image_job_with_thread(job_id, status, image_url, None, error)
}

pub fn try_claim_retryable_image_job(job_id: &str) -> io::Result<Option<ImageJobRecord>> {
    let _guard = lock_image_job_stripe(job_id);
    let mut record = load_image_job_unlocked(job_id)?;
    let now = now_secs();
    if recover_stale_submitting_image_job(&mut record, now) {
        let _ = save_image_job(&record);
    }
    let is_abandoned = is_image_reservation_abandoned(job_id);
    if !matches!(
        record.status.as_str(),
        "approval_required" | "failed" | "submission_unknown"
    ) && !is_abandoned
    {
        return Ok(Some(record));
    }
    record.status = "submitting".to_string();
    record.error = None;
    record.last_activity_at = now_secs();
    save_image_job(&record)?;
    if is_abandoned {
        abandoned_image_reservations()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(job_id);
    }
    Ok(None)
}

pub fn update_image_job_with_thread(
    job_id: &str,
    status: &str,
    image_url: Option<&str>,
    thread_id: Option<&str>,
    error: Option<&str>,
) -> io::Result<()> {
    update_image_job_full(job_id, status, image_url, None, thread_id, error)
}

pub fn update_image_job_full(
    job_id: &str,
    status: &str,
    image_url: Option<&str>,
    media_validated_override: Option<bool>,
    thread_id: Option<&str>,
    error: Option<&str>,
) -> io::Result<()> {
    let _guard = lock_image_job_stripe(job_id);
    let mut record = load_image_job_unlocked(job_id)?;
    record.status = status.to_string();
    if let Some(url) = image_url {
        record.image_url = url.to_string();
        record.output_verified = !url.is_empty();
        record.media_validated = media_validated_override.unwrap_or(!url.is_empty());
    } else if let Some(mv) = media_validated_override {
        record.media_validated = mv;
    }
    if let Some(tid) = thread_id {
        record.thread_id = Some(tid.to_string());
    }
    if let Some(err) = error {
        record.error = Some(err.to_string());
    }
    record.last_activity_at = now_secs();
    save_image_job(&record)
}
