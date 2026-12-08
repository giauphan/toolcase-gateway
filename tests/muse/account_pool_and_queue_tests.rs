//! Tests for Muse multi-account round-robin pool, session bootstrap caching,
//! bounded job queue (1,000-request burst), O(1) deduplication, and streaming media.

use super::common::*;
use std::io::Write;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

struct MockServerHandle {
    shutdown: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl MockServerHandle {
    fn stop(mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.join.take() {
            handle.join().unwrap();
        }
    }
}

impl Drop for MockServerHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_mock_muse_http_server<F>(
    listener: TcpListener,
    max_accepts: usize,
    mut handler: F,
) -> MockServerHandle
where
    F: FnMut(&str) -> (&'static str, String) + Send + 'static,
{
    listener.set_nonblocking(true).unwrap();
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_srv = Arc::clone(&shutdown);
    let handle = thread::spawn(move || {
        let mut accepted = 0usize;
        while !shutdown_srv.load(Ordering::Acquire) && accepted < max_accepts {
            match listener.accept() {
                Ok((mut sock, _)) => {
                    accepted += 1;
                    let _ = sock.set_nonblocking(false);
                    let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
                    let path = match toolcase_gateway::http::read_request(&mut sock) {
                        Ok(req) => req.path,
                        Err(_) => continue,
                    };
                    let (status, body) = handler(&path);
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes());
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    MockServerHandle {
        shutdown,
        join: Some(handle),
    }
}
use toolcase_gateway::museai::accounts::{MuseAccount, MuseAccountPool};
use toolcase_gateway::museai::image::{load_image_job, submit_image_with_completion_and_queue};
use toolcase_gateway::museai::lifecycle::load_video_job;
use toolcase_gateway::museai::queue::MuseJobQueue;
use toolcase_gateway::museai::session::bootstrap_museai_config_cached;
use toolcase_gateway::museai::threads::{lookup_thread_account, register_thread_with_account};
use toolcase_gateway::museai::video::submit_video_with_completion_and_queue;

fn make_account(id: &str, label: &str, cookie: &str) -> MuseAccount {
    MuseAccount {
        id: id.to_string(),
        label: label.to_string(),
        base_url: "https://muse.ai".to_string(),
        cookie: cookie.to_string(),
        ws_url: format!("wss://{id}.metaaivm.com/"),
        vm_id: format!("vm-{id}"),
        access_token: format!("tok-{id}"),
        notary_token: String::new(),
        proxy_url: None,
        enabled: true,
    }
}

#[test]
fn test_muse_account_pool_round_robin_and_concurrency_cap() {
    let accounts = vec![
        make_account("acc-1", "Account 1", "hatch_sess=c1"),
        make_account("acc-2", "Account 2", "hatch_sess=c2"),
        make_account("acc-3", "Account 3", "hatch_sess=c3"),
    ];
    let pool = MuseAccountPool::new(accounts, 2, 60, 300);

    assert_eq!(pool.account_count(), 3);
    assert_eq!(pool.healthy_account_count(), 3);
    assert_eq!(pool.total_capacity(), 6);

    // First 3 acquisitions rotate round-robin across all 3 accounts
    let l1 = pool.acquire_next_account(&[]).expect("lease 1");
    let l2 = pool.acquire_next_account(&[]).expect("lease 2");
    let l3 = pool.acquire_next_account(&[]).expect("lease 3");
    let first_round = vec![
        l1.account_id().to_string(),
        l2.account_id().to_string(),
        l3.account_id().to_string(),
    ];
    assert_eq!(first_round, vec!["acc-1", "acc-2", "acc-3"]);

    // Second wave acquires slots 2/2 per account
    let l4 = pool.acquire_next_account(&[]).expect("lease 4");
    let l5 = pool.acquire_next_account(&[]).expect("lease 5");
    let l6 = pool.acquire_next_account(&[]).expect("lease 6");
    assert_eq!(pool.total_in_flight(), 6);
    let mut per_acc = std::collections::HashMap::new();
    for lease in [&l1, &l2, &l3, &l4, &l5, &l6] {
        *per_acc
            .entry(lease.account_id().to_string())
            .or_insert(0usize) += 1;
    }
    assert_eq!(per_acc.get("acc-1").copied(), Some(2));
    assert_eq!(per_acc.get("acc-2").copied(), Some(2));
    assert_eq!(per_acc.get("acc-3").copied(), Some(2));

    // 7th acquisition must fail-closed because all 3 accounts are at 2/2 concurrency
    assert!(pool.acquire_next_account(&[]).is_none());

    // Dropping one lease immediately frees a slot
    drop(l1);
    assert_eq!(pool.total_in_flight(), 5);
    let l7 = pool.acquire_next_account(&[]).expect("lease 7 after drop");
    assert_eq!(l7.account_id(), "acc-1");

    drop((l2, l3, l4, l5, l6, l7));
    assert_eq!(pool.total_in_flight(), 0);
}

#[test]
fn test_muse_account_pool_prefers_idle_account_over_busy_cursor() {
    let accounts = vec![
        make_account("acc-a", "A", "hatch_sess=ca"),
        make_account("acc-b", "B", "hatch_sess=cb"),
    ];
    let pool = MuseAccountPool::new(accounts, 3, 120, 300);

    // 1. Acquire acc-a (long-running job, kept active) and acc-b (short job, dropped immediately).
    let long_a = pool.acquire_next_account(&[]).expect("lease acc-a");
    assert_eq!(long_a.account_id(), "acc-a");
    let short_b = pool.acquire_next_account(&[]).expect("lease acc-b");
    assert_eq!(short_b.account_id(), "acc-b");
    drop(short_b);

    // Now RR cursor is back at acc-a (in_flight=1), while acc-b is idle (in_flight=0).
    // Intelligent least-loaded round-robin MUST pick idle acc-b instead of piling onto busy acc-a.
    let next = pool
        .acquire_next_account(&[])
        .expect("should prefer idle acc-b");
    assert_eq!(next.account_id(), "acc-b");

    drop((long_a, next));
    assert_eq!(pool.total_in_flight(), 0);
}

#[test]
fn test_muse_account_apply_to_config_isolates_ws_url_and_vm_id_per_account() {
    let mut base = test_config();
    base.museai_ws_url = "wss://account-1-vm.metaaivm.com/".to_string();
    base.museai_vm_id = "account-1-vm".to_string();

    // Cookie-only second account must NOT inherit account-1's ws_url or vm_id
    let mut cookie_only_acc2 = make_account("acc-2", "Account 2", "hatch_sess=c2");
    cookie_only_acc2.ws_url.clear();
    cookie_only_acc2.vm_id.clear();
    let effective2 = cookie_only_acc2.apply_to_config(&base);
    assert_eq!(effective2.museai_cookie, "hatch_sess=c2");
    assert_eq!(effective2.museai_ws_url, "");
    assert_eq!(effective2.museai_vm_id, "");

    // Account with its own explicit ws_url & vm_id keeps its own distinct values
    let mut explicit_acc3 = make_account("acc-3", "Account 3", "hatch_sess=c3");
    explicit_acc3.ws_url = "wss://account-3-vm.metaaivm.com/".to_string();
    explicit_acc3.vm_id = "account-3-vm".to_string();
    let effective3 = explicit_acc3.apply_to_config(&base);
    assert_eq!(effective3.museai_ws_url, "wss://account-3-vm.metaaivm.com/");
    assert_eq!(effective3.museai_vm_id, "account-3-vm");
}

#[test]
fn test_muse_account_pool_cooldown_and_failover() {
    let accounts = vec![
        make_account("acc-a", "A", "hatch_sess=ca"),
        make_account("acc-b", "B", "hatch_sess=cb"),
    ];
    let pool = MuseAccountPool::new(accounts, 2, 120, 300);

    pool.mark_cooldown("acc-a", "HTTP 401 expired");
    assert_eq!(pool.healthy_account_count(), 1);
    assert_eq!(pool.cooldown_count(), 1);

    let l1 = pool.acquire_next_account(&[]).expect("should pick acc-b");
    let l2 = pool
        .acquire_next_account(&[])
        .expect("should pick acc-b again");
    assert_eq!(l1.account_id(), "acc-b");
    assert_eq!(l2.account_id(), "acc-b");
    assert!(pool.acquire_next_account(&[]).is_none());

    drop((l1, l2));
    pool.clear_cooldown(Some("acc-a"));
    assert_eq!(pool.healthy_account_count(), 2);
    assert_eq!(pool.cooldown_count(), 0);
}

#[test]
fn test_muse_account_pool_legacy_single_account_fallback() {
    let mut cfg = test_config();
    cfg.museai_cookie = "hatch_sess=legacy-cookie".to_string();
    cfg.museai_vm_id = "legacy-vm-1".to_string();
    cfg.museai_ws_url = "wss://legacy-vm-1.metaaivm.com/".to_string();

    let pool = MuseAccountPool::from_config(&cfg);
    assert_eq!(pool.account_count(), 1);
    let lease = pool.acquire_next_account(&[]).expect("default account");
    assert_eq!(lease.account_id(), "default");
    assert_eq!(lease.account().cookie, "hatch_sess=legacy-cookie");
}

#[test]
fn test_muse_session_cache_skips_redundant_bootstrap_calls() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let total_hits = Arc::new(AtomicUsize::new(0));
    let auth_hits = Arc::new(AtomicUsize::new(0));
    let session_hits = Arc::new(AtomicUsize::new(0));
    let total_hits_srv = Arc::clone(&total_hits);
    let auth_hits_srv = Arc::clone(&auth_hits);
    let session_hits_srv = Arc::clone(&session_hits);

    let server = spawn_mock_muse_http_server(listener, 16, move |path| {
        total_hits_srv.fetch_add(1, Ordering::SeqCst);
        if path.contains("/api/auth/check") {
            auth_hits_srv.fetch_add(1, Ordering::SeqCst);
            (
                "200 OK",
                r#"{"ok":true,"access_token":"cached-access-tok"}"#.to_string(),
            )
        } else if path.contains("/api/hatch/token") {
            (
                "200 OK",
                r#"{"token":"cached-access-tok","notary_token":"cached-notary-tok"}"#.to_string(),
            )
        } else if path.contains("/api/session") {
            session_hits_srv.fetch_add(1, Ordering::SeqCst);
            (
                "200 OK",
                r#"{"status":"assigned","vm_id":"vm-cached-99","endpoint_url":"wss://vm-cached-99.metaaivm.com/","vm_state":"RUNNING"}"#.to_string(),
            )
        } else {
            ("200 OK", r#"{"status":"ok"}"#.to_string())
        }
    });

    let mut cfg = test_config();
    cfg.museai_base_url = format!("http://127.0.0.1:{port}");
    cfg.museai_cookie = "hatch_sess=test-cache".to_string();
    cfg.museai_vm_id = String::new();
    cfg.museai_ws_url = String::new();
    cfg.museai_access_token = String::new();

    let acc = MuseAccount {
        id: "acc-cache".to_string(),
        label: "cache-test".to_string(),
        base_url: cfg.museai_base_url.clone(),
        cookie: cfg.museai_cookie.clone(),
        ws_url: String::new(),
        vm_id: String::new(),
        access_token: String::new(),
        notary_token: String::new(),
        proxy_url: None,
        enabled: true,
    };
    let pool = MuseAccountPool::new(vec![acc.clone()], 2, 60, 300);

    // 1st call: cold bootstrap -> hits mock server
    let (res1, hit1) =
        bootstrap_museai_config_cached(&cfg, Some(&pool), Some("acc-cache"), false).unwrap();
    assert!(!hit1);
    assert_eq!(res1.museai_access_token, "cached-access-tok");
    assert_eq!(res1.museai_vm_id, "vm-cached-99");
    assert_eq!(auth_hits.load(Ordering::SeqCst), 1);
    assert_eq!(session_hits.load(Ordering::SeqCst), 1);

    // 2nd call: warm cache -> 0 HTTP requests!
    let hits_before_warm = total_hits.load(Ordering::SeqCst);
    let (res2, hit2) =
        bootstrap_museai_config_cached(&cfg, Some(&pool), Some("acc-cache"), false).unwrap();
    assert!(hit2);
    assert_eq!(res2.museai_access_token, "cached-access-tok");
    assert_eq!(res2.museai_vm_id, "vm-cached-99");
    assert_eq!(total_hits.load(Ordering::SeqCst), hits_before_warm);
    assert_eq!(auth_hits.load(Ordering::SeqCst), 1);
    assert_eq!(session_hits.load(Ordering::SeqCst), 1);

    // 3rd call: invalidated / force_refresh -> hits mock server again
    pool.invalidate_session_cache("acc-cache");
    let (_res3, hit3) =
        bootstrap_museai_config_cached(&cfg, Some(&pool), Some("acc-cache"), false).unwrap();
    assert!(!hit3);
    assert_eq!(auth_hits.load(Ordering::SeqCst), 2);
    assert_eq!(session_hits.load(Ordering::SeqCst), 2);

    server.stop();
}

#[test]
fn test_muse_thread_account_affinity_persistence() {
    let tid = format!("thread-affinity-{}", uuid::Uuid::new_v4());
    let mut cfg = test_config();
    cfg.museai_thread_retention_secs = 3600;
    register_thread_with_account(
        tid.clone(),
        "https://muse.ai".to_string(),
        cfg,
        Some("acc-owner-77".to_string()),
    );

    assert_eq!(lookup_thread_account(&tid).as_deref(), Some("acc-owner-77"));

    // Clear in-memory tracked list and verify lookup falls back to persisted JSON on disk
    if let Ok(mut list) = tracked_threads().lock() {
        list.retain(|t| t.id != tid);
    }
    assert_eq!(lookup_thread_account(&tid).as_deref(), Some("acc-owner-77"));

    toolcase_gateway::museai::threads::unregister_thread(&tid);
}

#[test]
fn test_muse_job_queue_1000_burst_video_and_image_with_submission_key_dedup() {
    let queue = MuseJobQueue::new(16, 1500).unwrap();
    let cfg = test_config();
    let active_now = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let completed_count = Arc::new(AtomicUsize::new(0));

    let batch_prefix = format!("burst-{}", uuid::Uuid::new_v4());
    let mut video_ids = Vec::with_capacity(500);
    let mut image_ids = Vec::with_capacity(500);

    let started = Instant::now();
    for i in 0..500 {
        let vid_id = format!("vid-{batch_prefix}-{i}");
        let vid_key = format!("vkey-{batch_prefix}-{i}");
        let v_req = serde_json::json!({
            "id": vid_id,
            "prompt": format!("video burst {i}"),
            "submission_key": vid_key,
        });
        let active_c = Arc::clone(&active_now);
        let max_c = Arc::clone(&max_active);
        let done_c = Arc::clone(&completed_count);
        let v_resp = submit_video_with_completion_and_queue(
            &serde_json::to_vec(&v_req).unwrap(),
            &cfg,
            Some(&queue),
            move |_body, _cfg, _wait| {
                let cur = active_c.fetch_add(1, Ordering::AcqRel) + 1;
                max_c.fetch_max(cur, Ordering::AcqRel);
                thread::sleep(Duration::from_millis(1));
                active_c.fetch_sub(1, Ordering::AcqRel);
                done_c.fetch_add(1, Ordering::AcqRel);
                Ok(serde_json::json!({
                    "choices": [{"message": {"content": "https://muse.ai/files/burst.mp4"}}]
                })
                .to_string())
            },
        )
        .unwrap();
        assert_eq!(v_resp["status"], "submitting");
        video_ids.push((vid_id, vid_key));

        let img_id = format!("img-{batch_prefix}-{i}");
        let img_key = format!("ikey-{batch_prefix}-{i}");
        let i_req = serde_json::json!({
            "id": img_id,
            "prompt": format!("image burst {i}"),
            "submission_key": img_key,
        });
        let active_c2 = Arc::clone(&active_now);
        let max_c2 = Arc::clone(&max_active);
        let done_c2 = Arc::clone(&completed_count);
        let i_resp = submit_image_with_completion_and_queue(
            &serde_json::to_vec(&i_req).unwrap(),
            &cfg,
            Some(&queue),
            move |_body, _cfg, _wait| {
                let cur = active_c2.fetch_add(1, Ordering::AcqRel) + 1;
                max_c2.fetch_max(cur, Ordering::AcqRel);
                thread::sleep(Duration::from_millis(1));
                active_c2.fetch_sub(1, Ordering::AcqRel);
                done_c2.fetch_add(1, Ordering::AcqRel);
                Ok(serde_json::json!({
                    "choices": [{"message": {"content": "https://muse.ai/files/burst.png"}}]
                })
                .to_string())
            },
        )
        .unwrap();
        assert_eq!(i_resp["status"], "submitting");
        image_ids.push((img_id, img_key));
    }
    let _enqueue_elapsed = started.elapsed();

    // Wait for all 1,000 queued jobs to finish
    let deadline = Instant::now() + Duration::from_secs(20);
    while completed_count.load(Ordering::Acquire) < 1000 {
        assert!(
            Instant::now() < deadline,
            "1,000-job burst did not drain in time (completed={})",
            completed_count.load(Ordering::Acquire)
        );
        thread::sleep(Duration::from_millis(20));
    }

    assert!(
        max_active.load(Ordering::Acquire) <= 16,
        "concurrency exceeded bounded worker cap: {}",
        max_active.load(Ordering::Acquire)
    );

    // Wait until every persisted job file reaches a successful terminal status.
    let persist_deadline = Instant::now() + Duration::from_secs(20);
    for (vid_id, _) in &video_ids {
        loop {
            if let Ok(rec) = load_video_job(vid_id) {
                if rec.status == "artifact_reported" || rec.status == "completed" {
                    break;
                }
                assert_ne!(
                    rec.status, "failed",
                    "burst video job {vid_id} unexpectedly failed: {:?}",
                    rec.error
                );
            }
            assert!(
                Instant::now() < persist_deadline,
                "timed out waiting for persisted video job {vid_id}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
    for (img_id, _) in &image_ids {
        loop {
            if let Ok(rec) = load_image_job(img_id) {
                if rec.status == "completed" {
                    break;
                }
                assert_ne!(
                    rec.status, "failed",
                    "burst image job {img_id} unexpectedly failed: {:?}",
                    rec.error
                );
            }
            assert!(
                Instant::now() < persist_deadline,
                "timed out waiting for persisted image job {img_id}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    let (sample_vid_id, sample_vid_key) = &video_ids[499];
    let dup_vid = serde_json::json!({
        "prompt": "duplicate submission",
        "submission_key": sample_vid_key,
    });
    let dup_vid_invocations = Arc::new(AtomicUsize::new(0));
    let dup_vid_invocations_srv = Arc::clone(&dup_vid_invocations);
    let dup_v_resp = submit_video_with_completion_and_queue(
        &serde_json::to_vec(&dup_vid).unwrap(),
        &cfg,
        Some(&queue),
        move |_b, _c, _w| {
            dup_vid_invocations_srv.fetch_add(1, Ordering::SeqCst);
            Ok("{}".to_string())
        },
    )
    .unwrap();
    assert_eq!(dup_v_resp["id"], *sample_vid_id);

    let (sample_img_id, sample_img_key) = &image_ids[499];
    let dup_img = serde_json::json!({
        "prompt": "image burst 499",
        "submission_key": sample_img_key,
    });
    let dup_img_invocations = Arc::new(AtomicUsize::new(0));
    let dup_img_invocations_srv = Arc::clone(&dup_img_invocations);
    let dup_i_resp = submit_image_with_completion_and_queue(
        &serde_json::to_vec(&dup_img).unwrap(),
        &cfg,
        Some(&queue),
        move |_b, _c, _w| {
            dup_img_invocations_srv.fetch_add(1, Ordering::SeqCst);
            Ok("{}".to_string())
        },
    )
    .unwrap();
    assert_eq!(dup_i_resp["id"], *sample_img_id);

    assert!(
        queue.wait_until_idle(Duration::from_secs(5)),
        "queue did not drain before asserting duplicate callbacks"
    );
    assert_eq!(dup_vid_invocations.load(Ordering::SeqCst), 0);
    assert_eq!(dup_img_invocations.load(Ordering::SeqCst), 0);

    // Spot check persisted states and clean up burst files
    assert_eq!(
        load_video_job(sample_vid_id).unwrap().status,
        "artifact_reported"
    );
    assert_eq!(load_image_job(sample_img_id).unwrap().status, "completed");

    for (vid_id, _) in &video_ids {
        if let Ok(p) = toolcase_gateway::museai::lifecycle::job_file_path(vid_id) {
            let _ = std::fs::remove_file(p);
        }
    }
    for (img_id, _) in &image_ids {
        if let Ok(p) = toolcase_gateway::museai::image::lifecycle::image_job_file_path(img_id) {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[test]
fn test_muse_job_queue_backpressure_when_full() {
    struct ReleaseOnDrop(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let (lock, cvar) = &*self.0;
            let mut released = lock.lock().unwrap();
            *released = true;
            cvar.notify_all();
        }
    }

    let queue = MuseJobQueue::new(1, 1).unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let release_guard = ReleaseOnDrop(Arc::clone(&release));

    let r1 = Arc::clone(&release);
    queue
        .enqueue(move || {
            let _ = started_tx.send(());
            let (lock, cvar) = &*r1;
            let mut done = lock.lock().unwrap();
            while !*done {
                done = cvar.wait(done).unwrap();
            }
        })
        .unwrap();

    // Wait with bounded deadline until worker 1 has dequeued job 1 and started running.
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker 1 did not start running job 1 within deadline");

    // Task 2 fills the queue (max_depth = 1)
    queue.enqueue(|| {}).unwrap();
    assert_eq!(queue.queued_len(), 1);

    // Task 3 must fail closed with WouldBlock and never execute its callback
    let rejected_invocations = Arc::new(AtomicUsize::new(0));
    let rejected_c = Arc::clone(&rejected_invocations);
    let err = queue
        .enqueue(move || {
            rejected_c.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);

    drop(release_guard);
    assert!(queue.wait_until_idle(Duration::from_secs(5)));
    assert_eq!(rejected_invocations.load(Ordering::SeqCst), 0);
}

#[test]
fn test_muse_chat_completion_pool_rotates_and_marks_cooldown_on_401() {
    let listener1 = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port1 = listener1.local_addr().unwrap().port();
    let listener2 = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port2 = listener2.local_addr().unwrap().port();

    let hits1 = Arc::new(AtomicUsize::new(0));
    let hits2 = Arc::new(AtomicUsize::new(0));
    let hits1_srv = Arc::clone(&hits1);
    let hits2_srv = Arc::clone(&hits2);

    let srv1 = spawn_mock_muse_http_server(listener1, 10, move |path| {
        if path.contains("/api/session") {
            hits1_srv.fetch_add(1, Ordering::SeqCst);
            (
                "401 Unauthorized",
                r#"{"error":"unauthorized"}"#.to_string(),
            )
        } else {
            ("200 OK", r#"{"token":"t1"}"#.to_string())
        }
    });

    let srv2 = spawn_mock_muse_http_server(listener2, 10, move |path| {
        if path.contains("/api/session") {
            hits2_srv.fetch_add(1, Ordering::SeqCst);
            (
                "401 Unauthorized",
                r#"{"error":"unauthorized"}"#.to_string(),
            )
        } else {
            ("200 OK", r#"{"token":"t2"}"#.to_string())
        }
    });

    let acc1 = MuseAccount {
        id: "acc-fail-1".to_string(),
        label: "fail-1".to_string(),
        base_url: format!("http://127.0.0.1:{port1}"),
        cookie: "hatch_sess=expired1".to_string(),
        ws_url: String::new(),
        vm_id: String::new(),
        access_token: String::new(),
        notary_token: String::new(),
        proxy_url: None,
        enabled: true,
    };
    let acc2 = MuseAccount {
        id: "acc-fail-2".to_string(),
        label: "fail-2".to_string(),
        base_url: format!("http://127.0.0.1:{port2}"),
        cookie: "hatch_sess=expired2".to_string(),
        ws_url: String::new(),
        vm_id: String::new(),
        access_token: String::new(),
        notary_token: String::new(),
        proxy_url: None,
        enabled: true,
    };
    let pool = MuseAccountPool::new(vec![acc1, acc2], 2, 120, 300);
    let cfg = test_config();
    let req_body = serde_json::json!({
        "model": "muse",
        "messages": [{"role": "user", "content": "hello"}]
    });

    let err = toolcase_gateway::museai::request_museai_chat_completion_with_pool(
        &serde_json::to_vec(&req_body).unwrap(),
        &cfg,
        toolcase_gateway::museai::chat::ArtifactWait::None,
        Some(&pool),
    )
    .unwrap_err();

    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(hits1.load(Ordering::SeqCst), 1);
    assert_eq!(hits2.load(Ordering::SeqCst), 1);
    assert_eq!(pool.cooldown_count(), 2);

    srv1.stop();
    srv2.stop();
}

#[test]
fn test_muse_pool_wait_timeout_and_routing_policy_for_high_volume_burst() {
    use toolcase_gateway::museai::accounts::RotationStrategy;

    let accounts = vec![
        make_account("acc-1", "Account 1", "hatch_sess=c1"),
        make_account("acc-2", "Account 2", "hatch_sess=c2"),
        make_account("acc-3", "Account 3", "hatch_sess=c3"),
    ];
    let pool = MuseAccountPool::new(accounts, 1, 60, 300);
    pool.update_routing_policy(true, RotationStrategy::RoundRobin, 180);
    assert!(pool.round_robin_enabled());
    assert_eq!(pool.rotation_strategy(), RotationStrategy::RoundRobin);
    assert_eq!(pool.pool_wait_timeout_secs(), 180);

    // Saturate all 3 accounts (1 slot each = 3 total)
    let l1 = pool.acquire_next_account(&[]).expect("lease 1");
    let l2 = pool.acquire_next_account(&[]).expect("lease 2");
    let l3 = pool.acquire_next_account(&[]).expect("lease 3");
    assert_eq!(
        vec![l1.account_id(), l2.account_id(), l3.account_id()],
        vec!["acc-1", "acc-2", "acc-3"]
    );

    // 4th concurrent worker waits on Condvar and acquires immediately when l1 drops.
    let pool_bg = pool.clone();
    let waiter = thread::spawn(move || {
        pool_bg
            .acquire_with_wait(
                &[],
                None,
                Duration::from_secs(pool_bg.pool_wait_timeout_secs()),
            )
            .expect("waiter acquires freed slot")
            .account_id()
            .to_string()
    });
    thread::sleep(Duration::from_millis(30));
    drop(l1);
    let acquired_by_waiter = waiter.join().unwrap();
    assert_eq!(acquired_by_waiter, "acc-1");
    drop((l2, l3));

    // When round_robin_enabled is false, primary account is reused when idle.
    pool.update_routing_policy(false, RotationStrategy::LeastLoadedRoundRobin, 120);
    assert!(!pool.round_robin_enabled());
    let p1 = pool.acquire_next_account(&[]).expect("primary 1");
    assert_eq!(p1.account_id(), "acc-1");
    drop(p1);
    let p2 = pool.acquire_next_account(&[]).expect("primary 2");
    assert_eq!(p2.account_id(), "acc-1");
    drop(p2);
}

#[test]
fn test_muse_pool_session_cache_does_not_pin_stale_vm_id_when_account_auto_detects() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let session_calls = Arc::new(AtomicUsize::new(0));
    let session_calls_srv = Arc::clone(&session_calls);

    let server = spawn_mock_muse_http_server(listener, 16, move |path| {
        if path.contains("/api/auth/check") {
            ("200 OK", r#"{"ok":true,"access_token":"tok"}"#.to_string())
        } else if path.contains("/api/hatch/token") {
            (
                "200 OK",
                r#"{"token":"tok","notary_token":"notary"}"#.to_string(),
            )
        } else if path.contains("/api/session") {
            let n = session_calls_srv.fetch_add(1, Ordering::SeqCst);
            let vm = if n == 0 { "vm-first" } else { "vm-rotated" };
            (
                "200 OK",
                format!(
                    r#"{{"status":"assigned","vm_id":"{vm}","endpoint_url":"wss://{vm}.metaaivm.com/","vm_state":"RUNNING"}}"#
                ),
            )
        } else {
            ("200 OK", r#"{"status":"ok"}"#.to_string())
        }
    });

    let mut cfg = test_config();
    cfg.museai_base_url = format!("http://127.0.0.1:{port}");
    cfg.museai_cookie = "hatch_sess=rotate-vm".to_string();
    cfg.museai_vm_id.clear();
    cfg.museai_ws_url.clear();
    cfg.museai_access_token.clear();

    let acc = MuseAccount {
        id: "acc-auto-vm".to_string(),
        label: "auto-vm".to_string(),
        base_url: cfg.museai_base_url.clone(),
        cookie: cfg.museai_cookie.clone(),
        ws_url: String::new(),
        vm_id: String::new(),
        access_token: String::new(),
        notary_token: String::new(),
        proxy_url: None,
        enabled: true,
    };
    let pool = MuseAccountPool::new(vec![acc], 2, 60, 300);

    let (res1, _) =
        bootstrap_museai_config_cached(&cfg, Some(&pool), Some("acc-auto-vm"), false).unwrap();
    assert_eq!(res1.museai_vm_id, "vm-first");
    assert_eq!(pool.summaries()[0].vm_id, "vm-first");

    // Invalidate cache (simulating TTL expiry or VM rotation) -> must pick up "vm-rotated", not pin "vm-first".
    pool.invalidate_session_cache("acc-auto-vm");
    let (res2, _) =
        bootstrap_museai_config_cached(&cfg, Some(&pool), Some("acc-auto-vm"), false).unwrap();
    assert_eq!(res2.museai_vm_id, "vm-rotated");
    assert_eq!(pool.summaries()[0].vm_id, "vm-rotated");

    server.stop();
}

#[test]
fn test_muse_pool_strict_round_robin_skips_disabled_without_repeating() {
    let mut a1 = make_account("acc-1", "Disabled 1", "hatch_sess=c1");
    a1.enabled = false;
    let a2 = make_account("acc-2", "Enabled 2", "hatch_sess=c2");
    let a3 = make_account("acc-3", "Enabled 3", "hatch_sess=c3");

    let pool = MuseAccountPool::new(vec![a1, a2, a3], 2, 60, 300);
    pool.update_routing_policy(
        true,
        toolcase_gateway::museai::accounts::RotationStrategy::RoundRobin,
        180,
    );

    let mut picked = Vec::new();
    for _ in 0..4 {
        let lease = pool.acquire_next_account(&[]).expect("lease");
        picked.push(lease.account_id().to_string());
        drop(lease);
    }
    assert_eq!(picked, vec!["acc-2", "acc-3", "acc-2", "acc-3"]);
}
