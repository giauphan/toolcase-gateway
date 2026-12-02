//! Focused regressions for index file-version tracking, dangling symlinks, and image reservation recovery.

use std::fs;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

use toolcase_gateway::museai::image::{load_image_job, submit_image_with_completion_and_queue};
use toolcase_gateway::museai::media::{
    scan_dir_submission_keys_checked, submission_status_priority, SubmissionKeyIndex,
};
use toolcase_gateway::museai::queue::MuseJobQueue;
use uuid::Uuid;

use crate::common::test_config;

struct RemoveFileOnDrop(std::path::PathBuf);
impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o644));
        }
        let _ = fs::remove_file(&self.0);
    }
}

struct RemoveDirOnDrop(std::path::PathBuf);
impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn test_image_service_public_reexport_and_retry_created_timestamp_preserved() {
    // Public `image::service::parse_and_validate_image_request` remains importable directly.
    let body = serde_json::to_vec(&serde_json::json!({
        "prompt": "sunlit mountain lake",
        "model": "muse-image",
        "aspect_ratio": "16:9",
        "submission_key": format!("img-retry-ts-{}", Uuid::new_v4())
    }))
    .unwrap();
    let req = toolcase_gateway::museai::image::service::parse_and_validate_image_request(&body)
        .expect("public parser path in image::service must remain intact");
    assert_eq!(req.prompt, "sunlit mountain lake");

    // Failed job keeps its original `created_at` when retried later.
    let sub_key = format!("img-created-preserve-{}", Uuid::new_v4());
    let orig_id = format!("image-{}", Uuid::new_v4());
    let path = toolcase_gateway::museai::image::lifecycle::image_job_file_path(&orig_id).unwrap();
    let _cleanup = RemoveFileOnDrop(path);
    let failed_record = toolcase_gateway::museai::image::ImageJobRecord {
        job_id: orig_id.clone(),
        owner_id: "default-owner".to_string(),
        model: "muse-image".to_string(),
        requested_model: "muse-image".to_string(),
        prompt: "preserve timestamp".to_string(),
        aspect_ratio: "1:1".to_string(),
        thread_id: None,
        requested_thread_id: None,
        created_at: 123_456,
        last_activity_at: 123_456,
        status: "failed".to_string(),
        media_validated: false,
        output_verified: false,
        image_url: String::new(),
        submission_key: Some(sub_key.clone()),
        error: Some("earlier failure".to_string()),
    };
    toolcase_gateway::museai::image::save_image_job(&failed_record).unwrap();

    let queue = MuseJobQueue::new(1, 8).unwrap();
    let retry_body = serde_json::to_vec(&serde_json::json!({
        "prompt": "preserve timestamp",
        "model": "muse-image",
        "aspect_ratio": "1:1",
        "submission_key": sub_key
    }))
    .unwrap();
    let resp = submit_image_with_completion_and_queue(
        &retry_body,
        &test_config(),
        Some(&queue),
        |_b, _cfg, _wait| {
            Ok(serde_json::json!({
                "choices": [{"message": {"content": "https://cdn.muse.ai/retried.png"}}]
            })
            .to_string())
        },
    )
    .unwrap();
    assert_eq!(resp["id"], orig_id);
    assert_eq!(resp["created"], 123_456);
    assert!(queue.wait_until_idle(std::time::Duration::from_secs(5)));
    let persisted = load_image_job(&orig_id).unwrap();
    assert_eq!(persisted.created_at, 123_456);
}

