//! Strict safety & concurrency regression tests for CodeRabbit major-gate invariants.

use std::fs;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use toolcase_gateway::museai::accounts::{MuseAccount, MuseAccountPool};
use toolcase_gateway::museai::chat::ArtifactWait;
use toolcase_gateway::museai::image::{
    create_image_with_completion, save_image_job, submit_image_with_completion, ImageJobRecord,
};
use toolcase_gateway::museai::lifecycle::{
    cleanup_expired_video_jobs_with_callback, reserve_video_job, save_video_job, VideoJobRecord,
};
use toolcase_gateway::museai::media::{
    scan_dir_submission_keys, submission_status_priority, SubmissionKeyIndex,
};
use toolcase_gateway::museai::queue::MuseJobQueue;
use uuid::Uuid;

use crate::common::test_config;

fn make_account(id: &str, label: &str, cookie: &str) -> MuseAccount {
    MuseAccount {
        id: id.to_string(),
        label: label.to_string(),
        base_url: "https://muse.ai".to_string(),
        cookie: cookie.to_string(),
        ws_url: String::new(),
        vm_id: String::new(),
        access_token: String::new(),
        notary_token: String::new(),
        proxy_url: None,
        enabled: true,
    }
}

#[test]
fn test_update_session_cache_rejects_stale_write_after_account_credential_replacement() {
    let old_acc = make_account("shared-id", "old-account", "cookie-old");

    let pool = MuseAccountPool::new(vec![old_acc.clone()], 2, 60, 600);
    let stale_lease = pool.acquire_next_account(&[]).expect("lease old account");
    let (mut stale_bootstrapped, _) = stale_lease.effective_config(&test_config());
    stale_bootstrapped.museai_ws_url = "wss://stale.example.com/ws".to_string();
    stale_bootstrapped.museai_vm_id = "vm-stale".to_string();
    stale_bootstrapped.museai_access_token = "tok-stale".to_string();
    stale_bootstrapped.museai_notary_token = "notary-stale".to_string();

    let new_acc = make_account("shared-id", "new-account", "cookie-new");
    pool.upsert_accounts(vec![new_acc]);

    // Acquiring the new account holds slot=1; dropping stale_lease must NOT decrement it.
    let new_lease = pool
        .acquire_next_account(&[])
        .expect("lease replaced account");
    drop(stale_lease);
    assert_eq!(pool.total_in_flight(), 1);

    // Stale bootstrap completion writing old cookie cache under same account_id must be ignored.
    pool.update_session_cache("shared-id", &stale_bootstrapped);
    assert!(pool.get_fresh_cached_session("shared-id").is_none());
    let summary = pool.summaries();
    assert_eq!(summary[0].vm_id, "");
    assert!(!summary[0].has_cached_session);

    // Matching replacement cookie cache update succeeds cleanly.
    let (mut fresh_bootstrapped, _) = new_lease.effective_config(&test_config());
    fresh_bootstrapped.museai_ws_url = "wss://fresh.example.com/ws".to_string();
    fresh_bootstrapped.museai_vm_id = "vm-fresh".to_string();
    fresh_bootstrapped.museai_access_token = "tok-fresh".to_string();
    fresh_bootstrapped.museai_notary_token = "notary-fresh".to_string();
    pool.update_session_cache("shared-id", &fresh_bootstrapped);
    let cached = pool
        .get_fresh_cached_session("shared-id")
        .expect("matching credentials must cache");
    assert_eq!(cached.vm_id, "vm-fresh");
    assert_eq!(cached.access_token, "tok-fresh");
}

struct ImageFixtureCleanup(Vec<String>);

impl Drop for ImageFixtureCleanup {
    fn drop(&mut self) {
        for job_id in &self.0 {
            if let Ok(path) =
                toolcase_gateway::museai::image::lifecycle::image_job_file_path(job_id)
            {
                let _ = fs::remove_file(path);
            }
        }
    }
}

