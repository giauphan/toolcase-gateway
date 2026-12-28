//! Multi-threaded concurrency stress & race regression tests for Muse AI (`MT-1`..`MT-5`).

use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Write};
use std::net::TcpListener;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use toolcase_gateway::config::{Config, ConfigStore};
use toolcase_gateway::gateway::modules::PersonalManifest;
use toolcase_gateway::providers::museai::accounts::{MuseAccount, MuseAccountPool};
use toolcase_gateway::providers::museai::lifecycle::{
    load_video_job, save_video_job, VideoJobRecord, STALE_SUBMITTING_SECS,
};
use toolcase_gateway::providers::museai::media::ArtifactWait;
use toolcase_gateway::providers::museai::session::bootstrap_museai_config_cached;
use toolcase_gateway::providers::museai::video::{
    active_multiscene_orchestrations, build_video_result_with_job_id,
    execute_multi_scene_with_stitcher, parse_and_validate_video_request,
    resolve_scoped_vm_workspace_path, save_video_media, video_media_path, VideoStitcherPort,
};
use toolcase_gateway::providers::museai::webhook::{
    dispatch_webhook_async, wait_for_webhooks_idle, WebhookConfig,
};

static ENV_TEST_LOCK: Mutex<()> = Mutex::new(());

struct EnvRestore {
    key: &'static str,
    prev: Option<String>,
}

impl EnvRestore {
    fn set(key: &'static str, val: &str) -> Self {
        let prev = std::env::var(key).ok();
        std::env::set_var(key, val);
        Self { key, prev }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        if let Some(ref v) = self.prev {
            std::env::set_var(self.key, v);
        } else {
            std::env::remove_var(self.key);
        }
    }
}

