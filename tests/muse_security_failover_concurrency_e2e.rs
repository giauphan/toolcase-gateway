//! Deep-scan multi-layer stability, security, failover & concurrency regression suite for `toolcase-gateway`:
//! 1. Adversarial Protobuf & Noise transport frame boundary/fuzz tests (`protocol.rs`).
//! 2. Outbound Webhook SSRF guard, `HTTP 302` redirect block (`max_redirects = 0`), `4xx` non-retry, and HMAC-SHA256 verification (`webhook.rs`).
//! 3. Pooled Image generation failover across `HTTP 403`, `HTTP 412`, `Muse chat reset code=5`, and `HTTP 429` (`image/service.rs`).
//! 4. 16-thread concurrent SQLite WAL contention on `MuseVideoLedger` (`accounts/ledger.rs`).
//! 5. Idempotent `submission_key` singleflight vs. `409 Conflict` parameter-mismatch guard.

use serde_json::{json, Value};
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use toolcase_gateway::config::Config;
use toolcase_gateway::museai::accounts::{MuseAccount, MuseAccountPool, MuseVideoLedger};
use toolcase_gateway::museai::chat::{
    classify_chat_stream_reset, dispatch_across_pool_with_runner, ArtifactWait,
};
use toolcase_gateway::museai::image::{
    create_image_with_completion, has_image_media, save_image_media,
};
use toolcase_gateway::museai::protocol::{
    decode_service_frame, decode_service_response, decode_transport_frame,
    encode_service_frame_reset, encode_transport_frames, ServiceFrameKind,
    MAX_TRANSPORT_CHUNK_BYTES,
};
use toolcase_gateway::museai::webhook::{
    compute_hmac_sha256_hex, dispatch_webhook_async, validate_callback_url, WebhookConfig,
};

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn sample_account(id: &str, idx: usize) -> MuseAccount {
    MuseAccount {
        id: id.to_string(),
        label: format!("Account {id}"),
        base_url: "https://muse.ai".to_string(),
        cookie: format!("datr=test_cookie_{id}_{idx};"),
        ws_url: "wss://hatch.metaaivm.com/v1/noise".to_string(),
        vm_id: format!("vm-test-{id}"),
        access_token: format!("tok_{id}_{idx}"),
        notary_token: format!("notary_{id}_{idx}"),
        proxy_url: None,
        enabled: true,
    }
}

const TINY_VALID_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE,
    0x42, 0x60, 0x82,
];

fn read_full_http_request(stream: &mut std::net::TcpStream) -> String {
    let mut data = Vec::new();
    let mut chunk = [0u8; 2048];
    let mut expected_total: Option<usize> = None;
    while let Ok(n) = stream.read(&mut chunk) {
        if n == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..n]);
        if expected_total.is_none() {
            if let Some(hdr_end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                let body_start = hdr_end + 4;
                let hdr_text = String::from_utf8_lossy(&data[..hdr_end]);
                let content_len = hdr_text
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                    .and_then(|l| l.split_once(':'))
                    .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                expected_total = Some(body_start + content_len);
            }
        }
        if let Some(total) = expected_total {
            if data.len() >= total {
                data.truncate(total);
                break;
            }
        }
    }
    String::from_utf8_lossy(&data).to_string()
}