#[test]
fn test_abandoned_image_reservation_reclaimable_when_enqueue_and_status_write_fail() {
    struct ReleaseOnDrop(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let mut released = self.0 .0.lock().unwrap_or_else(|e| e.into_inner());
            *released = true;
            self.0 .1.notify_all();
        }
    }

    let sub_key = format!("img-abandoned-{}", Uuid::new_v4());
    let queue_full = MuseJobQueue::new(1, 1).unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let _release_guard = ReleaseOnDrop(Arc::clone(&gate));
    let gate_worker = Arc::clone(&gate);
    queue_full
        .enqueue(move || {
            let _ = started_tx.send(());
            let mut released = gate_worker.0.lock().unwrap_or_else(|e| e.into_inner());
            while !*released {
                released = gate_worker
                    .1
                    .wait(released)
                    .unwrap_or_else(|e| e.into_inner());
            }
        })
        .unwrap();
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker did not start gate task within deadline");
    // Fill remaining capacity of depth=1 so next enqueue rejects cleanly with WouldBlock.
    queue_full.enqueue(|| {}).unwrap();

    let explicit_id = format!("image-aband-{}", Uuid::new_v4());
    let path =
        toolcase_gateway::museai::image::lifecycle::image_job_file_path(&explicit_id).unwrap();
    let _cleanup = RemoveFileOnDrop(path);
    let req_body = serde_json::to_vec(&serde_json::json!({
        "id": explicit_id,
        "prompt": "abandoned job test",
        "submission_key": sub_key
    }))
    .unwrap();

    let err = submit_image_with_completion_and_queue(
        &req_body,
        &test_config(),
        Some(&queue_full),
        |_, _, _| unreachable!("queued job must not run"),
    )
    .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    drop(_release_guard);
    assert!(queue_full.wait_until_idle(Duration::from_secs(5)));

    let mut stuck = load_image_job(&explicit_id).unwrap();
    stuck.status = "submitting".to_string();
    toolcase_gateway::museai::image::save_image_job(&stuck).unwrap();
    toolcase_gateway::museai::image::lifecycle::mark_image_reservation_abandoned(&explicit_id);

    // Retry with recovered queue executes and completes!
    let recovered_queue = MuseJobQueue::new(1, 4).unwrap();
    let ok_resp = submit_image_with_completion_and_queue(
        &req_body,
        &test_config(),
        Some(&recovered_queue),
        |_, _, _| {
            Ok(serde_json::json!({
                "choices": [{"message": {"content": "https://cdn.muse.ai/recovered.png"}}]
            })
            .to_string())
        },
    )
    .unwrap();
    assert_eq!(ok_resp["status"], "submitting");
    assert!(recovered_queue.wait_until_idle(Duration::from_secs(5)));
    let final_rec = load_image_job(&explicit_id).unwrap();
    assert_eq!(final_rec.status, "completed");
    assert_eq!(final_rec.image_url, "https://cdn.muse.ai/recovered.png");
}

#[cfg(unix)]
#[test]
fn test_scan_dir_skips_dangling_symlink_and_refreshes_repaired_decode_above_active() {
    use std::os::unix::fs::symlink;

    let tmp_dir = std::env::temp_dir().join(format!("muse_symlink_seed_{}", Uuid::new_v4()));
    fs::create_dir_all(&tmp_dir).unwrap();
    let _dir_cleanup = RemoveDirOnDrop(tmp_dir.clone());

    // Create dangling symlink `old.json -> /nonexistent/target.json`
    symlink(
        tmp_dir.join("missing-target.json"),
        tmp_dir.join("old.json"),
    )
    .unwrap();
    // Active job for `k-repair` + malformed completed job `completed.json`
    fs::write(
        tmp_dir.join("active.json"),
        serde_json::json!({
            "job_id": "job-active",
            "status": "submitting",
            "submission_key": "k-repair"
        })
        .to_string(),
    )
    .unwrap();
    let corrupt_path = tmp_dir.join("completed.json");
    fs::write(&corrupt_path, "{corrupt json").unwrap();

    let index = SubmissionKeyIndex::new();
    let seed_fn = |dir: &std::path::Path| {
        scan_dir_submission_keys_checked(dir, |content| {
            let v: serde_json::Value = serde_json::from_str(content).map_err(|_| ())?;
            let id = v.get("job_id").and_then(|s| s.as_str()).ok_or(())?;
            let st = v.get("status").and_then(|s| s.as_str()).ok_or(())?;
            let key = v
                .get("submission_key")
                .and_then(|s| s.as_str())
                .map(str::to_string);
            Ok(Some((key, id.to_string(), submission_status_priority(st))))
        })
    };

    // Unrelated miss MUST return Ok(None) (not WouldBlock!) despite dangling symlink `old.json`!
    assert_eq!(
        index
            .lookup_or_seed_checked(&tmp_dir, "unrelated-key", seed_fn)
            .unwrap(),
        None
    );

    // Initial lookup returns active job before `completed.json` is repaired.
    assert_eq!(
        index
            .lookup_or_seed_checked(&tmp_dir, "k-repair", seed_fn)
            .unwrap()
            .as_deref(),
        Some("job-active")
    );

    // Repair `completed.json` cleanly -> next lookup detects repaired decode file and returns `job-completed`!
    fs::write(
        &corrupt_path,
        serde_json::json!({
            "job_id": "job-completed",
            "status": "completed",
            "submission_key": "k-repair"
        })
        .to_string(),
    )
    .unwrap();
    let upgraded = index
        .lookup_or_seed_checked(&tmp_dir, "k-repair", seed_fn)
        .unwrap();
    assert_eq!(upgraded.as_deref(), Some("job-completed"));
}