#[test]
fn test_sync_image_rejects_in_flight_and_async_image_rejects_conflicting_prompt() {
    let sub_key_sync = format!("sync-inflight-{}", Uuid::new_v4());
    let job_id_sync = format!("image-{}", Uuid::new_v4());
    let sub_key_done = format!("done-conflict-{}", Uuid::new_v4());
    let job_id_done = format!("image-{}", Uuid::new_v4());
    let _cleanup = ImageFixtureCleanup(vec![job_id_sync.clone(), job_id_done.clone()]);
    let job_record = ImageJobRecord {
        job_id: job_id_sync.clone(),
        owner_id: "default-owner".to_string(),
        model: "muse-image".to_string(),
        requested_model: "muse-image".to_string(),
        prompt: "draw a mountain".to_string(),
        aspect_ratio: "1:1".to_string(),
        thread_id: None,
        requested_thread_id: None,
        created_at: 1000,
        last_activity_at: 1000,
        status: "submitting".to_string(),
        media_validated: false,
        output_verified: false,
        image_url: String::new(),
        submission_key: Some(sub_key_sync.clone()),
        error: None,
    };
    save_image_job(&job_record).expect("save submitting image job");

    // 1. Synchronous create_image MUST fail with WouldBlock instead of spawning duplicate work.
    let sync_body = serde_json::to_vec(&serde_json::json!({
        "prompt": "draw a mountain",
        "model": "muse-image",
        "aspect_ratio": "1:1",
        "submission_key": sub_key_sync
    }))
    .unwrap();
    let sync_err =
        create_image_with_completion(&sync_body, &test_config(), |_body, _cfg, _wait| {
            panic!("sync create_image must not invoke completion while submitting job exists");
        })
        .expect_err("sync create_image must fail closed on in-flight job");
    assert_eq!(sync_err.kind(), io::ErrorKind::WouldBlock);

    // 2. Same submission_key with DIFFERENT prompt on async submit MUST fail with AlreadyExists.
    let conflict_body = serde_json::to_vec(&serde_json::json!({
        "prompt": "completely different prompt",
        "model": "muse-image",
        "aspect_ratio": "1:1",
        "submission_key": job_record.submission_key.as_ref().unwrap()
    }))
    .unwrap();
    let conflict_err =
        submit_image_with_completion(&conflict_body, &test_config(), |_body, _cfg, _wait| {
            unreachable!("conflicting submission_key must reject before queueing")
        })
        .expect_err("conflicting prompt with existing submitting job must fail AlreadyExists");
    assert_eq!(conflict_err.kind(), io::ErrorKind::AlreadyExists);

    // 3. Completed job with same submission_key & conflicting prompt MUST also return AlreadyExists.
    let done_record = ImageJobRecord {
        job_id: job_id_done,
        owner_id: "default-owner".to_string(),
        model: "muse-image".to_string(),
        requested_model: "muse-image".to_string(),
        prompt: "original ocean sunset".to_string(),
        aspect_ratio: "16:9".to_string(),
        thread_id: None,
        requested_thread_id: None,
        created_at: 1000,
        last_activity_at: 1000,
        status: "completed".to_string(),
        media_validated: true,
        output_verified: true,
        image_url: "https://cdn.muse.ai/img.png".to_string(),
        submission_key: Some(sub_key_done.clone()),
        error: None,
    };
    save_image_job(&done_record).expect("save completed image job");

    let done_conflict_body = serde_json::to_vec(&serde_json::json!({
        "prompt": "mutated prompt",
        "model": "muse-image",
        "aspect_ratio": "16:9",
        "submission_key": sub_key_done
    }))
    .unwrap();
    let done_err = create_image_with_completion(&done_conflict_body, &test_config(), |_, _, _| {
        unreachable!("conflicting completed key must fail")
    })
    .expect_err("conflicting prompt with completed job must fail AlreadyExists");
    assert_eq!(done_err.kind(), io::ErrorKind::AlreadyExists);

    // Matching prompt returns cached completed image response cleanly.
    let ok_body = serde_json::to_vec(&serde_json::json!({
        "prompt": "original ocean sunset",
        "model": "muse-image",
        "aspect_ratio": "16:9",
        "submission_key": done_record.submission_key.as_ref().unwrap()
    }))
    .unwrap();
    let ok_val = create_image_with_completion(&ok_body, &test_config(), |_, _, _: ArtifactWait| {
        unreachable!("cached completed job returns without completion")
    })
    .expect("matching prompt should reuse completed job");
    assert_eq!(ok_val["image_url"], "https://cdn.muse.ai/img.png");
}