#[test]
fn protocol_fuzz_rejects_malformed_frames_and_reassembles_multichunk_payloads() {
    let large_payload: Vec<u8> = (0..(MAX_TRANSPORT_CHUNK_BYTES * 2 + 513))
        .map(|i| (i % 251) as u8)
        .collect();
    let encoded_frames =
        encode_transport_frames(42, &large_payload).expect("multi-chunk encode must succeed");
    assert_eq!(encoded_frames.len(), 3);

    let mut reassembled = Vec::new();
    for (idx, raw) in encoded_frames.iter().enumerate() {
        let decoded = decode_transport_frame(raw).expect("valid chunk must decode");
        assert_eq!(decoded.chunk_id, 42);
        assert_eq!(decoded.chunk_index, idx as u32);
        assert_eq!(decoded.total_chunks, 3);
        reassembled.extend_from_slice(&decoded.payload);
    }
    assert_eq!(reassembled, large_payload);

    assert_eq!(
        decode_transport_frame(&[])
            .expect_err("total_chunks=0 must be rejected")
            .kind(),
        io::ErrorKind::InvalidData
    );

    let bad_chunk_bounds = [0x10, 0x02, 0x18, 0x02];
    assert_eq!(
        decode_transport_frame(&bad_chunk_bounds)
            .expect_err("chunk_index >= total_chunks must fail")
            .kind(),
        io::ErrorKind::InvalidData
    );

    let varint_overflow = [
        0x08, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x02,
    ];
    assert_eq!(
        decode_transport_frame(&varint_overflow)
            .expect_err("64-bit varint overflow must fail")
            .kind(),
        io::ErrorKind::InvalidData
    );

    let truncated_bytes = [0x18, 0x01, 0x22, 0x32, 0xAA, 0xBB, 0xCC];
    assert_eq!(
        decode_transport_frame(&truncated_bytes)
            .expect_err("truncated bytes field must fail")
            .kind(),
        io::ErrorKind::InvalidData
    );

    assert!(decode_service_response(&[0x00]).is_err());
    assert!(decode_service_response(&[0x0B]).is_err());

    let valid_reset = encode_service_frame_reset(7, 5, "weekly video generation limit");
    let parsed_reset = decode_service_frame(&valid_reset).expect("valid reset frame must decode");
    assert_eq!(
        parsed_reset.kind,
        ServiceFrameKind::Reset {
            code: 5,
            reason: "weekly video generation limit".to_string()
        }
    );

    let invalid_utf8_reset = [0x08, 0x07, 0x2A, 0x04, 0x12, 0x02, 0xFF, 0xFE];
    assert_eq!(
        decode_service_frame(&invalid_utf8_reset)
            .expect_err("invalid UTF-8 reset reason must fail")
            .kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn webhook_blocks_ssrf_targets_refuses_302_redirect_and_signs_hmac_sha256() {
    for blocked in [
        "",
        "http://169.254.169.254/latest/meta-data/",
        "https://169.254.169.254/computeMetadata/v1/",
        "https://10.0.0.8/internal",
        "https://172.16.4.2/internal",
        "https://192.168.1.10/admin",
        "http://example.com/non-tls-public",
        "https://admin:secret@example.com/hook",
        "ftp://127.0.0.1/hook",
    ] {
        assert!(
            validate_callback_url(blocked).is_err(),
            "SSRF guard failed to block: {blocked}"
        );
    }

    let trap_hits = Arc::new(AtomicUsize::new(0));
    let trap_listener = TcpListener::bind("127.0.0.1:0").expect("bind trap listener");
    let trap_addr = trap_listener.local_addr().expect("trap addr");
    trap_listener
        .set_nonblocking(true)
        .expect("set trap nonblocking");
    let trap_hits_cl = Arc::clone(&trap_hits);
    let trap_handle = thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_millis(450);
        while std::time::Instant::now() < deadline {
            if let Ok((mut stream, _)) = trap_listener.accept() {
                trap_hits_cl.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK");
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
    });

    let hop1_listener = TcpListener::bind("127.0.0.1:0").expect("bind hop1 listener");
    let hop1_addr = hop1_listener.local_addr().expect("hop1 addr");
    let captured_req = Arc::new(Mutex::new(String::new()));
    let captured_cl = Arc::clone(&captured_req);
    let hop1_handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = hop1_listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            *captured_cl.lock().unwrap() = read_full_http_request(&mut stream);
            let redirect = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{trap_addr}/ssrf-internal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(redirect.as_bytes());
        }
    });

    let cfg = WebhookConfig {
        callback_url: format!("http://{hop1_addr}/tg-webhook"),
        callback_secret: Some("super-secret-hmac-key".to_string()),
        callback_metadata: Some(json!({"order_id": "ord_991"})),
    };
    dispatch_webhook_async(
        Some(&cfg),
        "video.completed",
        "video-test-hmac",
        json!({"id": "video-test-hmac", "status": "completed"}),
    );

    hop1_handle.join().expect("hop1 thread");
    trap_handle.join().expect("trap thread");

    assert_eq!(
        trap_hits.load(Ordering::SeqCst),
        0,
        "webhook agent must enforce max_redirects=0 and never follow 302 Location"
    );

    let raw_http = captured_req.lock().unwrap().clone();
    let (headers_part, body_part) = raw_http
        .split_once("\r\n\r\n")
        .expect("captured HTTP request must contain header/body separator");
    let mut ts_val = "";
    let mut sig_val = "";
    for line in headers_part.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("x-muse-timestamp:") {
            ts_val = line.split_once(':').map(|x| x.1.trim()).unwrap_or("");
        } else if lower.starts_with("x-muse-signature-256:") {
            sig_val = line.split_once(':').map(|x| x.1.trim()).unwrap_or("");
        }
    }
    assert!(!ts_val.is_empty(), "missing X-Muse-Timestamp");
    let expected_sig = format!(
        "sha256={}",
        compute_hmac_sha256_hex(
            b"super-secret-hmac-key",
            format!("{ts_val}.{body_part}").as_bytes()
        )
    );
    assert_eq!(sig_val, expected_sig, "HMAC-SHA256 signature mismatch");
}

