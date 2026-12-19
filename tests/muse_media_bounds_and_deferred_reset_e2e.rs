//! Multi-layer regression suite for media integrity bounds, `HTTP 302` SSRF redirect blocking,
//! ISO-BMFF `ftyp` MP4 magic-byte enforcement, deferred `ServiceFrameKind::Reset` propagation
//! during `await_media_artifact`, and multipart `"id"` vs `"job_id"` separation.

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use toolcase_gateway::config::Config;
use toolcase_gateway::museai::accounts::{MuseAccount, MuseAccountPool, MuseVideoLedger};
use toolcase_gateway::museai::chat::{
    dispatch_across_pool_with_runner, process_deferred_media_frame, ArtifactWait,
    DeferredFrameOutcome, MediaKind, MuseChatStream,
};
use toolcase_gateway::museai::image::download_remote_image_bytes_capped;
use toolcase_gateway::museai::protocol::{ServiceFrame, ServiceFrameKind};
use toolcase_gateway::museai::video::{
    create_video_with_completion, download_attachment_bytes_capped,
    download_remote_clip_bytes_capped, has_valid_mp4_ftyp_magic, parse_multipart_form,
    video_media_path,
};

static ENV_LOCK: Mutex<()> = Mutex::new(());

const TINY_VALID_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE,
    0x42, 0x60, 0x82,
];

fn synthetic_mp4_header(total_len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; total_len.max(32)];
    buf[0..4].copy_from_slice(&24u32.to_be_bytes());
    buf[4..8].copy_from_slice(b"ftyp");
    buf[8..12].copy_from_slice(b"isom");
    buf[12..16].copy_from_slice(&512u32.to_be_bytes());
    buf[16..24].copy_from_slice(b"isomiso2");
    buf
}

fn spawn_single_http_responder(status_line: &str, headers: &str, body: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("local addr");
    let status = status_line.to_string();
    let hdrs = headers.to_string();
    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut req_buf = [0u8; 2048];
            let _ = stream.read(&mut req_buf);
            let head = format!(
                "{status}\r\n{hdrs}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    format!("http://{addr}/media")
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

#[test]
fn remote_image_and_attachment_downloads_block_truncation_html_and_302_redirects() {
    let mut padded_png = TINY_VALID_PNG.to_vec();
    padded_png.resize(256, 0u8);

    let ok_url = spawn_single_http_responder(
        "HTTP/1.1 200 OK",
        "Content-Type: image/png\r\n",
        padded_png.clone(),
    );
    let got = download_remote_image_bytes_capped(&ok_url, None, 256)
        .expect("exact-cap PNG must download cleanly");
    assert_eq!(got.len(), 256);

    let over_url = spawn_single_http_responder(
        "HTTP/1.1 200 OK",
        "Content-Type: image/png\r\n",
        padded_png.clone(),
    );
    assert!(
        download_remote_image_bytes_capped(&over_url, None, 255).is_none(),
        "oversized remote image (256 > 255) must be rejected, never silently truncated"
    );

    let att_over_url =
        spawn_single_http_responder("HTTP/1.1 200 OK", "Content-Type: image/png\r\n", padded_png);
    assert!(
        download_attachment_bytes_capped(&att_over_url, None, 255).is_none(),
        "oversized attachment must be rejected"
    );

    let html_url = spawn_single_http_responder(
        "HTTP/1.1 200 OK",
        "Content-Type: text/html\r\n",
        b"<html><body>Upstream CDN gateway error</body></html>".to_vec(),
    );
    assert!(download_remote_image_bytes_capped(&html_url, None, 4096).is_none());

    let trap_hits = Arc::new(AtomicUsize::new(0));
    let trap_listener = TcpListener::bind("127.0.0.1:0").expect("bind trap");
    let trap_addr = trap_listener.local_addr().expect("trap addr");
    trap_listener.set_nonblocking(true).expect("nonblocking");
    let trap_hits_cl = Arc::clone(&trap_hits);
    let trap_thread = thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_millis(400);
        while std::time::Instant::now() < deadline {
            if let Ok((mut s, _)) = trap_listener.accept() {
                trap_hits_cl.fetch_add(1, Ordering::SeqCst);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            }
            thread::sleep(Duration::from_millis(15));
        }
    });

    let redirect_hdr = format!("Location: http://{trap_addr}/internal-metadata\r\n");
    let img_302_url = spawn_single_http_responder("HTTP/1.1 302 Found", &redirect_hdr, Vec::new());
    let att_302_url = spawn_single_http_responder("HTTP/1.1 302 Found", &redirect_hdr, Vec::new());

    assert!(download_remote_image_bytes_capped(&img_302_url, None, 4096).is_none());
    assert!(download_attachment_bytes_capped(&att_302_url, None, 4096).is_none());

    trap_thread.join().expect("join trap");
    assert_eq!(
        trap_hits.load(Ordering::SeqCst),
        0,
        "remote image and attachment fetchers must enforce max_redirects=0"
    );
}

