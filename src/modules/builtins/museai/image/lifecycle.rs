//! Muse image generation job persistence and state tracking.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const IMAGE_LOCK_STRIPES: usize = 16;

pub fn image_job_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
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

pub fn load_image_job(job_id: &str) -> io::Result<ImageJobRecord> {
    let path = image_job_file_path(job_id)?;
    let data = fs::read_to_string(&path).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => io::Error::new(io::ErrorKind::NotFound, "image job not found"),
        _ => e,
    })?;
    serde_json::from_str::<ImageJobRecord>(&data)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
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
        let mut seen_stale = std::collections::HashSet::new();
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
    let _guard = image_job_stripe_lock(job_id)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut record = load_image_job(job_id)?;
    let is_abandoned = is_image_reservation_abandoned(job_id);
    if record.status != "approval_required" && record.status != "failed" && !is_abandoned {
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
    let _guard = image_job_stripe_lock(job_id)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut record = load_image_job(job_id)?;
    record.status = status.to_string();
    if let Some(url) = image_url {
        record.image_url = url.to_string();
        record.output_verified = !url.is_empty();
        record.media_validated = !url.is_empty();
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
