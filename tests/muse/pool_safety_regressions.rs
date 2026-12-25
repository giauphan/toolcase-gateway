//! Strict regression tests for account pool lease generation safety, subsecond cooldowns,
//! panic-isolated worker queues, normalized submission-key indexing, and concurrent sync safety.

use super::common::test_config;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use toolcase_gateway::config::ConfigStore;
use toolcase_gateway::museai::accounts::{MuseAccount, MuseAccountPool};
use toolcase_gateway::museai::media::SubmissionKeyIndex;
use toolcase_gateway::museai::queue::MuseJobQueue;
use toolcase_gateway::storage::{DatabaseEngine, SqliteStorage, StorageRepository};

fn sample_account(id: &str, cookie: &str) -> MuseAccount {
    MuseAccount {
        id: id.to_string(),
        label: id.to_string(),
        base_url: "https://muse.ai".to_string(),
        cookie: cookie.to_string(),
        ws_url: "wss://vm-test.metaaivm.com/".to_string(),
        vm_id: "vm-test".to_string(),
        access_token: "tok-test".to_string(),
        notary_token: String::new(),
        proxy_url: None,
        enabled: true,
    }
}

#[test]
fn test_lease_generation_prevents_stale_release_after_remove_and_readd() {
    let pool = MuseAccountPool::new(vec![sample_account("acc-gen", "hatch_sess=g1")], 1, 60, 300);

    let old_lease = pool.acquire_next_account(&[]).expect("old lease");
    assert_eq!(pool.total_in_flight(), 1);

    assert!(pool.remove_account("acc-gen"));
    assert_eq!(
        pool.upsert_accounts(vec![sample_account("acc-gen", "hatch_sess=g2")]),
        1
    );

    let new_lease = pool
        .acquire_next_account(&[])
        .expect("replacement entry lease");
    assert_eq!(pool.total_in_flight(), 1);

    // Dropping the old lease must NOT decrement the replacement entry's in_flight counter.
    drop(old_lease);
    assert_eq!(pool.total_in_flight(), 1);
    assert!(pool.acquire_next_account(&[]).is_none());

    drop(new_lease);
    assert_eq!(pool.total_in_flight(), 0);
}

#[test]
fn test_cookie_match_upsert_preserves_entry_id_and_active_lease_accounting() {
    let pool = MuseAccountPool::new(
        vec![sample_account("acc-cookie", "hatch_sess=shared-secret")],
        1,
        60,
        300,
    );
    let lease = pool.acquire_next_account(&[]).expect("active lease");
    assert_eq!(lease.account_id(), "acc-cookie");
    assert_eq!(pool.total_in_flight(), 1);

    let mut cfg = test_config();
    cfg.museai_cookie = "hatch_sess=shared-secret".to_string();
    pool.upsert_default_from_config(&cfg);

    let accounts = pool.accounts();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].id, "acc-cookie");
    assert_eq!(pool.total_in_flight(), 1);

    drop(lease);
    assert_eq!(pool.total_in_flight(), 0);
}

#[test]
fn test_subsecond_cooldown_reports_on_cooldown_true_until_deadline_expires() {
    let pool = MuseAccountPool::new(vec![sample_account("acc-cd", "hatch_sess=cd")], 1, 1, 300);
    let base = Instant::now();
    let deadline = base + Duration::from_secs(1);
    pool.mark_cooldown_until("acc-cd", deadline, "HTTP 429");

    // Deterministic sub-second check: 200ms after marking (800ms remaining -> as_secs() == 0).
    let pre_exp = pool.summaries_at(base + Duration::from_millis(200));
    assert_eq!(pre_exp.len(), 1);
    assert!(
        pre_exp[0].on_cooldown,
        "account with <1s remaining must still report on_cooldown=true"
    );
    assert_eq!(pre_exp[0].cooldown_remaining_secs, 0);

    // Deterministic post-expiration check: 1ms past deadline -> on_cooldown == false.
    let post_exp = pool.summaries_at(deadline + Duration::from_millis(1));
    assert!(!post_exp[0].on_cooldown);
    assert_eq!(post_exp[0].cooldown_remaining_secs, 0);
}