#[test]
fn remote_video_clip_enforces_iso_bmff_ftyp_magic_size_bounds_and_no_redirect() {
    assert!(has_valid_mp4_ftyp_magic(&synthetic_mp4_header(128)));
    assert!(!has_valid_mp4_ftyp_magic(
        b"<!DOCTYPE html><html><body>502 Bad Gateway padding...</body></html>"
    ));
    assert!(!has_valid_mp4_ftyp_magic(&[0u8; 64]));

    let valid_clip = synthetic_mp4_header(1500);
    let ok_url = spawn_single_http_responder(
        "HTTP/1.1 200 OK",
        "Content-Type: video/mp4\r\n",
        valid_clip.clone(),
    );
    let got = download_remote_clip_bytes_capped(&ok_url, None, 1024, 1500)
        .expect("valid ISO-BMFF ftyp MP4 within cap must succeed");
    assert_eq!(got.len(), 1500);

    let over_url =
        spawn_single_http_responder("HTTP/1.1 200 OK", "Content-Type: video/mp4\r\n", valid_clip);
    assert!(
        download_remote_clip_bytes_capped(&over_url, None, 1024, 1499).is_none(),
        "truncated remote MP4 exceeding max_bytes must be rejected"
    );

    let html_2kb = "<html><body>CDN Error: ".to_string() + &"x".repeat(2048) + "</body></html>";
    let html_url = spawn_single_http_responder(
        "HTTP/1.1 200 OK",
        "Content-Type: text/html\r\n",
        html_2kb.into_bytes(),
    );
    assert!(
        download_remote_clip_bytes_capped(&html_url, None, 1024, 10_000).is_none(),
        "non-MP4 HTML error body >= 1024 bytes must be rejected by ftyp check"
    );

    let trap_hits = Arc::new(AtomicUsize::new(0));
    let trap_listener = TcpListener::bind("127.0.0.1:0").expect("bind clip trap");
    let trap_addr = trap_listener.local_addr().expect("clip trap addr");
    trap_listener.set_nonblocking(true).expect("nonblocking");
    let trap_hits_cl = Arc::clone(&trap_hits);
    let trap_thread = thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_millis(350);
        while std::time::Instant::now() < deadline {
            if let Ok((mut s, _)) = trap_listener.accept() {
                trap_hits_cl.fetch_add(1, Ordering::SeqCst);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            }
            thread::sleep(Duration::from_millis(15));
        }
    });
    let redirect_hdr = format!("Location: http://{trap_addr}/ssrf-clip\r\n");
    let clip_302_url = spawn_single_http_responder("HTTP/1.1 302 Found", &redirect_hdr, Vec::new());
    assert!(download_remote_clip_bytes_capped(&clip_302_url, None, 32, 4096).is_none());
    trap_thread.join().expect("join clip trap");
    assert_eq!(trap_hits.load(Ordering::SeqCst), 0);
}