#[test]
fn test_submission_index_priority_surviving_candidate_and_directory_named_json() {
    let tmp_dir = std::env::temp_dir().join(format!("muse_idx_reg_{}", Uuid::new_v4()));
    fs::create_dir_all(&tmp_dir).unwrap();
    // Create a directory named `backup.json` that previously broke index seeding!
    fs::create_dir_all(tmp_dir.join("backup.json")).unwrap();
    // Create a valid JSON job record alongside `backup.json/` directory.
    fs::write(
        tmp_dir.join("job-a.json"),
        serde_json::json!({
            "job_id": "job-a",
            "status": "completed",
            "submission_key": "shared-k"
        })
        .to_string(),
    )
    .unwrap();

    let pairs = scan_dir_submission_keys(&tmp_dir, |content| {
        let v: serde_json::Value = serde_json::from_str(content).ok()?;
        Some((
            v.get("submission_key")
                .and_then(|s| s.as_str())
                .map(str::to_string),
            v.get("job_id")?.as_str()?.to_string(),
            submission_status_priority(v.get("status")?.as_str()?),
        ))
    })
    .expect("scan_dir_submission_keys must skip backup.json directory cleanly");
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0].1, "job-a");
    assert_eq!(pairs[0].2, 2);

    // Directory open failure must still propagate an error.
    let missing_dir = tmp_dir.join("does-not-exist");
    assert!(scan_dir_submission_keys(&missing_dir, |_| None).is_err());

    let index = SubmissionKeyIndex::new();
    // Initial lookup seeds completed job-a (priority 2).
    let found_a = index
        .lookup_or_seed(&tmp_dir, "shared-k", |_| Ok(pairs.clone()))
        .unwrap();
    assert_eq!(found_a.as_deref(), Some("job-a"));

    // Lower-priority submitting job-b MUST NOT overwrite completed job-a!
    index.insert_with_priority(
        &tmp_dir,
        Some("shared-k"),
        "job-b",
        submission_status_priority("submitting"),
    );
    let still_a = index
        .lookup_or_seed(&tmp_dir, "shared-k", |_| unreachable!("already seeded"))
        .unwrap();
    assert_eq!(still_a.as_deref(), Some("job-a"));

    // Removing completed job-a leaves surviving submitting candidate job-b resolvable!
    index.remove_if_job_id(&tmp_dir, Some("shared-k"), "job-a");
    let fallback_b = index
        .lookup_or_seed(&tmp_dir, "shared-k", |_| unreachable!("still seeded"))
        .unwrap();
    assert_eq!(fallback_b.as_deref(), Some("job-b"));

    let _ = fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_reserve_video_job_retains_surviving_candidate_when_failed_cleaned_or_expired() {
    let key = format!("vid-survive-{}", Uuid::new_v4());
    let now = 1_700_000_000u64;
    let old_failed = VideoJobRecord {
        job_id: format!("vid-failed-{}", Uuid::new_v4()),
        owner_id: "default-owner".to_string(),
        model: "muse-video".to_string(),
        requested_model: "muse-video".to_string(),
        prompt: "p1".to_string(),
        aspect_ratio: "16:9".to_string(),
        duration: 5,
        created_at: 100,
        last_activity_at: 100,
        last_checked_at: Some(100),
        status: "failed".to_string(),
        submission_key: Some(key.clone()),
        error: Some("old err".to_string()),
        ..VideoJobRecord::default()
    };
    let live_submitting = VideoJobRecord {
        job_id: format!("vid-live-{}", Uuid::new_v4()),
        owner_id: "default-owner".to_string(),
        model: "muse-video".to_string(),
        requested_model: "muse-video".to_string(),
        prompt: "p1".to_string(),
        aspect_ratio: "16:9".to_string(),
        duration: 5,
        created_at: now,
        last_activity_at: now,
        last_checked_at: Some(now),
        status: "submitting".to_string(),
        submission_key: Some(key.clone()),
        ..VideoJobRecord::default()
    };
    save_video_job(&old_failed).unwrap();
    save_video_job(&live_submitting).unwrap();

    // Reserve with new ID referencing `key`: should find `live_submitting` (higher priority than `failed`),
    // NOT create a duplicate job!
    let mut probe = live_submitting.clone();
    probe.job_id = format!("vid-probe-{}", Uuid::new_v4());
    let existing = reserve_video_job(&probe).unwrap().expect("must find live");
    assert_eq!(existing.job_id, live_submitting.job_id);

    // Cleanup removes `old_failed` (expired) without dropping `live_submitting` from index.
    assert!(toolcase_gateway::museai::lifecycle::load_video_job(&old_failed.job_id).is_ok());
    let _ = cleanup_expired_video_jobs_with_callback(60, |_| {});
    assert!(toolcase_gateway::museai::lifecycle::load_video_job(&old_failed.job_id).is_err());
    let existing_after = reserve_video_job(&probe)
        .unwrap()
        .expect("live submitting job must remain indexed after failed sibling expired");
    assert_eq!(existing_after.job_id, live_submitting.job_id);

    if let Ok(p) = toolcase_gateway::museai::lifecycle::job_file_path(&live_submitting.job_id) {
        let _ = fs::remove_file(p);
    }
}

