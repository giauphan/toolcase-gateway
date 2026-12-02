//! Shared O(1) per-directory submission-key index avoiding O(N^2) directory scans.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

pub type FileVersion = Option<(SystemTime, u64)>;

const MAX_DECODE_PROBES_PER_LOOKUP: usize = 16;
const DECODE_PROBE_INTERVAL: Duration = Duration::from_millis(100);
const UNREADABLE_REFRESH_INTERVAL: Duration = Duration::from_millis(250);

fn open_regular_nonblocking(path: &Path) -> io::Result<File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0o4000);
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0x0004);
    }
    opts.open(path)
}

/// Canonical normalized form for submission keys (`trim`, returning `None` when empty).
pub fn normalize_submission_key(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|k| !k.is_empty())
}

/// Maps a job status to index selection priority (`completed` > active/unknown > `failed`).
pub fn submission_status_priority(status: &str) -> u8 {
    match status {
        "completed" | "artifact_reported" => 2,
        "failed" => 0,
        _ => 1,
    }
}

/// Result of scanning a job directory for submission keys, including completeness metadata.
#[derive(Clone, Debug, Default)]
pub struct ScanSeedResult {
    pub entries: Vec<(String, String, u8)>,
    pub incomplete: bool,
    pub unreadable_io: bool,
    pub failed_decode_files: Vec<(PathBuf, FileVersion)>,
    pub force_decode_retry: bool,
}

/// Scans `.json` files inside `dir` and collects normalized `(submission_key, job_id, priority)` tuples.
/// Propagates `fs::read_dir` and directory-entry enumeration errors, while skipping unreadable
/// per-entry files or non-regular JSON entries (such as a `backup.json` directory).
pub fn scan_dir_submission_keys<F>(dir: &Path, extract: F) -> io::Result<Vec<(String, String, u8)>>
where
    F: FnMut(&str) -> Option<(Option<String>, String, u8)>,
{
    scan_dir_submission_keys_with_status(dir, extract).map(|res| res.entries)
}

/// Scans `.json` files inside `dir` and tracks whether any potentially valid record was skipped
/// due to a transient file read or decoding error (`incomplete = true`).
pub fn scan_dir_submission_keys_with_status<F>(
    dir: &Path,
    mut extract: F,
) -> io::Result<ScanSeedResult>
where
    F: FnMut(&str) -> Option<(Option<String>, String, u8)>,
{
    scan_dir_submission_keys_checked(dir, |content| Ok(extract(content)))
}