#[test]
fn deferred_media_sync_preserves_reset_code5_weekly_quota_and_region_blocks_for_pool_failover() {
    let dir = std::env::temp_dir().join(format!("muse_deferred_reset_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let ledger = Arc::new(
        MuseVideoLedger::open(dir.join("deferred_ledger.db"), "mod_muse_ai__")
            .expect("open ledger"),
    );
    let pool = Arc::new(MuseAccountPool::new(
        (1..=4)
            .map(|i| sample_account(&format!("def-acc-{i}"), i))
            .collect(),
        2,
        120,
        300,
    ));
    pool.attach_ledger(Arc::clone(&ledger));

    let mut clean_stream = MuseChatStream::default();
    let clean_out = process_deferred_media_frame(
        ServiceFrame {
            stream_id: 2,
            kind: ServiceFrameKind::Reset {
                code: 0,
                reason: String::new(),
            },
        },
        &mut clean_stream,
        MediaKind::Video,
    )
    .expect("code=0 empty reset is clean stream EOF");
    assert_eq!(clean_out, DeferredFrameOutcome::Closed);

    let req = br#"{"prompt":"Ocean waves crashing on basalt cliffs at dusk","duration":10}"#;
    let out = dispatch_across_pool_with_runner(
        &pool,
        req,
        Some("video-deferred-001"),
        ArtifactWait::Video,
        |lease| {
            let mut stream = MuseChatStream::default();
            match lease.account_id() {
                "def-acc-1" => {
                    process_deferred_media_frame(
                        ServiceFrame {
                            stream_id: 2,
                            kind: ServiceFrameKind::Reset {
                                code: 5,
                                reason: "You've reached your weekly video generation limit."
                                    .to_string(),
                            },
                        },
                        &mut stream,
                        MediaKind::Video,
                    )?;
                    unreachable!()
                }
                "def-acc-2" => {
                    process_deferred_media_frame(
                        ServiceFrame {
                            stream_id: 2,
                            kind: ServiceFrameKind::Reset {
                                code: 7,
                                reason: "Video generation is not available for the country/region associated with your account.".to_string(),
                            },
                        },
                        &mut stream,
                        MediaKind::Video,
                    )?;
                    unreachable!()
                }
                "def-acc-3" => {
                    process_deferred_media_frame(
                        ServiceFrame {
                            stream_id: 2,
                            kind: ServiceFrameKind::Reset {
                                code: 5,
                                reason: String::new(),
                            },
                        },
                        &mut stream,
                        MediaKind::Video,
                    )?;
                    unreachable!()
                }
                "def-acc-4" => Ok(json!({
                    "choices": [{"message": {"content": "https://cdn.muse.ai/out/final.mp4"}}]
                })
                .to_string()),
                _ => unreachable!("unexpected test pool account"),
            }
        },
    )
    .expect("deferred Reset frames must rotate across pool and succeed on def-acc-4");

    assert!(out.contains("https://cdn.muse.ai/out/final.mp4"));
    let summaries = pool.summaries();
    let acc1 = summaries.iter().find(|s| s.id == "def-acc-1").unwrap();
    let acc2 = summaries.iter().find(|s| s.id == "def-acc-2").unwrap();
    assert!(
        acc1.on_video_cooldown && !acc1.on_cooldown,
        "weekly limit Reset in deferred phase must apply 7-day video-only cooldown"
    );
    assert!(
        acc2.video_region_blocked && !acc2.on_cooldown,
        "region Reset in deferred phase must mark video_region_blocked"
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn multipart_keeps_client_id_separate_from_parent_job_id_for_new_video_creations() {
    let _guard = ENV_LOCK.lock().unwrap();
    let state_dir = std::env::temp_dir().join(format!("muse_mp_id_sep_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&state_dir).unwrap();
    std::env::set_var("GW_STATE_DIR", &state_dir);

    let client_id = format!("video-mp-new-{}", uuid::Uuid::new_v4());
    let boundary = "----MuseMultipartBoundary9912";
    let body = format!(
        "--{boundary}\r\n\
         Content-Disposition: form-data; name=\"id\"\r\n\r\n\
         {client_id}\r\n\
         --{boundary}\r\n\
         Content-Disposition: form-data; name=\"prompt\"\r\n\r\n\
         Golden retriever puppy running through autumn leaves\r\n\
         --{boundary}\r\n\
         Content-Disposition: form-data; name=\"duration\"\r\n\r\n\
         5\r\n\
         --{boundary}--\r\n"
    );

    let parsed: Value =
        parse_multipart_form(body.as_bytes()).expect("multipart form with client id must parse");
    assert_eq!(parsed["id"], client_id);
    assert!(
        parsed.get("job_id").is_none(),
        "multipart 'id' must NEVER be aliased to parent 'job_id'"
    );

    let req_bytes = serde_json::to_vec(&parsed).unwrap();
    let created =
        create_video_with_completion(&req_bytes, &Config::default(), |bytes, _cfg, _wait| {
            let inner: Value = serde_json::from_slice(bytes).unwrap();
            let jid = inner["job_id"].as_str().unwrap();
            let dest = video_media_path(jid);
            if let Some(p) = dest.parent() {
                std::fs::create_dir_all(p).unwrap();
            }
            let status = std::process::Command::new("ffmpeg")
                .args([
                    "-y",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=forestgreen:s=720x1280:d=2:r=24",
                    "-c:v",
                    "libx264",
                    "-pix_fmt",
                    "yuv420p",
                ])
                .arg(&dest)
                .status()
                .expect("run ffmpeg");
            assert!(status.success());
            Ok(json!({
                "choices": [{"message": {"content": format!("sandbox:///workspace/{jid}.mp4")}}]
            })
            .to_string())
        })
        .expect(
            "new video creation with multipart client 'id' must not fail with 404 parent job_id",
        );

    assert_eq!(created["id"], client_id);
    assert_eq!(created["status"], "completed");

    std::env::remove_var("GW_STATE_DIR");
    let _ = std::fs::remove_dir_all(state_dir);
}