#[cfg(unix)]
#[test]
fn test_reserve_video_job_falls_back_to_readable_candidate_when_higher_priority_is_unreadable() {
    use std::os::unix::fs::PermissionsExt;
    use toolcase_gateway::museai::lifecycle::{
        job_file_path, reserve_video_job, save_video_job, VideoJobRecord,
    };

    let key = format!("vid-perm-fallback-{}", Uuid::new_v4());
    let now = 2_000_000_000u64;
    let job_a = VideoJobRecord {
        job_id: format!("vid-unreadable-a-{}", Uuid::new_v4()),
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
        job_id: format!("vid-readable-b-{}", Uuid::new_v4()),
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
    let path_a = job_file_path(&job_a.job_id).unwrap();
    let path_b = job_file_path(&job_b.job_id).unwrap();
    let _cleanup_a = RemoveFileOnDrop(path_a.clone());
    let _cleanup_b = RemoveFileOnDrop(path_b);
    save_video_job(&job_a).unwrap();
    save_video_job(&job_b).unwrap();

    fs::set_permissions(&path_a, fs::Permissions::from_mode(0o000)).unwrap();
    let Err(open_err) = fs::OpenOptions::new().read(true).open(&path_a) else {
        // Runner has CAP_DAC_OVERRIDE / CAP_DAC_READ_SEARCH (e.g. root); skip permission test cleanly.
        return;
    };
    assert_eq!(open_err.kind(), std::io::ErrorKind::PermissionDenied);

    let mut probe = job_b.clone();
    probe.job_id = format!("vid-probe-{}", Uuid::new_v4());
    let resolved = reserve_video_job(&probe)
        .unwrap()
        .expect("must skip unreadable A and return readable B");
    assert_eq!(resolved.job_id, job_b.job_id);
}

#[cfg(unix)]
#[test]
fn test_scan_dir_skips_named_pipe_without_blocking() {
    use std::io::Read;
    use std::process::{Command, Stdio};

    if let Some(child_dir) = std::env::var_os("MUSE_FIFO_SCAN_CHILD_DIR") {
        let dir_path = std::path::Path::new(&child_dir);
        let res = scan_dir_submission_keys_checked(dir_path, |_| Ok(None)).unwrap();
        assert!(!res.unreadable_io);
        assert!(!res.incomplete);
        assert!(res.entries.is_empty());
        // Confirmed non-regular entries must NOT block unrelated submission-key reservations.
        let index = SubmissionKeyIndex::new();
        let miss = index
            .lookup_or_seed_checked(dir_path, "k-unrelated", |d| {
                scan_dir_submission_keys_checked(d, |_| Ok(None))
            })
            .unwrap();
        assert_eq!(miss, None);
        println!("FIFO_CHILD_VERIFIED_OK");
        return;
    }

    let tmp_dir = std::env::temp_dir().join(format!("muse_fifo_seed_{}", Uuid::new_v4()));
    fs::create_dir_all(&tmp_dir).unwrap();
    let _dir_cleanup = RemoveDirOnDrop(tmp_dir.clone());
    let fifo_path = tmp_dir.join("pipe.json");
    let status = Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .expect("mkfifo should run on unix");
    assert!(status.success());

    let exe = std::env::current_exe().expect("resolve current test binary");
    let mut child = Command::new(exe)
        .arg("--exact")
        .arg("index_and_recovery_regressions::test_scan_dir_skips_named_pipe_without_blocking")
        .arg("--nocapture")
        .env("MUSE_FIFO_SCAN_CHILD_DIR", &tmp_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn FIFO scan child process");

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(st) = child.try_wait().expect("poll child exit status") {
            break st;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("scan_dir_submission_keys_checked blocked on named pipe past deadline");
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    let mut out = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut out);
    }
    assert!(
        status.success(),
        "FIFO scan child failed with {status}: {out}"
    );
    assert!(
        out.contains("FIFO_CHILD_VERIFIED_OK"),
        "expected child sentinel output, got: {out}"
    );
}

#[test]
fn test_throttled_decode_probe_does_not_authorize_false_miss_above_probe_cap() {
    use toolcase_gateway::museai::media::ScanSeedResult;

    let tmp_dir = std::env::temp_dir().join(format!("muse_many_corrupt_{}", Uuid::new_v4()));
    fs::create_dir_all(&tmp_dir).unwrap();
    let _dir_cleanup = RemoveDirOnDrop(tmp_dir.clone());
    let mut corrupt_files = Vec::new();
    for i in 0..20 {
        let p = tmp_dir.join(format!("corrupt-{i}.json"));
        fs::write(&p, "{bad").unwrap();
        let ver = fs::metadata(&p)
            .ok()
            .and_then(|m| m.modified().ok().map(|t| (t, m.len())));
        corrupt_files.push((p, ver));
    }

    let index = SubmissionKeyIndex::new();
    // Seed 20 decode failures and a cached hit `"k-hit"` on first lookup -> returns Some("job-hit").
    let first_hit = index
        .lookup_or_seed_checked(&tmp_dir, "k-hit", |_| {
            Ok(ScanSeedResult {
                entries: vec![("k-hit".to_string(), "job-hit".to_string(), 1)],
                incomplete: true,
                unreadable_io: false,
                failed_decode_files: corrupt_files.clone(),
                force_decode_retry: false,
            })
        })
        .unwrap();
    assert_eq!(first_hit.as_deref(), Some("job-hit"));

    // Cached hit runs bounded hit-side probe immediately; this MUST NOT starve the very next miss!
    let warm_hit = index
        .lookup_or_seed_checked(&tmp_dir, "k-hit", |_| {
            unreachable!("hit probe is unchanged")
        })
        .unwrap();
    assert_eq!(warm_hit.as_deref(), Some("job-hit"));

    // First miss (`k-miss-2`) within 100ms of hit-side probe runs exhaustive probe cleanly -> Ok(None).
    let miss = index
        .lookup_or_seed_checked(&tmp_dir, "k-miss-2", |_| {
            Ok(ScanSeedResult {
                entries: Vec::new(),
                incomplete: true,
                unreadable_io: false,
                failed_decode_files: corrupt_files.clone(),
                force_decode_retry: false,
            })
        })
        .unwrap();
    assert_eq!(miss, None);

    // Immediate second miss (`k-miss-3`) within 100ms of the exhaustive miss probe MUST fail closed with WouldBlock.
    let throttled_err = index
        .lookup_or_seed_checked(&tmp_dir, "k-miss-3", |_| {
            Ok(ScanSeedResult {
                entries: Vec::new(),
                incomplete: true,
                unreadable_io: false,
                failed_decode_files: corrupt_files.clone(),
                force_decode_retry: false,
            })
        })
        .expect_err("throttled miss with >16 corrupt files must not return false Ok(None)");
    assert_eq!(throttled_err.kind(), std::io::ErrorKind::WouldBlock);
}

#[test]
fn test_queue_resize_spawn_failure_sets_pending_recovery_and_restores_workers() {
    use std::sync::atomic::{AtomicBool, Ordering};

    // Zero-worker startup failure must still fail closed on `new_with_shared_preflight`.
    let always_fail = MuseJobQueue::new_with_shared_preflight(4, 32, |_| {
        Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "simulated startup exhaustion",
        ))
    });
    assert!(always_fail.is_err());

    // Start cleanly with 4 workers, then simulate transient spawn pressure during shrink -> restore resize.
    let fail_spawns = Arc::new(AtomicBool::new(false));
    let fail_spawns_hook = Arc::clone(&fail_spawns);
    let queue = MuseJobQueue::new_with_shared_preflight(4, 32, move |_| {
        if fail_spawns_hook.load(Ordering::Acquire) {
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "simulated transient thread pressure",
            ))
        } else {
            Ok(())
        }
    })
    .unwrap();
    assert_eq!(queue.worker_count(), 4);

    fail_spawns.store(true, Ordering::Release);
    queue.update_limits(1, 32);
    // Restore target to 4 BEFORE retiring workers finish exiting!
    queue.update_limits(4, 32);

    // Wait until the 3 retiring workers exit under transient spawn pressure -> queue drops to 1 worker.
    let settle_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while queue.worker_count() > 1 && std::time::Instant::now() < settle_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(queue.worker_count(), 1);

    // Clear thread pressure and allow recovery backoff (500ms) to elapse, then enqueue -> recovers to 4!
    fail_spawns.store(false, Ordering::Release);
    std::thread::sleep(Duration::from_millis(550));
    let executed = Arc::new(AtomicBool::new(false));
    let executed_flag = Arc::clone(&executed);
    queue
        .enqueue(move || {
            executed_flag.store(true, Ordering::Release);
        })
        .unwrap();
    assert!(queue.wait_until_idle(Duration::from_secs(5)));
    assert!(executed.load(Ordering::Acquire));
    assert_eq!(queue.worker_count(), 4);
}

