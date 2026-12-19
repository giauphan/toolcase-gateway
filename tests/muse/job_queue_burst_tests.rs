use crate::common::test_config;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use toolcase_gateway::museai::image::{load_image_job, submit_image_with_completion_and_queue};
use toolcase_gateway::museai::lifecycle::load_video_job;
use toolcase_gateway::museai::queue::MuseJobQueue;
use toolcase_gateway::museai::video::submit_video_with_completion_and_queue;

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