#[test]
fn webhook_does_not_retry_client_4xx_responses() {
    let hit_count = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind 4xx listener");
    let addr = listener.local_addr().expect("4xx addr");
    listener.set_nonblocking(true).expect("nonblocking");
    let hit_cl = Arc::clone(&hit_count);
    let server = thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_millis(650);
        while std::time::Instant::now() < deadline {
            if let Ok((mut stream, _)) = listener.accept() {
                hit_cl.fetch_add(1, Ordering::SeqCst);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                let _ = read_full_http_request(&mut stream);
                let _ = stream.write_all(
                    b"HTTP/1.1 422 Unprocessable Entity\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
            thread::sleep(Duration::from_millis(15));
        }
    });

    let cfg = WebhookConfig {
        callback_url: format!("http://{addr}/reject-422"),
        callback_secret: None,
        callback_metadata: None,
    };
    dispatch_webhook_async(
        Some(&cfg),
        "video.failed",
        "video-422-check",
        json!({"id": "video-422-check", "status": "failed"}),
    );
    server.join().expect("join 4xx server");
    assert_eq!(
        hit_count.load(Ordering::SeqCst),
        1,
        "http_status_as_error=false must stop immediately on 4xx (<500) without retrying 3 times"
    );
}

#[test]
fn pooled_image_generation_fails_over_across_403_412_reset5_429_and_enforces_idempotency() {
    let _guard = ENV_LOCK.lock().unwrap();
    let state_dir =
        std::env::temp_dir().join(format!("muse_img_failover_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&state_dir).unwrap();
    std::env::set_var("GW_STATE_DIR", &state_dir);

    let pool = Arc::new(MuseAccountPool::new(
        (1..=5)
            .map(|i| sample_account(&format!("img-acc-{i}"), i))
            .collect(),
        2,
        120,
        300,
    ));

    let job_id = format!("img-failover-{}", uuid::Uuid::new_v4());
    let req_body = serde_json::to_vec(&json!({
        "id": job_id,
        "submission_key": "img_sub_key_001",
        "model": "muse-image",
        "aspect_ratio": "1:1",
        "prompt": "Minimalist isometric glass server rack glowing emerald green"
    }))
    .unwrap();

    let attempts = Arc::new(Mutex::new(Vec::<String>::new()));
    let attempts_cl = Arc::clone(&attempts);
    let pool_cl = Arc::clone(&pool);

    let res =
        create_image_with_completion(&req_body, &Config::default(), move |bytes, _cfg, wait| {
            assert_eq!(wait, ArtifactWait::Image);
            let parsed: Value = serde_json::from_slice(bytes).unwrap();
            let jid = parsed["job_id"].as_str().unwrap().to_string();
            let attempts_inner = Arc::clone(&attempts_cl);
            dispatch_across_pool_with_runner(&pool_cl, bytes, Some(&jid), wait, |lease| {
                let id = lease.account_id().to_string();
                attempts_inner.lock().unwrap().push(id.clone());
                match id.as_str() {
                    "img-acc-1" => Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "Muse WebSocket authentication failed (HTTP 403)",
                    )),
                    "img-acc-2" => Err(io::Error::other(
                        "Muse CVM connect failed (HTTP 412 Precondition Failed: token quota)",
                    )),
                    "img-acc-3" => Err(classify_chat_stream_reset(5, "")),
                    "img-acc-4" => Err(io::Error::other("Muse upstream rate limited (HTTP 429)")),
                    "img-acc-5" => {
                        save_image_media(&jid, TINY_VALID_PNG, "png")
                            .expect("save synthetic PNG artifact");
                        Ok(json!({
                            "choices": [{
                                "message": { "content": format!("sandbox:///workspace/{jid}.png") }
                            }]
                        })
                        .to_string())
                    }
                    other => panic!("unexpected pooled account {other}"),
                }
            })
        })
        .expect("pooled image request must fail over across 4 accounts and succeed on 5th");

    assert_eq!(res["status"], "completed");
    assert_eq!(attempts.lock().unwrap().len(), 5);
    assert!(has_image_media(&job_id));
    assert_eq!(pool.cooldown_count(), 4);

    let replay = create_image_with_completion(&req_body, &Config::default(), |_b, _c, _w| {
        panic!("idempotent replay must not invoke upstream completion")
    })
    .expect("idempotent replay must succeed");
    assert_eq!(replay["id"], job_id);
    assert_eq!(replay["status"], "completed");

    let conflicting_body = serde_json::to_vec(&json!({
        "submission_key": "img_sub_key_001",
        "model": "muse-image",
        "aspect_ratio": "16:9",
        "prompt": "Different prompt attempting to hijack existing submission_key"
    }))
    .unwrap();
    let conflict_err =
        create_image_with_completion(&conflicting_body, &Config::default(), |_b, _c, _w| {
            Ok(String::new())
        })
        .expect_err("mismatched parameters on existing submission_key must return AlreadyExists");
    assert_eq!(conflict_err.kind(), io::ErrorKind::AlreadyExists);

    std::env::remove_var("GW_STATE_DIR");
    let _ = std::fs::remove_dir_all(state_dir);
}