/// MT-1: 16 concurrent threads submitting Base64 DataUri & Telegram `file_0.jpg` URLs
/// must produce 100% unique attachment filenames/paths AND unique attempt-scoped CVM workspace paths.
#[test]
fn mt1_concurrent_attachment_staging_and_cvm_workspace_paths_never_collide() {
    let _g = ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp_dir = std::env::temp_dir().join(format!("mt1_state_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&tmp_dir).unwrap();
    let _state_env = EnvRestore::set("GW_STATE_DIR", &tmp_dir.to_string_lossy());

    let tiny_png_b64 =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let barrier = Arc::new(Barrier::new(16));
    let collected = Arc::new(Mutex::new(Vec::new()));

    let mut handles = Vec::new();
    for tid in 0..16usize {
        let b = Arc::clone(&barrier);
        let out = Arc::clone(&collected);
        handles.push(thread::spawn(move || {
            b.wait();
            let body = serde_json::to_vec(&json!({
                "prompt": format!("Animate concurrent user {tid}"),
                "images": [
                    format!("data:image/png;base64,{tiny_png_b64}"),
                    format!("https://api.telegram.org/file/bot123456:Token{tid}/photos/file_0.jpg")
                ]
            }))
            .unwrap();
            let parsed = parse_and_validate_video_request(&body).unwrap();
            let req_val: Value = serde_json::from_slice(&parsed.request_json).unwrap();
            let items = req_val["attachment_items"].as_array().unwrap().clone();
            let scope = format!("{}-{tid:04x}", parsed.allocated_job_id);
            let scoped_paths: Vec<String> = items
                .iter()
                .map(|item| {
                    resolve_scoped_vm_workspace_path(
                        item.get("path").and_then(Value::as_str),
                        item.get("filename")
                            .and_then(Value::as_str)
                            .unwrap_or("x.png"),
                        Some(&scope),
                    )
                })
                .collect();
            out.lock().unwrap().push((
                items[0]["path"].as_str().unwrap().to_string(),
                items[1]["path"].as_str().unwrap().to_string(),
                scoped_paths,
            ));
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    let rows = collected.lock().unwrap();
    assert_eq!(rows.len(), 16);
    let mut data_uri_paths = HashSet::new();
    let mut tg_url_paths = HashSet::new();
    let mut cvm_scoped_paths = HashSet::new();
    for (p0, p1, scoped) in rows.iter() {
        assert!(
            !p0.ends_with("/upload_1.png"),
            "must not use static upload_1.png: {p0}"
        );
        assert!(
            !p1.ends_with("/file_0.jpg") || p1.contains("ext-"),
            "must hash external URL: {p1}"
        );
        assert!(
            data_uri_paths.insert(p0.clone()),
            "duplicate DataUri path: {p0}"
        );
        assert!(
            tg_url_paths.insert(p1.clone()),
            "duplicate ExternalUrl path: {p1}"
        );
        for sp in scoped {
            assert!(
                cvm_scoped_paths.insert(sp.clone()),
                "duplicate CVM scoped path: {sp}"
            );
        }
    }

    let _ = fs::remove_dir_all(tmp_dir);
}

/// MT-2: 16 concurrent `load_video_job` polling threads racing at the `T >= 300s` stale boundary
/// against `build_video_result_with_job_id` completion must NEVER clobber `"completed"` back to `"submission_unknown"`.
#[test]
fn mt2_concurrent_polling_at_stale_boundary_never_clobbers_completed_job() {
    let _g = ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp_dir = std::env::temp_dir().join(format!("mt2_state_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&tmp_dir).unwrap();
    let _state_env = EnvRestore::set("GW_STATE_DIR", &tmp_dir.to_string_lossy());

    let now = toolcase_gateway::providers::museai::lifecycle::now_secs();
    for round in 0..12usize {
        let job_id = format!("vid-race-{round}");
        save_video_media(&job_id, b"\x00\x00\x00\x18ftypmp42mockvideo").unwrap();
        let stale_ts = now.saturating_sub(STALE_SUBMITTING_SECS + 5);
        save_video_job(&VideoJobRecord {
            job_id: job_id.clone(),
            owner_id: "tg-user-1".into(),
            model: "seedance-2.0".into(),
            requested_model: "muse-video".into(),
            prompt: "ocean storm".into(),
            aspect_ratio: "16:9".into(),
            duration: 10,
            thread_id: None,
            created_at: stale_ts,
            last_activity_at: stale_ts,
            pinned: true,
            status: "submitting".into(),
            media_validated: false,
            output_verified: false,
            video_url: String::new(),
            revisions: Vec::new(),
            approval_status: None,
            approval_id: None,
            submission_key: None,
            last_checked_at: Some(stale_ts),
            attachment_url: None,
            attachment_urls: Vec::new(),
            error: None,
        })
        .unwrap();

        let barrier = Arc::new(Barrier::new(9));
        let completed_written = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();

        {
            let b = Arc::clone(&barrier);
            let jid = job_id.clone();
            let done_flag = Arc::clone(&completed_written);
            threads.push(thread::spawn(move || {
                b.wait();
                let res = build_video_result_with_job_id(
                    jid,
                    "seedance-2.0",
                    "muse-video",
                    "ocean storm",
                    "16:9",
                    10,
                    "Ready: https://57004190-bb16-4e36-8c1f-695a4de1d5e1.metaaivm.com/fs/raw/workspace/your_files/storm.mp4",
                    "tg-user-1",
                    Some("thread-race".into()),
                    None,
                )
                .unwrap();
                assert_eq!(res["status"], "completed");
                done_flag.store(true, Ordering::Release);
            }));
        }

        for _ in 0..8 {
            let b = Arc::clone(&barrier);
            let jid = job_id.clone();
            let done_flag = Arc::clone(&completed_written);
            threads.push(thread::spawn(move || {
                b.wait();
                let observed = load_video_job(&jid).unwrap();
                if done_flag.load(Ordering::Acquire) {
                    let after = load_video_job(&jid).unwrap();
                    assert_eq!(
                        after.status, "completed",
                        "completed job was clobbered by concurrent stale polling!"
                    );
                } else {
                    assert!(
                        matches!(
                            observed.status.as_str(),
                            "submitting" | "submission_unknown" | "completed"
                        ),
                        "unexpected status {}",
                        observed.status
                    );
                }
            }));
        }

        for t in threads {
            t.join().unwrap();
        }

        let final_rec = load_video_job(&job_id).unwrap();
        assert_eq!(final_rec.status, "completed");
        assert!(final_rec.pinned, "pinned flag must survive completion race");
        assert_eq!(
            final_rec.video_url,
            format!("/muse-ai/v1/videos/{job_id}/content")
        );
    }

    let _ = fs::remove_dir_all(tmp_dir);
}

/// MT-3a: 10 concurrent threads bootstrapping a cold `MuseAccountPool` account must coalesce
/// into exactly ONE upstream `/api/session` bootstrap roundtrip (singleflight).
#[test]
fn mt3_concurrent_session_bootstrap_coalesces_into_singleflight() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let session_hits = Arc::new(AtomicUsize::new(0));
    let stop_server = Arc::new(AtomicBool::new(false));

    let hits_clone = Arc::clone(&session_hits);
    let stop_clone = Arc::clone(&stop_server);
    let server = thread::spawn(move || {
        while !stop_clone.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut req_buf = [0u8; 2048];
            let n = stream.read(&mut req_buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let head = String::from_utf8_lossy(&req_buf[..n]);
            let first_line = head.lines().next().unwrap_or("");
            let body = if first_line.contains("/api/auth/check") {
                thread::sleep(Duration::from_millis(40));
                json!({ "access_token": "tok_singleflight_1" }).to_string()
            } else if first_line.contains("/api/hatch/token") {
                json!({ "token": "tok_singleflight_1", "notary_token": "notary_1" }).to_string()
            } else if first_line.contains("/api/session") {
                hits_clone.fetch_add(1, Ordering::AcqRel);
                json!({
                    "status": "assigned",
                    "vm_state": "RUNNING",
                    "vm_id": "vm-sf-99",
                    "endpoint_url": "wss://vm-sf-99.metaaivm.com/v1/noise"
                })
                .to_string()
            } else {
                json!({ "status": "ready" }).to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let base_url = format!("http://{addr}");
    let account = MuseAccount {
        id: "acc-sf-1".into(),
        label: "Singleflight".into(),
        base_url: base_url.clone(),
        cookie: "hatch_sess=sf_cookie_1".into(),
        ws_url: String::new(),
        vm_id: String::new(),
        access_token: String::new(),
        notary_token: String::new(),
        proxy_url: None,
        enabled: true,
    };
    let pool = Arc::new(MuseAccountPool::new(vec![account], 16, 30, 300));
    let cfg = Config {
        museai_base_url: base_url,
        museai_cookie: "hatch_sess=sf_cookie_1".into(),
        ..Default::default()
    };

    let barrier = Arc::new(Barrier::new(10));
    let mut handles = Vec::new();
    for _ in 0..10 {
        let b = Arc::clone(&barrier);
        let p = Arc::clone(&pool);
        let c = cfg.clone();
        handles.push(thread::spawn(move || {
            b.wait();
            let (boot, from_cache) =
                bootstrap_museai_config_cached(&c, Some(&p), Some("acc-sf-1"), false).unwrap();
            assert_eq!(boot.museai_vm_id, "vm-sf-99");
            assert_eq!(boot.museai_access_token, "tok_singleflight_1");
            from_cache
        }));
    }

    let mut cache_hits = 0usize;
    for h in handles {
        if h.join().unwrap() {
            cache_hits += 1;
        }
    }
    stop_server.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(addr);
    let _ = server.join();

    assert_eq!(
        session_hits.load(Ordering::Acquire),
        1,
        "10 concurrent cold bootstraps must coalesce into 1 upstream /api/session call"
    );
    assert_eq!(cache_hits, 9);
}

#[derive(Clone, Copy)]
struct FastMockStitcher;

impl VideoStitcherPort for FastMockStitcher {
    fn extract_last_frame_png(&self, _video_path: &Path) -> io::Result<Vec<u8>> {
        Ok(b"\x89PNG\r\n\x1a\nmockframe".to_vec())
    }

    fn stitch_clips(
        &self,
        clip_paths: &[PathBuf],
        output_path: &Path,
        _requested_aspect_ratio: Option<&str>,
    ) -> io::Result<()> {
        assert!(!clip_paths.is_empty());
        if let Some(p) = output_path.parent() {
            fs::create_dir_all(p)?;
        }
        fs::write(output_path, b"\x00\x00\x00\x18ftypmp42stitched")
    }

    fn probe_duration_secs(&self, _video_path: &Path) -> Option<f64> {
        Some(20.0)
    }
}

/// MT-3b: 6 concurrent multi-scene video orchestrations under `GW_MUSEAI_MAX_CONCURRENT_MULTISCENE=2`
/// must strictly cap active concurrent orchestrations to `<= 2` while completing all 6 jobs cleanly.
#[test]
fn mt3_multiscene_concurrency_gate_prevents_account_pool_starvation() {
    let _g = ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp_dir = std::env::temp_dir().join(format!("mt3_ms_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&tmp_dir).unwrap();
    let _state_env = EnvRestore::set("GW_STATE_DIR", &tmp_dir.to_string_lossy());
    let _cap_env = EnvRestore::set("GW_MUSEAI_MAX_CONCURRENT_MULTISCENE", "2");

    let barrier = Arc::new(Barrier::new(6));
    let peak_active = Arc::new(AtomicUsize::new(0));
    let in_flight_scenes = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for idx in 0..6usize {
        let b = Arc::clone(&barrier);
        let peak = Arc::clone(&peak_active);
        let active_scenes = Arc::clone(&in_flight_scenes);
        handles.push(thread::spawn(move || {
            b.wait();
            let raw = serde_json::to_vec(&json!({
                "prompt": format!("Epic journey {idx}"),
                "scenes": [
                    { "prompt": "Scene one sunrise", "duration": 5 },
                    { "prompt": "Scene two sunset", "duration": 5 }
                ],
                "continuity": false
            }))
            .unwrap();
            let req = parse_and_validate_video_request(&raw).unwrap();
            let plan = req.multi_scene.clone().unwrap();
            let cfg = Config::default();
            let stitcher = FastMockStitcher;

            let resp = execute_multi_scene_with_stitcher(
                req,
                plan,
                &cfg,
                &stitcher,
                |payload, _cfg, wait| {
                    assert_eq!(wait, ArtifactWait::Video);
                    let cur_gate = active_multiscene_orchestrations();
                    let cur_scene = active_scenes.fetch_add(1, Ordering::AcqRel) + 1;
                    let observed = cur_gate.max(cur_scene);
                    peak.fetch_max(observed, Ordering::AcqRel);
                    thread::sleep(Duration::from_millis(35));
                    let p_json: Value = serde_json::from_slice(payload).unwrap();
                    let clip_id = p_json["job_id"].as_str().unwrap();
                    save_video_media(clip_id, b"\x00\x00\x00\x18ftypmp42clip").unwrap();
                    active_scenes.fetch_sub(1, Ordering::AcqRel);
                    Ok(json!({
                        "thread_id": format!("th-ms-{idx}"),
                        "choices": [{
                            "message": {
                                "content": format!("https://57004190-bb16-4e36-8c1f-695a4de1d5e1.metaaivm.com/fs/raw/workspace/your_files/{clip_id}.mp4")
                            }
                        }]
                    })
                    .to_string())
                },
            )
            .unwrap();
            assert_eq!(resp["status"], "completed");
            assert!(video_media_path(resp["id"].as_str().unwrap()).is_file());
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    let observed_peak = peak_active.load(Ordering::Acquire);
    assert!(
        (1..=2).contains(&observed_peak),
        "Multi-scene gate must cap concurrent orchestrations at <= 2, observed {observed_peak}"
    );
    assert_eq!(active_multiscene_orchestrations(), 0);

    let _ = fs::remove_dir_all(tmp_dir);
}

/// MT-4: Burst of 32 async webhooks must drain cleanly through the bounded webhook worker pool.
#[test]
fn mt4_bounded_webhook_pool_delivers_burst_without_unbounded_threads() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let received = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));

    let recv_clone = Arc::clone(&received);
    let stop_clone = Arc::clone(&stop);
    let srv = thread::spawn(move || {
        while !stop_clone.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n > 0 {
                recv_clone.fetch_add(1, Ordering::AcqRel);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        }
    });

    let cfg = WebhookConfig {
        callback_url: format!("http://{addr}/hooks/tg-bot"),
        callback_secret: Some("mt4-secret".into()),
        callback_metadata: Some(json!({ "chat_id": 998877 })),
    };

    for i in 0..32usize {
        dispatch_webhook_async(
            Some(&cfg),
            "video.completed",
            &format!("vid-hook-{i}"),
            json!({ "id": format!("vid-hook-{i}"), "status": "completed" }),
        );
    }

    assert!(
        wait_for_webhooks_idle(Duration::from_secs(10)),
        "bounded webhook queue did not drain within 10s"
    );
    stop.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(addr);
    let _ = srv.join();

    assert_eq!(received.load(Ordering::Acquire), 32);
}

/// MT-5: `stdio-stream` warm worker pool must transmit >20 MiB JSON-RPC responses (e.g. Base64 MP4)
/// without hitting the old 16 MiB frame ceiling.
#[test]
fn mt5_persistent_stdio_handles_large_24mib_video_payload() {
    let _g = ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let temp_dir = std::env::temp_dir().join(format!("mt5_stdio_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&temp_dir).unwrap();
    let script_path = temp_dir.join("large_media_worker.sh");

    let script = r#"#!/bin/sh
exec python3 -c '
import sys, json
blob = "A" * (24 * 1024 * 1024)
for line in sys.stdin:
    if not line.strip():
        continue
    out = {"status": 200, "headers": {"content-type": "video/mp4"}, "body_b64": blob}
    sys.stdout.write(json.dumps(out) + "\n")
    sys.stdout.flush()
'
"#;
    fs::write(&script_path, script).unwrap();
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o700);
        fs::set_permissions(&script_path, perms).unwrap();
    }

    let manifest = PersonalManifest {
        id: "mt5-large-video".into(),
        name: "MT5 Large Video".into(),
        version: "0.2.0".into(),
        namespace: "/custom/mt5-large-video".into(),
        entrypoint: script_path.to_string_lossy().to_string(),
        protocol: "stdio-stream".into(),
        capabilities: vec!["video".into()],
        icon: None,
        short_name: None,
        config_schema: None,
        permissions: Vec::new(),
        group: None,
        source: None,
        tools: None,
        doc_url: None,
        doc_content: None,
        database: None,
        preserve_paths: Vec::new(),
    };

    let temp_env = temp_dir.join("gw.env");
    let store = ConfigStore::new(Config::default(), temp_env);
    store
        .module_registry()
        .write()
        .unwrap()
        .register_personal_module(manifest)
        .unwrap();

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let store_clone = store.clone();
    let srv = thread::spawn(move || {
        if let Ok((client, _)) = listener.accept() {
            let _ = toolcase_gateway::routes::route_request(client, &store_clone);
        }
    });

    let start = Instant::now();
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .write_all(
            b"GET /custom/mt5-large-video/v1/videos/v1/content HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
    let mut raw_resp = Vec::new();
    client.read_to_end(&mut raw_resp).unwrap();
    srv.join().unwrap();

    let split = raw_resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .expect("HTTP header separator");
    let head_str = String::from_utf8_lossy(&raw_resp[..split]);
    assert!(
        head_str.starts_with("HTTP/1.1 200"),
        "expected HTTP 200 for 24 MiB stdio-stream frame, got: {head_str} (elapsed {:?})",
        start.elapsed()
    );
    let body_len = raw_resp.len() - split;
    assert_eq!(body_len, 18 * 1024 * 1024);

    toolcase_gateway::providers::personal::evict_personal_workers("mt5-large-video");
    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn mt6_stdio_head_content_length_416_and_concurrent_jpeg_singleflight() {
    let temp_dir = std::env::temp_dir().join(format!("gw-mt6-head-range-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&temp_dir).unwrap();

    // 1. Personal stdio module returning zero-body HEAD with Content-Length: 52428800 and 416 Range Not Satisfiable
    let script_path = temp_dir.join("run.sh");
    fs::write(
        &script_path,
        r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    if req.get("method", "").upper() == "HEAD":
        resp = {
            "status": 200,
            "headers": {
                "content-type": "video/mp4",
                "accept-ranges": "bytes",
                "content-length": "52428800",
            },
            "body_b64": "",
        }
    else:
        resp = {
            "status": 416,
            "headers": {
                "content-type": "video/mp4",
                "content-range": "bytes */52428800",
                "accept-ranges": "bytes",
            },
            "body_b64": "",
        }
    print(json.dumps(resp), flush=True)
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let manifest = toolcase_gateway::gateway::modules::PersonalManifest {
        id: "mt6-media-head".into(),
        name: "MT6 Media Head".into(),
        version: "0.2.3".into(),
        namespace: "/custom/mt6-media-head".into(),
        entrypoint: script_path.to_string_lossy().into_owned(),
        protocol: "stdio-stream".into(),
        capabilities: vec!["video".into(), "persistent_stdio".into()],
        icon: None,
        short_name: None,
        config_schema: None,
        permissions: Vec::new(),
        group: None,
        source: None,
        tools: None,
        doc_url: None,
        doc_content: None,
        database: None,
        preserve_paths: Vec::new(),
    };

    let store = ConfigStore::new(Config::default(), temp_dir.join("gw.env"));
    store
        .module_registry()
        .write()
        .unwrap()
        .register_personal_module(manifest)
        .unwrap();

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let store_clone = store.clone();
    let srv = thread::spawn(move || {
        for _ in 0..2 {
            if let Ok((client, _)) = listener.accept() {
                let _ = toolcase_gateway::routes::route_request(client, &store_clone);
            }
        }
    });

    // HEAD probe must report Content-Length: 52428800 with 0 body bytes
    {
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        client
            .write_all(
                b"HEAD /custom/mt6-media-head/v1/videos/v1/content HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        let mut raw = Vec::new();
        client.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(text.starts_with("HTTP/1.1 200 OK"), "got: {text}");
        assert!(
            text.to_ascii_lowercase()
                .contains("content-length: 52428800"),
            "HEAD lost real Content-Length: {text}"
        );
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert_eq!(raw.len() - split, 0, "HEAD must send 0 body bytes");
    }

    // OOB Range probe must report 416 Range Not Satisfiable + Content-Range
    {
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        client
            .write_all(
                b"GET /custom/mt6-media-head/v1/videos/v1/content HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=99999999-100000000\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        let mut raw = Vec::new();
        client.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(
            text.starts_with("HTTP/1.1 416 Range Not Satisfiable"),
            "got: {text}"
        );
        assert!(
            text.to_ascii_lowercase()
                .contains("content-range: bytes */52428800"),
            "missing Content-Range: {text}"
        );
    }

    srv.join().unwrap();
    toolcase_gateway::providers::personal::evict_personal_workers("mt6-media-head");

    // 2. Concurrent ffmpeg JPEG singleflight burst on built-in ensure_jpeg_image_variant
    if std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        let media_dir = toolcase_gateway::providers::museai::image::media::media_dir();
        fs::create_dir_all(&media_dir).unwrap();
        let job_id = format!("sfimg{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let png_path = media_dir.join(format!("{job_id}.png"));
        let tiny_png = [
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, b'I', b'D', b'A', b'T', 0x78,
            0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99,
            0x3D, 0x1D, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
        ];
        fs::write(&png_path, tiny_png).unwrap();

        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let b = Arc::clone(&barrier);
            let jid = job_id.clone();
            handles.push(thread::spawn(move || {
                b.wait();
                let out =
                    toolcase_gateway::providers::museai::image::media::ensure_jpeg_image_variant(
                        &jid,
                    )
                    .unwrap();
                let jpg = fs::read(&out).unwrap();
                assert!(jpg.len() > 16);
                assert_eq!(&jpg[..3], &[0xFF, 0xD8, 0xFF]);
                jpg.len()
            }));
        }
        let sizes: Vec<usize> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(sizes.windows(2).all(|w| w[0] == w[1]));
        let _ = fs::remove_file(&png_path);
        let _ = fs::remove_file(media_dir.join(format!("{job_id}.converted.jpg")));
    }

    let _ = fs::remove_dir_all(temp_dir);
}