#[test]
fn test_image_retry_binds_requested_thread_id_and_distinguishes_muse_assigned_thread() {
    use toolcase_gateway::museai::image::lifecycle::{
        image_job_file_path, save_image_job, update_image_job_with_thread, ImageJobRecord,
    };

    // 1. Original job requested on T1 with approval_required must reject retry on T2 or omitted thread.
    let t1 = Uuid::new_v4().to_string();
    let t2 = Uuid::new_v4().to_string();
    let key_bound = format!("img-thread-bind-{}", Uuid::new_v4());
    let id_bound = format!("image-{}", Uuid::new_v4());
    let _clean_bound = RemoveFileOnDrop(image_job_file_path(&id_bound).unwrap());
    save_image_job(&ImageJobRecord {
        job_id: id_bound.clone(),
        owner_id: "default-owner".to_string(),
        model: "muse-image".to_string(),
        requested_model: "muse-image".to_string(),
        prompt: "draw thread bound".to_string(),
        aspect_ratio: "1:1".to_string(),
        thread_id: Some(t1.clone()),
        requested_thread_id: Some(t1.clone()),
        created_at: 100,
        last_activity_at: 100,
        status: "approval_required".to_string(),
        submission_key: Some(key_bound.clone()),
        ..ImageJobRecord::default()
    })
    .unwrap();

    let queue = MuseJobQueue::new(1, 8).unwrap();
    let mismatch_t2 = serde_json::to_vec(&serde_json::json!({
        "prompt": "draw thread bound",
        "model": "muse-image",
        "aspect_ratio": "1:1",
        "thread_id": t2,
        "submission_key": key_bound
    }))
    .unwrap();
    let err_t2 = submit_image_with_completion_and_queue(
        &mismatch_t2,
        &test_config(),
        Some(&queue),
        |_, _, _| unreachable!("mismatched thread_id T2 must not execute"),
    )
    .unwrap_err();
    assert_eq!(err_t2.kind(), std::io::ErrorKind::AlreadyExists);

    let mismatch_none = serde_json::to_vec(&serde_json::json!({
        "prompt": "draw thread bound",
        "model": "muse-image",
        "aspect_ratio": "1:1",
        "submission_key": key_bound
    }))
    .unwrap();
    let err_none = submit_image_with_completion_and_queue(
        &mismatch_none,
        &test_config(),
        Some(&queue),
        |_, _, _| unreachable!("omitted thread_id when original requested T1 must not execute"),
    )
    .unwrap_err();
    assert_eq!(err_none.kind(), std::io::ErrorKind::AlreadyExists);

    let same_t1 = serde_json::to_vec(&serde_json::json!({
        "prompt": "draw thread bound",
        "model": "muse-image",
        "aspect_ratio": "1:1",
        "thread_id": format!("thread_{t1}"),
        "submission_key": key_bound
    }))
    .unwrap();
    let ok_t1 = submit_image_with_completion_and_queue(
        &same_t1,
        &test_config(),
        Some(&queue),
        |_, _, _| {
            Ok(serde_json::json!({
                "choices": [{"message": {"content": "https://cdn.muse.ai/t1.png"}}]
            })
            .to_string())
        },
    )
    .unwrap();
    assert_eq!(ok_t1["id"], id_bound);
    assert!(queue.wait_until_idle(Duration::from_secs(5)));

    // 2. Omitted requested_thread_id remains retryable without a thread_id even after Muse assigns `thread_id`.
    let key_auto = format!("img-thread-auto-{}", Uuid::new_v4());
    let init_auto = serde_json::to_vec(&serde_json::json!({
        "prompt": "auto assigned thread",
        "model": "muse-image",
        "aspect_ratio": "1:1",
        "submission_key": key_auto
    }))
    .unwrap();
    let first = submit_image_with_completion_and_queue(
        &init_auto,
        &test_config(),
        Some(&queue),
        |_, _, _| Err(std::io::Error::other("upstream fail before image")),
    )
    .unwrap();
    let auto_id = first["id"].as_str().unwrap().to_string();
    let _clean_auto = RemoveFileOnDrop(image_job_file_path(&auto_id).unwrap());
    assert!(queue.wait_until_idle(Duration::from_secs(5)));
    let muse_assigned_tid = Uuid::new_v4().to_string();
    update_image_job_with_thread(
        &auto_id,
        "failed",
        None,
        Some(&muse_assigned_tid),
        Some("failed after thread assigned"),
    )
    .unwrap();

    // Retry omitting thread_id STILL succeeds even though existing.thread_id is `Some(muse_assigned_tid)`.
    let retry_auto = submit_image_with_completion_and_queue(
        &init_auto,
        &test_config(),
        Some(&queue),
        |_, _, _| {
            Ok(serde_json::json!({
                "choices": [{"message": {"content": "https://cdn.muse.ai/auto.png"}}]
            })
            .to_string())
        },
    )
    .unwrap();
    assert_eq!(retry_auto["id"], auto_id);
    assert!(queue.wait_until_idle(Duration::from_secs(5)));

    // Explicitly switching thread_id after Muse assignment still fails closed once set failed again.
    update_image_job_with_thread(&auto_id, "failed", None, None, Some("err")).unwrap();
    let conflict_auto = serde_json::to_vec(&serde_json::json!({
        "prompt": "auto assigned thread",
        "model": "muse-image",
        "aspect_ratio": "1:1",
        "thread_id": muse_assigned_tid,
        "submission_key": key_auto
    }))
    .unwrap();
    let err_conflict = submit_image_with_completion_and_queue(
        &conflict_auto,
        &test_config(),
        Some(&queue),
        |_, _, _| unreachable!("omitted requested_thread_id != explicit thread_id"),
    )
    .unwrap_err();
    assert_eq!(err_conflict.kind(), std::io::ErrorKind::AlreadyExists);
}