#[test]
fn test_queue_constructor_propagates_spawn_failure_and_tracks_partial_workers() {
    let all_failed = MuseJobQueue::new_with_preflight(4, 16, |_| {
        Err(io::Error::other("simulated worker spawn failure"))
    });
    assert!(all_failed.is_err());

    let partial = MuseJobQueue::new_with_preflight(4, 16, |idx| {
        if idx < 2 {
            Ok(())
        } else {
            Err(io::Error::other("cap reached"))
        }
    })
    .expect("partial start should keep actual started worker count");
    assert_eq!(partial.worker_count(), 2);
}

#[test]
fn test_queue_isolates_task_panics_and_resets_active_workers() {
    let queue = MuseJobQueue::new(1, 8).unwrap();
    let recovered = Arc::new(AtomicBool::new(false));
    let recovered_flag = Arc::clone(&recovered);

    queue
        .enqueue(|| {
            panic!("simulated job panic");
        })
        .unwrap();

    queue
        .enqueue(move || {
            recovered_flag.store(true, Ordering::Release);
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !recovered.load(Ordering::Acquire) {
        assert!(
            Instant::now() < deadline,
            "follow-up job did not run after panic"
        );
        thread::sleep(Duration::from_millis(10));
    }
    while queue.active_workers() > 0 {
        assert!(
            Instant::now() < deadline,
            "worker active count did not reset to 0 after panic recovery (active={})",
            queue.active_workers()
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn test_submission_key_index_failed_scan_not_cached_and_keys_trimmed() {
    let index = SubmissionKeyIndex::new();
    let dir = PathBuf::from("/tmp/nonexistent-muse-index-test-dir");
    let attempts = AtomicUsize::new(0);

    // 1. Failing seed must propagate Err and leave dir uninitialized so the next call retries.
    let err = index
        .lookup_or_seed(&dir, "k-trim", |_| {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::other("read_dir failed"))
        })
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Other);
    assert_eq!(attempts.load(Ordering::SeqCst), 1);

    let found = index
        .lookup_or_seed(&dir, "  k-trim  ", |_| {
            attempts.fetch_add(1, Ordering::SeqCst);
            // Completed job-1 (priority=2) must not be overwritten by failed job-stale (priority=0).
            Ok(vec![
                ("  k-trim  ".to_string(), "job-1".to_string(), 2),
                ("k-trim".to_string(), "job-stale".to_string(), 0),
            ])
        })
        .unwrap();
    assert_eq!(found.as_deref(), Some("job-1"));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);

    // 2. Insert & remove with padding resolve identically after seeding.
    index.insert(&dir, Some("  k-2 "), "job-2");
    assert_eq!(
        index
            .lookup_or_seed(&dir, "k-2", |_| panic!("already seeded"))
            .unwrap()
            .as_deref(),
        Some("job-2")
    );
    index.remove(&dir, Some(" k-2  "));
    assert_eq!(
        index
            .lookup_or_seed(&dir, "k-2", |_| panic!("already seeded"))
            .unwrap(),
        None
    );
}

#[test]
fn test_concurrent_config_store_sync_preserves_all_added_accounts() {
    let tmp_dir = std::env::temp_dir().join(format!("muse_sync_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let db_path = tmp_dir.join("gateway.db");
    let storage: Arc<dyn StorageRepository> = Arc::new(
        SqliteStorage::open_with_key(
            DatabaseEngine::Sqlite(db_path),
            &tmp_dir,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
        )
        .unwrap(),
    );

    let mut cfg = test_config();
    cfg.museai_cookie.clear();
    cfg.museai_access_token.clear();
    let store = ConfigStore::new_with_limits_config_file_and_storage(
        cfg,
        tmp_dir.join(".env"),
        tmp_dir.join("gateway_config.json"),
        256,
        32 * 1024 * 1024,
        storage.clone(),
    );

    let mut handles = Vec::new();
    for i in 0..4 {
        let s = store.clone();
        handles.push(thread::spawn(move || {
            s.add_muse_accounts(vec![sample_account(
                &format!("sync-acc-{i}"),
                &format!("hatch_sess=sync-ck-{i}"),
            )]);
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let expected_ids: std::collections::BTreeSet<String> =
        (0..4).map(|i| format!("sync-acc-{i}")).collect();
    let pool_ids: std::collections::BTreeSet<String> = store
        .muse_pool()
        .accounts()
        .into_iter()
        .map(|a| a.id)
        .collect();
    let snap_ids: std::collections::BTreeSet<String> = store
        .snapshot()
        .museai_accounts
        .iter()
        .map(|a| a.id.clone())
        .collect();
    let before_rows = storage.get_accounts_by_provider("muse").unwrap();
    let sqlite_ids: std::collections::BTreeSet<String> =
        before_rows.iter().map(|a| a.id.clone()).collect();
    assert_eq!(pool_ids, expected_ids);
    assert_eq!(snap_ids, expected_ids);
    assert_eq!(sqlite_ids, expected_ids);

    // Mismatched provider rows must fail closed before mutating existing SQLite rows.
    let mismatch = storage.save_accounts_for_provider(
        "muse",
        &[toolcase_gateway::storage::StoredAccount {
            id: "bad-prov".to_string(),
            provider: "jev".to_string(),
            key: "k".to_string(),
            label: None,
            is_active: true,
        }],
    );
    assert!(mismatch.is_err());
    let after_rows = storage.get_accounts_by_provider("muse").unwrap();
    let before_pairs: Vec<(String, String, Option<String>, bool)> = before_rows
        .into_iter()
        .map(|a| (a.id, a.key, a.label, a.is_active))
        .collect();
    let after_pairs: Vec<(String, String, Option<String>, bool)> = after_rows
        .into_iter()
        .map(|a| (a.id, a.key, a.label, a.is_active))
        .collect();
    assert_eq!(after_pairs, before_pairs);

    let _ = std::fs::remove_dir_all(tmp_dir);
}

#[test]
fn test_duplicate_image_retry_while_submitting_returns_existing_when_queue_full() {
    struct Release(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
    impl Drop for Release {
        fn drop(&mut self) {
            let (l, c) = &*self.0;
            let mut g = l.lock().unwrap();
            *g = true;
            c.notify_all();
        }
    }

    let queue = MuseJobQueue::new(1, 1).unwrap();
    let cfg = test_config();
    let job_id = format!("img-dup-sub-{}", uuid::Uuid::new_v4());
    let req_bytes = serde_json::to_vec(&serde_json::json!({
        "id": job_id,
        "prompt": "in-flight image",
    }))
    .unwrap();

    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let _release = Release(Arc::clone(&gate));
    let g1 = Arc::clone(&gate);

    let first = toolcase_gateway::museai::image::submit_image_with_completion_and_queue(
        &req_bytes,
        &cfg,
        Some(&queue),
        move |_b, _c, _w| {
            let _ = started_tx.send(());
            let (l, c) = &*g1;
            let mut done = l.lock().unwrap();
            while !*done {
                done = c.wait(done).unwrap();
            }
            Ok(serde_json::json!({"choices":[{"message":{"content":"https://muse.ai/files/ok.png"}}]}).to_string())
        },
    )
    .unwrap();
    assert_eq!(first["status"], "submitting");
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("image worker did not start callback within deadline");

    // Fill the remaining single pending slot on the bounded queue.
    queue.enqueue(|| {}).unwrap();

    // Retrying the same in-flight job while queue is full must return existing in-flight 'processing' state without failing it!
    let retry = toolcase_gateway::museai::image::submit_image_with_completion_and_queue(
        &req_bytes,
        &cfg,
        Some(&queue),
        |_b, _c, _w| panic!("duplicate in-flight submission must not execute"),
    )
    .unwrap();
    assert_eq!(retry["id"], job_id);
    assert_eq!(retry["status"], "processing");
    assert_eq!(
        toolcase_gateway::museai::image::load_image_job(&job_id)
            .unwrap()
            .status,
        "processing"
    );

    drop(_release);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_status = String::from("missing");
    let mut reached_completed = false;
    while Instant::now() < deadline {
        if let Ok(rec) = toolcase_gateway::museai::image::load_image_job(&job_id) {
            last_status = rec.status;
            if last_status == "completed" {
                reached_completed = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    if let Ok(p) = toolcase_gateway::museai::image::lifecycle::image_job_file_path(&job_id) {
        let _ = std::fs::remove_file(p);
    }
    assert!(
        reached_completed,
        "queued image job did not reach completed status in time (last_status={last_status})"
    );
}

#[test]
fn test_approval_required_image_job_can_retry_after_approval() {
    let queue = MuseJobQueue::new(1, 8).unwrap();
    let cfg = test_config();
    let sub_key = format!("sub-appr-{}", uuid::Uuid::new_v4());
    let req_bytes = serde_json::to_vec(&serde_json::json!({
        "prompt": "requires approval first",
        "submission_key": sub_key,
    }))
    .unwrap();

    // 1. First submission fails with MuseApprovalRequired -> saved as 'approval_required'.
    let first = toolcase_gateway::museai::image::submit_image_with_completion_and_queue(
        &req_bytes,
        &cfg,
        Some(&queue),
        |_b, _c, _w| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                toolcase_gateway::museai::MuseApprovalRequired("approval required".to_string()),
            ))
        },
    )
    .unwrap();
    let orig_id = first["id"].as_str().unwrap().to_string();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_approval = false;
    while Instant::now() < deadline {
        if let Ok(rec) = toolcase_gateway::museai::image::load_image_job(&orig_id) {
            if rec.status == "approval_required" {
                saw_approval = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_approval, "first attempt must persist approval_required");

    // 2. Retrying the same submission_key must re-execute under orig_id and reach completed.
    let retry = toolcase_gateway::museai::image::submit_image_with_completion_and_queue(
        &req_bytes,
        &cfg,
        Some(&queue),
        |_b, _c, _w| {
            Ok(serde_json::json!({
                "choices": [{"message": {"content": "https://muse.ai/files/approved.png"}}]
            })
            .to_string())
        },
    )
    .unwrap();
    assert_eq!(retry["id"], orig_id);

    let deadline2 = Instant::now() + Duration::from_secs(5);
    let mut last_status = String::from("missing");
    let mut completed = false;
    while Instant::now() < deadline2 {
        if let Ok(rec) = toolcase_gateway::museai::image::load_image_job(&orig_id) {
            last_status = rec.status;
            if last_status == "completed" {
                completed = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    if let Ok(p) = toolcase_gateway::museai::image::lifecycle::image_job_file_path(&orig_id) {
        let _ = std::fs::remove_file(p);
    }
    assert!(
        completed,
        "retried approval_required image job did not complete (last_status={last_status})"
    );
}

#[test]
fn test_failed_removal_with_in_memory_storage_is_retryable_after_recovery() {
    let tmp_dir = std::env::temp_dir().join(format!("muse_retry_rm_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let cfg_path = tmp_dir.join("gateway_config.json");
    let mem_storage: Arc<dyn StorageRepository> = Arc::new(
        SqliteStorage::open_with_key(
            DatabaseEngine::Sqlite(PathBuf::from(":memory:")),
            &tmp_dir,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
        )
        .unwrap(),
    );

    let mut cfg = test_config();
    cfg.museai_cookie.clear();
    cfg.museai_access_token.clear();
    let store = ConfigStore::new_with_limits_config_file_and_storage(
        cfg,
        tmp_dir.join(".env"),
        cfg_path.clone(),
        64,
        1024 * 1024,
        mem_storage,
    );
    store
        .add_muse_accounts_persisted(vec![
            sample_account("retry-rm", "hatch_sess=r1"),
            sample_account("survivor", "hatch_sess=keep-me"),
        ])
        .unwrap();

    // Block config_file writes by replacing it with a directory; :memory: SQLite is not durable.
    let _ = std::fs::remove_file(&cfg_path);
    std::fs::create_dir_all(&cfg_path).unwrap();

    let err = store.remove_muse_account_persisted("retry-rm").unwrap_err();
    assert!(err.contains("not rolled back"));
    assert_eq!(store.muse_pool().account_count(), 1);
    // Unrelated unknown IDs still return Ok(false) (404), never Ok(true).
    assert!(!store.remove_muse_account_persisted("unrelated-id").unwrap());

    // Recover config_file path and retry removal of 'retry-rm' -> must succeed and survive reload!
    std::fs::remove_dir_all(&cfg_path).unwrap();
    assert!(store.remove_muse_account_persisted("retry-rm").unwrap());
    assert!(cfg_path.is_file());

    let fresh_mem_storage: Arc<dyn StorageRepository> = Arc::new(
        SqliteStorage::open_with_key(
            DatabaseEngine::Sqlite(PathBuf::from(":memory:")),
            &tmp_dir,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
        )
        .unwrap(),
    );
    let mut reload_cfg = test_config();
    reload_cfg.museai_cookie.clear();
    reload_cfg.museai_access_token.clear();
    let reloaded = ConfigStore::new_with_limits_config_file_and_storage(
        reload_cfg,
        tmp_dir.join(".env"),
        cfg_path,
        64,
        1024 * 1024,
        fresh_mem_storage,
    );
    let reloaded_accounts = reloaded.muse_pool().accounts();
    assert!(
        reloaded_accounts.iter().any(|a| a.id == "survivor"),
        "surviving account must be loaded from recovered config"
    );
    assert!(
        reloaded_accounts.iter().all(|a| a.id != "retry-rm"),
        "removed account must stay absent after config reload"
    );

    let _ = std::fs::remove_dir_all(tmp_dir);
}

#[test]
fn test_failed_image_job_reservation_reused_on_retry() {
    let queue = MuseJobQueue::new(1, 8).unwrap();
    let cfg = test_config();
    let sub_key = format!("sub-fail-reuse-{}", uuid::Uuid::new_v4());
    let req_bytes = serde_json::to_vec(&serde_json::json!({
        "prompt": "fails first then retries",
        "submission_key": sub_key,
    }))
    .unwrap();

    // 1. Simulate failed job from rejected enqueue or execution error.
    let first = toolcase_gateway::museai::image::submit_image_with_completion_and_queue(
        &req_bytes,
        &cfg,
        Some(&queue),
        |_b, _c, _w| Err(io::Error::other("simulated upstream failure")),
    )
    .unwrap();
    let orig_id = first["id"].as_str().unwrap().to_string();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_failed = false;
    while Instant::now() < deadline {
        if let Ok(rec) = toolcase_gateway::museai::image::load_image_job(&orig_id) {
            if rec.status == "failed" {
                saw_failed = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_failed, "first attempt must persist failed");

    // Conflicting retry input for the same submission_key must be rejected (AlreadyExists).
    let conflict_req = serde_json::to_vec(&serde_json::json!({
        "prompt": "different conflicting prompt",
        "submission_key": sub_key,
    }))
    .unwrap();
    let conflict_err = toolcase_gateway::museai::image::submit_image_with_completion_and_queue(
        &conflict_req,
        &cfg,
        Some(&queue),
        |_b, _c, _w| panic!("conflicting retry must not execute"),
    )
    .unwrap_err();
    assert_eq!(conflict_err.kind(), io::ErrorKind::AlreadyExists);

    // 2. Identical retry without explicit id must reuse orig_id in response and request_json.
    let callback_job_id = Arc::new(std::sync::Mutex::new(None::<String>));
    let callback_job_id_srv = Arc::clone(&callback_job_id);
    let retry = toolcase_gateway::museai::image::submit_image_with_completion_and_queue(
        &req_bytes,
        &cfg,
        Some(&queue),
        move |b, _c, _w| {
            let parsed: serde_json::Value = serde_json::from_slice(b).unwrap_or_default();
            *callback_job_id_srv
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = parsed["job_id"].as_str().map(str::to_string);
            Ok(serde_json::json!({
                "choices": [{"message": {"content": "https://muse.ai/files/retried.png"}}]
            })
            .to_string())
        },
    )
    .unwrap();
    assert_eq!(retry["id"], orig_id);

    let deadline2 = Instant::now() + Duration::from_secs(5);
    let mut last_status = String::from("missing");
    let mut completed = false;
    while Instant::now() < deadline2 {
        if let Ok(rec) = toolcase_gateway::museai::image::load_image_job(&orig_id) {
            last_status = rec.status;
            if last_status == "completed" {
                completed = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = queue.wait_until_idle(Duration::from_secs(5));
    if let Ok(p) = toolcase_gateway::museai::image::lifecycle::image_job_file_path(&orig_id) {
        let _ = std::fs::remove_file(p);
    }
    assert!(
        completed,
        "retried failed image job did not complete (last_status={last_status})"
    );
    assert_eq!(
        callback_job_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref(),
        Some(orig_id.as_str())
    );
}

#[test]
fn test_invalid_proxy_url_fails_closed() {
    let err = toolcase_gateway::museai::transport::ureq_agent_for_proxy(
        "https://muse.ai/api/session",
        Some("://not-a-valid-proxy"),
    );
    assert!(err.is_err());
    let ok_loopback = toolcase_gateway::museai::transport::ureq_agent_for_proxy(
        "http://127.0.0.1:8080/api/session",
        Some("://not-a-valid-proxy"),
    );
    assert!(ok_loopback.is_ok());
}