/// Scans `.json` files inside `dir` and marks `incomplete = true` on either transient I/O errors
/// or record decoding failures (`Err(())`), while keeping valid records without a key cacheable.
pub fn scan_dir_submission_keys_checked<F>(dir: &Path, mut extract: F) -> io::Result<ScanSeedResult>
where
    F: FnMut(&str) -> Result<Option<(Option<String>, String, u8)>, ()>,
{
    let entries = fs::read_dir(dir)?;
    let mut pairs = Vec::new();
    let mut incomplete = false;
    let mut unreadable_io = false;
    let mut failed_decode_files = Vec::new();
    let mut force_decode_retry = false;
    for entry_res in entries {
        let entry = entry_res?;
        let path = entry.path();
        if path.extension().and_then(std::ffi::OsStr::to_str) != Some("json") {
            continue;
        }
        match fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                crate::runtime::logger::log_message(
                    "WARN",
                    "museai_index",
                    &format!(
                        "Skipping JSON directory entry during index seed: {:?}",
                        path
                    ),
                );
                continue;
            }
            Ok(meta) if !meta.is_file() => {
                crate::runtime::logger::log_message(
                    "WARN",
                    "museai_index",
                    &format!("Skipping non-file JSON entry during index seed: {:?}", path),
                );
                continue;
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                crate::runtime::logger::log_message(
                    "WARN",
                    "museai_index",
                    &format!(
                        "Skipping unreadable job file {:?} during index seed: {err}",
                        path
                    ),
                );
                incomplete = true;
                unreadable_io = true;
                continue;
            }
        }
        let mut file = match open_regular_nonblocking(&path) {
            Ok(f) => f,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                crate::runtime::logger::log_message(
                    "WARN",
                    "museai_index",
                    &format!(
                        "Skipping unreadable job file {:?} during index seed: {err}",
                        path
                    ),
                );
                incomplete = true;
                unreadable_io = true;
                continue;
            }
        };
        let file_version: FileVersion = match file.metadata() {
            Ok(meta) => {
                if meta.is_dir() {
                    crate::runtime::logger::log_message(
                        "WARN",
                        "museai_index",
                        &format!(
                            "Skipping JSON directory entry during index seed: {:?}",
                            path
                        ),
                    );
                    continue;
                }
                if !meta.is_file() {
                    crate::runtime::logger::log_message(
                        "WARN",
                        "museai_index",
                        &format!("Skipping non-file JSON entry during index seed: {:?}", path),
                    );
                    continue;
                }
                meta.modified().ok().map(|m| (m, meta.len()))
            }
            Err(_) => None,
        };
        let mut bytes = Vec::new();
        if let Err(err) = file.read_to_end(&mut bytes) {
            if err.kind() == io::ErrorKind::NotFound {
                continue;
            }
            crate::runtime::logger::log_message(
                "WARN",
                "museai_index",
                &format!(
                    "Skipping unreadable job file {:?} during index seed: {err}",
                    path
                ),
            );
            incomplete = true;
            unreadable_io = true;
            continue;
        }
        let Ok(content) = String::from_utf8(bytes) else {
            crate::runtime::logger::log_message(
                "WARN",
                "museai_index",
                &format!("Skipping non-UTF-8 job file during index seed: {:?}", path),
            );
            incomplete = true;
            if file_version.is_some() {
                failed_decode_files.push((path.clone(), file_version));
            } else {
                force_decode_retry = true;
            }
            continue;
        };
        match extract(&content) {
            Ok(Some((raw_key, job_id, priority))) => {
                if let Some(norm_key) = normalize_submission_key(raw_key.as_deref()) {
                    pairs.push((norm_key.to_string(), job_id, priority));
                }
            }
            Ok(None) => {}
            Err(()) => {
                crate::runtime::logger::log_message(
                    "WARN",
                    "museai_index",
                    &format!(
                        "Marking index seed incomplete due to decode error on {:?}",
                        path
                    ),
                );
                incomplete = true;
                if file_version.is_some() {
                    failed_decode_files.push((path.clone(), file_version));
                } else {
                    force_decode_retry = true;
                }
            }
        }
    }
    Ok(ScanSeedResult {
        entries: pairs,
        incomplete,
        unreadable_io,
        failed_decode_files,
        force_decode_retry,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct IndexedCandidate {
    job_id: String,
    priority: u8,
}

fn upsert_candidate(candidates: &mut Vec<IndexedCandidate>, job_id: String, priority: u8) {
    if let Some(existing) = candidates.iter_mut().find(|c| c.job_id == job_id) {
        existing.priority = priority;
    } else {
        candidates.push(IndexedCandidate { job_id, priority });
    }
}

fn best_candidate_id(
    candidates: &[IndexedCandidate],
    excluded_ids: &HashSet<String>,
) -> Option<String> {
    candidates
        .iter()
        .filter(|c| !excluded_ids.contains(&c.job_id))
        .max_by_key(|c| c.priority)
        .map(|c| c.job_id.clone())
}

fn path_file_version(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    meta.modified().ok().map(|m| (m, meta.len()))
}

#[derive(Default)]
struct DirIndexState {
    by_key: HashMap<String, Vec<IndexedCandidate>>,
    incomplete: bool,
    unreadable_io: bool,
    last_unreadable_refresh_at: Option<Instant>,
    failed_decode_files: Vec<(PathBuf, FileVersion)>,
    decode_probe_cursor: usize,
    last_hit_decode_probe_at: Option<Instant>,
    last_miss_decode_probe_at: Option<Instant>,
    decode_retry_pending: bool,
}

enum DecodeProbeOutcome {
    Unchanged,
    Changed,
    Throttled,
}

impl DirIndexState {
    fn probe_failed_decode_change(&mut self, exhaustive_for_miss: bool) -> DecodeProbeOutcome {
        if self.failed_decode_files.is_empty() {
            return DecodeProbeOutcome::Unchanged;
        }
        let len = self.failed_decode_files.len();
        let last_probe = if exhaustive_for_miss {
            self.last_miss_decode_probe_at
        } else {
            self.last_hit_decode_probe_at
        };
        if len > MAX_DECODE_PROBES_PER_LOOKUP
            && last_probe.is_some_and(|at| at.elapsed() < DECODE_PROBE_INTERVAL)
        {
            return DecodeProbeOutcome::Throttled;
        }
        let now = Instant::now();
        self.last_hit_decode_probe_at = Some(now);
        if exhaustive_for_miss {
            self.last_miss_decode_probe_at = Some(now);
        }
        let checks = if exhaustive_for_miss {
            len
        } else {
            len.min(MAX_DECODE_PROBES_PER_LOOKUP)
        };
        for _ in 0..checks {
            let idx = self.decode_probe_cursor % len;
            self.decode_probe_cursor = (self.decode_probe_cursor + 1) % len;
            let (path, prev_ver) = &self.failed_decode_files[idx];
            if path_file_version(path) != *prev_ver {
                return DecodeProbeOutcome::Changed;
            }
        }
        DecodeProbeOutcome::Unchanged
    }
}

/// Per-directory `submission_key -> prioritized job candidates` index.
#[derive(Default)]
pub struct SubmissionKeyIndex {
    dirs: Mutex<HashMap<PathBuf, DirIndexState>>,
}

impl SubmissionKeyIndex {
    pub fn new() -> Self {
        Self {
            dirs: Mutex::new(HashMap::new()),
        }
    }

    pub fn lookup_or_seed<F>(
        &self,
        dir: &Path,
        submission_key: &str,
        seed_fn: F,
    ) -> io::Result<Option<String>>
    where
        F: FnOnce(&Path) -> io::Result<Vec<(String, String, u8)>>,
    {
        let mut once = Some(seed_fn);
        self.lookup_or_seed_checked(dir, submission_key, |d| {
            let entries = if let Some(f) = once.take() {
                f(d)?
            } else {
                Vec::new()
            };
            Ok(ScanSeedResult {
                entries,
                incomplete: false,
                unreadable_io: false,
                failed_decode_files: Vec::new(),
                force_decode_retry: false,
            })
        })
    }

    pub fn lookup_or_seed_checked<F>(
        &self,
        dir: &Path,
        submission_key: &str,
        seed_fn: F,
    ) -> io::Result<Option<String>>
    where
        F: FnMut(&Path) -> io::Result<ScanSeedResult>,
    {
        let empty = HashSet::new();
        self.lookup_or_seed_excluding(dir, submission_key, &empty, seed_fn)
    }

    pub fn lookup_or_seed_excluding<F>(
        &self,
        dir: &Path,
        submission_key: &str,
        excluded_ids: &HashSet<String>,
        mut seed_fn: F,
    ) -> io::Result<Option<String>>
    where
        F: FnMut(&Path) -> io::Result<ScanSeedResult>,
    {
        let Some(key) = normalize_submission_key(Some(submission_key)) else {
            return Ok(None);
        };
        let mut guard = self
            .dirs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = guard.get_mut(dir) {
            let current_hit = state
                .by_key
                .get(key)
                .and_then(|list| best_candidate_id(list, excluded_ids));
            let unreadable_ready = state.unreadable_io
                && state
                    .last_unreadable_refresh_at
                    .map_or(true, |at| at.elapsed() >= UNREADABLE_REFRESH_INTERVAL);
            let decode_probe = if unreadable_ready || state.unreadable_io {
                DecodeProbeOutcome::Unchanged
            } else {
                state.probe_failed_decode_change(current_hit.is_none())
            };
            let decode_changed = matches!(decode_probe, DecodeProbeOutcome::Changed);
            let miss_unresolved_by_throttle = current_hit.is_none()
                && !state.unreadable_io
                && matches!(decode_probe, DecodeProbeOutcome::Throttled);
            let needs_refresh = if state.unreadable_io {
                unreadable_ready
            } else if decode_changed {
                true
            } else if state.incomplete {
                current_hit.is_none() && state.decode_retry_pending
            } else {
                false
            };
            if needs_refresh {
                let refreshed = seed_fn(dir)?;
                for (k, v, priority) in refreshed.entries {
                    if let Some(norm) = normalize_submission_key(Some(k.as_str())) {
                        upsert_candidate(
                            state.by_key.entry(norm.to_string()).or_default(),
                            v,
                            priority,
                        );
                    }
                }
                let next_incomplete = refreshed.incomplete || refreshed.unreadable_io;
                state.incomplete = next_incomplete;
                state.unreadable_io = refreshed.unreadable_io;
                state.last_unreadable_refresh_at = refreshed.unreadable_io.then(Instant::now);
                state.failed_decode_files = refreshed.failed_decode_files;
                state.decode_probe_cursor = 0;
                state.last_hit_decode_probe_at = None;
                state.last_miss_decode_probe_at = None;
                state.decode_retry_pending = refreshed.force_decode_retry;
            } else if miss_unresolved_by_throttle {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "submission key index repair check throttled while unresolved; retry shortly",
                ));
            }
            let hit = state
                .by_key
                .get(key)
                .and_then(|list| best_candidate_id(list, excluded_ids));
            return match hit {
                Some(id) => Ok(Some(id)),
                None if state.unreadable_io => Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "submission key index scan failed to read one or more job files; refusing new reservation",
                )),
                None => Ok(None),
            };
        }
        let seed_res = seed_fn(dir)?;
        let mut by_key: HashMap<String, Vec<IndexedCandidate>> =
            HashMap::with_capacity(seed_res.entries.len());
        for (k, v, priority) in seed_res.entries {
            if let Some(norm) = normalize_submission_key(Some(k.as_str())) {
                upsert_candidate(by_key.entry(norm.to_string()).or_default(), v, priority);
            }
        }
        let found = by_key
            .get(key)
            .and_then(|list| best_candidate_id(list, excluded_ids));
        let incomplete = seed_res.incomplete || seed_res.unreadable_io;
        let unreadable_io = seed_res.unreadable_io;
        let retry_pending = seed_res.force_decode_retry
            || (incomplete && !unreadable_io && seed_res.failed_decode_files.is_empty());
        guard.insert(
            dir.to_path_buf(),
            DirIndexState {
                by_key,
                incomplete,
                unreadable_io,
                last_unreadable_refresh_at: unreadable_io.then(Instant::now),
                failed_decode_files: seed_res.failed_decode_files,
                decode_probe_cursor: 0,
                last_hit_decode_probe_at: None,
                last_miss_decode_probe_at: None,
                decode_retry_pending: retry_pending,
            },
        );
        match found {
            Some(id) => Ok(Some(id)),
            None if unreadable_io => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "submission key index scan failed to read one or more job files; refusing new reservation",
            )),
            None => Ok(None),
        }
    }

    pub fn insert(&self, dir: &Path, submission_key: Option<&str>, job_id: &str) {
        self.insert_with_priority(dir, submission_key, job_id, 1);
    }

    pub fn insert_with_priority(
        &self,
        dir: &Path,
        submission_key: Option<&str>,
        job_id: &str,
        priority: u8,
    ) {
        let Some(key) = normalize_submission_key(submission_key) else {
            return;
        };
        let mut guard = self
            .dirs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = guard.get_mut(dir) {
            upsert_candidate(
                state.by_key.entry(key.to_string()).or_default(),
                job_id.to_string(),
                priority,
            );
        }
    }

    pub fn remove(&self, dir: &Path, submission_key: Option<&str>) {
        let Some(key) = normalize_submission_key(submission_key) else {
            return;
        };
        let mut guard = self
            .dirs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = guard.get_mut(dir) {
            state.by_key.remove(key);
        }
    }

    pub fn remove_if_job_id(&self, dir: &Path, submission_key: Option<&str>, job_id: &str) {
        let Some(key) = normalize_submission_key(submission_key) else {
            return;
        };
        let mut guard = self
            .dirs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = guard.get_mut(dir) {
            if let Some(candidates) = state.by_key.get_mut(key) {
                candidates.retain(|c| c.job_id != job_id);
                if candidates.is_empty() {
                    state.by_key.remove(key);
                }
            }
        }
    }
}