#[test]
fn test_try_claim_retryable_image_job_keeps_abandonment_marker_on_save_failure() {
    use toolcase_gateway::museai::image::lifecycle::{
        image_job_file_path, is_image_reservation_abandoned,
        mark_image_abandoned_marker_only_for_test, save_image_job, try_claim_retryable_image_job,
        ImageJobRecord,
    };

    let job_id = format!("image-keep-mark-{}", Uuid::new_v4());
    let path = image_job_file_path(&job_id).unwrap();
    let tmp_blocker = path.with_extension("tmp");
    let _clean_job = RemoveFileOnDrop(path);
    let _clean_tmp = RemoveDirOnDrop(tmp_blocker.clone());

    save_image_job(&ImageJobRecord {
        job_id: job_id.clone(),
        owner_id: "default-owner".to_string(),
        model: "muse-image".to_string(),
        requested_model: "muse-image".to_string(),
        prompt: "keep marker".to_string(),
        aspect_ratio: "1:1".to_string(),
        status: "submitting".to_string(),
        ..ImageJobRecord::default()
    })
    .unwrap();

    mark_image_abandoned_marker_only_for_test(&job_id);
    assert!(is_image_reservation_abandoned(&job_id));

    // Blocking `.tmp` with a directory causes `save_image_job` inside `try_claim_retryable_image_job`
    // to fail safely without removing the abandonment marker.
    fs::create_dir_all(&tmp_blocker).unwrap();
    let err = try_claim_retryable_image_job(&job_id)
        .expect_err("directory at .tmp path must fail save_image_job");
    assert!(!err.to_string().is_empty());
    assert!(
        is_image_reservation_abandoned(&job_id),
        "abandonment marker must stay set when retry claim save fails"
    );

    fs::remove_dir_all(&tmp_blocker).unwrap();
    let claimed = try_claim_retryable_image_job(&job_id).unwrap();
    assert!(claimed.is_none(), "recovered save must claim retry");
    assert!(
        !is_image_reservation_abandoned(&job_id),
        "abandonment marker must be cleared once retry claim save succeeds"
    );
}