#[test]
fn test_recoverable_global_queue_lazily_recovers_after_startup_failure() {
    let queue = MuseJobQueue::new_recoverable_with_preflight(2, 16, |_idx| {
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "simulated initial EAGAIN",
        ))
    });
    assert_eq!(queue.worker_count(), 0);

    let executed = Arc::new(AtomicBool::new(false));
    let executed_flag = Arc::clone(&executed);
    queue
        .enqueue(move || {
            executed_flag.store(true, Ordering::Release);
        })
        .expect("recoverable queue should lazily spawn workers and accept task");
    assert!(queue.worker_count() >= 1);

    let deadline = Instant::now() + Duration::from_secs(2);
    while !executed.load(Ordering::Acquire) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(executed.load(Ordering::Acquire));
}

#[test]
fn test_recoverable_queue_retries_missing_workers_after_partial_startup() {
    // Worker 0 succeeds; worker 1 fails initial startup -> starts in partial mode (worker_count == 1).
    let partial = MuseJobQueue::new_recoverable_with_preflight(2, 16, |idx| {
        if idx == 1 {
            Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "simulated transient thread limit on worker 1",
            ))
        } else {
            Ok(())
        }
    });
    assert_eq!(partial.worker_count(), 1);

    // Enqueue recovers missing worker 1 so total worker count reaches target (2).
    let ran = Arc::new(AtomicBool::new(false));
    let ran_flag = Arc::clone(&ran);
    partial
        .enqueue(move || {
            ran_flag.store(true, Ordering::Release);
        })
        .expect("partial queue must enqueue and recover missing workers");
    assert_eq!(partial.worker_count(), 2);

    let deadline = Instant::now() + Duration::from_secs(2);
    while !ran.load(Ordering::Acquire) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(ran.load(Ordering::Acquire));
}