#[test]
fn sqlite_video_ledger_survives_16_thread_wal_contention_without_lost_writes() {
    let dir = std::env::temp_dir().join(format!("muse_wal_stress_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("ledger_stress.db");
    let ledger =
        Arc::new(MuseVideoLedger::open(db_path, "mod_muse_ai__").expect("open WAL SQLite ledger"));

    let threads = 16usize;
    let clips_per_thread = 8usize;
    let barrier = Arc::new(Barrier::new(threads));
    let base_ts = now_epoch();

    let mut handles = Vec::with_capacity(threads);
    for t in 0..threads {
        let ledger_cl = Arc::clone(&ledger);
        let barrier_cl = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier_cl.wait();
            for c in 0..clips_per_thread {
                let acc = format!("wal-acc-{}", (t + c) % 4);
                let job = format!("video-wal-{t}-{c}");
                ledger_cl
                    .record_clip(&acc, &job, 1, 15, base_ts + c as u64)
                    .expect("concurrent WAL record_clip must not fail with SQLITE_BUSY");
            }
        }));
    }

    for h in handles {
        h.join().expect("ledger worker thread must not panic");
    }

    let all_stats = ledger.window_stats_all(base_ts + 30);
    let total_clips: u32 = all_stats.values().map(|s| s.clips_7d).sum();
    let total_secs: u32 = all_stats.values().map(|s| s.seconds_7d).sum();
    assert_eq!(total_clips, (threads * clips_per_thread) as u32);
    assert_eq!(total_secs, (threads * clips_per_thread * 15) as u32);

    let _ = std::fs::remove_dir_all(dir);
}