#[test]
fn test_incomplete_directory_scan_does_not_cache_miss() {
    use std::sync::atomic::AtomicUsize;
    use toolcase_gateway::museai::media::ScanSeedResult;

    let dir = std::env::temp_dir().join(format!("muse_incomplete_scan_{}", Uuid::new_v4()));
    let index = SubmissionKeyIndex::new();
    let scan_calls = AtomicUsize::new(0);

    // First scan has unreadable_io=true and misses `hidden-key` -> must refuse new reservation (WouldBlock)!
    let miss = index
        .lookup_or_seed_checked(&dir, "hidden-key", |_| {
            let n = scan_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                Ok(ScanSeedResult {
                    entries: vec![("visible-key".to_string(), "job-visible".to_string(), 2)],
                    incomplete: true,
                    unreadable_io: true,
                    ..ScanSeedResult::default()
                })
            } else {
                Ok(ScanSeedResult {
                    entries: vec![
                        ("visible-key".to_string(), "job-visible".to_string(), 2),
                        ("hidden-key".to_string(), "job-restored".to_string(), 1),
                    ],
                    incomplete: false,
                    unreadable_io: false,
                    ..ScanSeedResult::default()
                })
            }
        })
        .expect_err("incomplete scan miss must refuse new reservation");
    assert_eq!(miss.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(scan_calls.load(Ordering::SeqCst), 1);

    // During UNREADABLE_REFRESH_INTERVAL (250ms), an immediate miss MUST fail closed with WouldBlock
    // WITHOUT rescanning the directory repeatedly.
    let throttled = index
        .lookup_or_seed_checked(&dir, "hidden-key", |_| {
            scan_calls.fetch_add(1, Ordering::SeqCst);
            Ok(ScanSeedResult::default())
        })
        .expect_err("miss within refresh interval must fail closed without rescanning");
    assert_eq!(throttled.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(scan_calls.load(Ordering::SeqCst), 1);

    // After UNREADABLE_REFRESH_INTERVAL expires, retrying `hidden-key` refreshes and restores `job-restored`.
    std::thread::sleep(Duration::from_millis(270));
    let refreshed_hit = index
        .lookup_or_seed_checked(&dir, "hidden-key", |_| {
            scan_calls.fetch_add(1, Ordering::SeqCst);
            Ok(ScanSeedResult {
                entries: vec![
                    ("visible-key".to_string(), "job-visible".to_string(), 2),
                    ("hidden-key".to_string(), "job-restored".to_string(), 1),
                ],
                incomplete: false,
                unreadable_io: false,
                ..ScanSeedResult::default()
            })
        })
        .unwrap();
    assert_eq!(refreshed_hit.as_deref(), Some("job-restored"));
    assert_eq!(scan_calls.load(Ordering::SeqCst), 2);

    // Now scan is complete (`incomplete=false`): known hits & misses stay O(1) without re-scanning!
    let visible = index
        .lookup_or_seed_checked(&dir, "visible-key", |_| {
            unreachable!("complete scan hit must stay cached")
        })
        .unwrap();
    assert_eq!(visible.as_deref(), Some("job-visible"));

    let permanent_miss = index
        .lookup_or_seed_checked(&dir, "never-existed", |_| {
            unreachable!("complete scan miss must stay cached")
        })
        .unwrap();
    assert_eq!(permanent_miss, None);
}

#[test]
fn test_pool_constructor_deduplicates_matching_cookie_across_distinct_ids() {
    let acc1 = make_account("id-alpha", "alpha", "cookie-shared");
    let acc2 = make_account("id-beta", "beta", "cookie-shared");
    let acc3 = make_account("id-gamma", "gamma", "cookie-unique");
    let pool = MuseAccountPool::new(vec![acc1, acc2, acc3], 1, 60, 300);
    assert_eq!(pool.account_count(), 2);
}

#[cfg(unix)]
#[test]
fn test_reserve_video_job_preserves_index_entry_on_transient_read_error() {
    use std::os::unix::fs::PermissionsExt;

    let key = format!("vid-transient-err-{}", Uuid::new_v4());
    let job = VideoJobRecord {
        job_id: format!("vid-keep-{}", Uuid::new_v4()),
        owner_id: "default-owner".to_string(),
        model: "muse-video".to_string(),
        requested_model: "muse-video".to_string(),
        prompt: "keep me".to_string(),
        aspect_ratio: "16:9".to_string(),
        duration: 5,
        created_at: 2_000_000_000,
        last_activity_at: 2_000_000_000,
        last_checked_at: Some(2_000_000_000),
        status: "completed".to_string(),
        video_url: "https://cdn.muse.ai/keep.mp4".to_string(),
        submission_key: Some(key.clone()),
        ..VideoJobRecord::default()
    };
    save_video_job(&job).unwrap();

    // Make the persisted job file temporarily unreadable (000 permissions).
    let path = toolcase_gateway::museai::lifecycle::job_file_path(&job.job_id).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    let Err(open_err) = fs::OpenOptions::new().read(true).open(&path) else {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let _ = fs::remove_file(&path);
        return;
    };
    assert_eq!(open_err.kind(), io::ErrorKind::PermissionDenied);

    let mut probe = job.clone();
    probe.job_id = format!("vid-dup-{}", Uuid::new_v4());
    let err = reserve_video_job(&probe).expect_err("read error must propagate without eviction");
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    assert!(
        !toolcase_gateway::museai::lifecycle::job_file_path(&probe.job_id)
            .unwrap()
            .exists(),
        "duplicate replacement must not be created"
    );

    // Restore readable permissions: the preserved index entry resolves the original job cleanly!
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let resolved = reserve_video_job(&probe)
        .unwrap()
        .expect("preserved index entry must resolve original job after transient error clears");
    assert_eq!(resolved.job_id, job.job_id);

    let _ = fs::remove_file(&path);
}

#[test]
fn test_upsert_accounts_rejects_cookie_collision_when_id_matches_other_entry() {
    let work = make_account("work", "Work", "cookie-A");
    let default_acc = make_account("default", "Default", "cookie-B");
    let pool = MuseAccountPool::new(vec![work, default_acc], 1, 60, 300);

    // Updating `default` to `cookie-A` (already owned by `work`) must not create duplicate cookies.
    pool.upsert_accounts(vec![make_account("default", "Default", "cookie-A")]);

    let accounts = pool.accounts();
    assert_eq!(accounts.len(), 2);
    let cookies: std::collections::HashSet<&str> =
        accounts.iter().map(|a| a.cookie.as_str()).collect();
    assert_eq!(cookies.len(), 2);
    assert_eq!(pool.total_capacity(), 2);
    let work_after = accounts.iter().find(|a| a.id == "work").unwrap();
    let default_after = accounts.iter().find(|a| a.id == "default").unwrap();
    assert_eq!(work_after.cookie, "cookie-A");
    assert_eq!(default_after.cookie, "cookie-B");
}

#[test]
fn test_reserve_video_job_evicts_undecodable_json_and_excludes_rejected_id_on_refresh() {
    use std::collections::HashSet;
    use toolcase_gateway::museai::media::ScanSeedResult;

    // 1. Index excludes previously rejected `stale-archive-id` even if an incomplete refresh re-emits it.
    let dir = std::env::temp_dir().join(format!("muse_excl_refresh_{}", Uuid::new_v4()));
    let index = SubmissionKeyIndex::new();
    let mut excluded = HashSet::new();
    let first = index
        .lookup_or_seed_excluding(&dir, "k-refresh", &excluded, |_| {
            Ok(ScanSeedResult {
                entries: vec![("k-refresh".to_string(), "stale-archive-id".to_string(), 2)],
                incomplete: true,
                unreadable_io: true,
                ..ScanSeedResult::default()
            })
        })
        .unwrap();
    assert_eq!(first.as_deref(), Some("stale-archive-id"));

    // Wait past UNREADABLE_REFRESH_INTERVAL, then re-query with excluded set; refresh MUST run and select `active-b-id`.
    excluded.insert("stale-archive-id".to_string());
    index.remove_if_job_id(&dir, Some("k-refresh"), "stale-archive-id");
    std::thread::sleep(Duration::from_millis(270));
    let mut refresh_ran = false;
    let next = index
        .lookup_or_seed_excluding(&dir, "k-refresh", &excluded, |_| {
            refresh_ran = true;
            Ok(ScanSeedResult {
                entries: vec![
                    ("k-refresh".to_string(), "stale-archive-id".to_string(), 2),
                    ("k-refresh".to_string(), "active-b-id".to_string(), 1),
                ],
                incomplete: false,
                unreadable_io: false,
                ..ScanSeedResult::default()
            })
        })
        .unwrap();
    assert!(refresh_ran, "expected incomplete refresh to run");
    assert_eq!(next.as_deref(), Some("active-b-id"));

    // A subsequent lookup without exclusions still finds `stale-archive-id` because exclusions do not poison cache.
    let without_excl = index
        .lookup_or_seed_excluding(&dir, "k-refresh", &HashSet::new(), |_| {
            unreachable!("complete index must stay cached")
        })
        .unwrap();
    assert_eq!(without_excl.as_deref(), Some("stale-archive-id"));

    // 2. End-to-end reserve_video_job: completed job A becomes invalid JSON -> evicts A and finds active job B!
    let key = format!("vid-evict-json-{}", Uuid::new_v4());
    let now = 2_000_000_000u64;
    let job_a = VideoJobRecord {
        job_id: format!("vid-a-{}", Uuid::new_v4()),
        owner_id: "default-owner".to_string(),
        model: "muse-video".to_string(),
        requested_model: "muse-video".to_string(),
        prompt: "p1".to_string(),
        aspect_ratio: "16:9".to_string(),
        duration: 5,
        created_at: now,
        last_activity_at: now,
        last_checked_at: Some(now),
        status: "completed".to_string(),
        video_url: "https://cdn.muse.ai/a.mp4".to_string(),
        submission_key: Some(key.clone()),
        ..VideoJobRecord::default()
    };
    let job_b = VideoJobRecord {
        job_id: format!("vid-b-{}", Uuid::new_v4()),
        owner_id: "default-owner".to_string(),
        model: "muse-video".to_string(),
        requested_model: "muse-video".to_string(),
        prompt: "p1".to_string(),
        aspect_ratio: "16:9".to_string(),
        duration: 5,
        created_at: now,
        last_activity_at: now,
        last_checked_at: Some(now),
        status: "submitting".to_string(),
        submission_key: Some(key.clone()),
        ..VideoJobRecord::default()
    };
    save_video_job(&job_a).unwrap();
    save_video_job(&job_b).unwrap();

    // Corrupt A on disk with syntactically invalid JSON text.
    let path_a = toolcase_gateway::museai::lifecycle::job_file_path(&job_a.job_id).unwrap();
    let path_b = toolcase_gateway::museai::lifecycle::job_file_path(&job_b.job_id).unwrap();
    fs::write(&path_a, "{not valid json").unwrap();

    let mut probe = job_b.clone();
    probe.job_id = format!("vid-new-{}", Uuid::new_v4());
    let resolved = reserve_video_job(&probe)
        .unwrap()
        .expect("must evict undecodable A and find surviving active job B");
    assert_eq!(resolved.job_id, job_b.job_id);

    let _ = fs::remove_file(path_a);
    let _ = fs::remove_file(path_b);
}

#[test]
fn test_is_loopback_url_requires_exact_loopback_host() {
    use toolcase_gateway::museai::transport::is_loopback_url;

    assert!(is_loopback_url("http://127.0.0.1:8080/api/session"));
    assert!(is_loopback_url("https://LOCALHOST:3000/test"));
    assert!(is_loopback_url("http://[::1]:9000/x"));
    assert!(!is_loopback_url("https://localhost.example.com/api"));
    assert!(!is_loopback_url("https://muse.ai/cb?next=http://127.0.0.1"));
}

#[test]
fn test_session_generation_rejects_stale_cache_write_on_notary_token_rotation() {
    let mut acc = make_account("rot-acc", "Rotate", "cookie-stable");
    acc.notary_token = "notary-v1".to_string();

    let pool = MuseAccountPool::new(vec![acc.clone()], 2, 60, 600);
    let lease_v1 = pool.acquire_next_account(&[]).expect("acquire v1 lease");
    let (mut stale_cfg, _) = lease_v1.effective_config(&test_config());
    stale_cfg.museai_ws_url = "wss://old.example.com/ws".to_string();
    stale_cfg.museai_vm_id = "vm-old".to_string();
    stale_cfg.museai_access_token = "acc-v1".to_string();
    stale_cfg.museai_notary_token = "notary-v1".to_string();

    // Rotate notary token under the same cookie + base_url + ID!
    let mut rotated = acc;
    rotated.notary_token = "notary-v2".to_string();
    pool.upsert_accounts(vec![rotated]);

    // Stale v1 write MUST be rejected even though cookie & base_url still match!
    pool.update_session_cache_for_generation(
        "rot-acc",
        Some(lease_v1.session_generation()),
        &stale_cfg,
    );
    assert!(pool.get_fresh_cached_session("rot-acc").is_none());

    // Active lease drop for v1 MUST still decrement its slot because entry identity didn't change.
    drop(lease_v1);
    assert_eq!(pool.total_in_flight(), 0);

    // Current v2 generation write succeeds cleanly.
    let lease_v2 = pool.acquire_next_account(&[]).expect("acquire v2 lease");
    let (mut fresh_cfg, _) = lease_v2.effective_config(&test_config());
    fresh_cfg.museai_ws_url = "wss://new.example.com/ws".to_string();
    fresh_cfg.museai_vm_id = "vm-new".to_string();
    fresh_cfg.museai_access_token = "acc-v2".to_string();
    fresh_cfg.museai_notary_token = "notary-v2".to_string();
    pool.update_session_cache_for_generation(
        "rot-acc",
        Some(lease_v2.session_generation()),
        &fresh_cfg,
    );
    let cached = pool
        .get_fresh_cached_session("rot-acc")
        .expect("current generation write must succeed");
    assert_eq!(cached.notary_token, "notary-v2");
}

#[test]
fn test_pool_constructor_id_reservation_allows_subsequent_row_with_unique_cookie() {
    let r1 = make_account("A", "First", "cookie1");
    let r2_dup_cookie = make_account("B", "DupCookie", "cookie1");
    let r3_valid_b = make_account("B", "ValidB", "cookie2");
    let pool = MuseAccountPool::new(vec![r1, r2_dup_cookie, r3_valid_b], 1, 60, 300);
    let accounts = pool.accounts();
    assert_eq!(accounts.len(), 2);
    assert!(accounts
        .iter()
        .any(|a| a.id == "A" && a.cookie == "cookie1"));
    assert!(accounts
        .iter()
        .any(|a| a.id == "B" && a.cookie == "cookie2"));
}
