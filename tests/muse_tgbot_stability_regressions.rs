//! End-to-end regression suite for Muse Video & Image `tg-bot` production hardening (BUG-1..6):
//! - BUG-1: Telegram Bot file URL acceptance, bot token redaction (`bot[REDACTED]`), and magic-byte sniffing
//! - BUG-2: Image header dimension probing (`PNG`/`WEBP`/`JPEG`), WebP->JPEG `?format=jpg` conversion,
//!   and single-scene remote video/image caching
//! - BUG-3: Active WebSocket `Message::Ping` heartbeat keepalive during silent CVM render windows
//! - BUG-4: FFmpeg `extract_last_frame_png` end-of-clip accuracy, mixed-audio + silent clip `anullsrc`
//!   preservation, native 24fps, and `<= 320px` JPEG `/thumbnail` extraction
//! - BUG-5: Multi-scene transient scene-level retry (`MAX_SCENE_ATTEMPTS = 2`)
//! - BUG-6: Dedicated `muse_image_queue` vs `muse_video_queue` isolation, `X-Telegram-User-Id`
//!   rate-limit bucket scoping, authenticated polling bypass, and HMAC-SHA256 `callback_url` push webhook

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use toolcase_gateway::config::{Config, ConfigStore};
use toolcase_gateway::http::read_response_head;
use toolcase_gateway::providers::museai::image::media::{
    probe_image_dimensions_from_bytes, save_image_media,
};
use toolcase_gateway::providers::museai::media::ArtifactWait;
use toolcase_gateway::providers::museai::transport::MuseWebSocket;
use toolcase_gateway::providers::museai::video::{
    ensure_video_thumbnail_jpeg, extract_last_frame_png, parse_and_validate_video_request,
    probe_local_video_metadata, redact_sensitive_attachment_url, sniff_image_magic_mime,
    stitch_video_clips_with_aspect,
};
use toolcase_gateway::providers::museai::webhook::compute_hmac_sha256_hex;

static TGBOT_ENV_LOCK: Mutex<()> = Mutex::new(());

fn send_raw_http(
    store: &ConfigStore,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let store_clone = store.clone();
    let srv = thread::spawn(move || {
        let (client, _) = listener.accept().unwrap();
        let _ = toolcase_gateway::routes::route_request(client, &store_clone);
    });

    let mut client = TcpStream::connect(addr).unwrap();
    let mut hdr_block = String::new();
    for (k, v) in headers {
        hdr_block.push_str(&format!("{k}: {v}\r\n"));
    }
    write!(
        client,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:28130\r\n{hdr_block}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .unwrap();
    client.write_all(body).unwrap();
    client.flush().unwrap();

    let head = read_response_head(&mut client).unwrap();
    let mut full_body = head.buffered_body;
    let _ = client.read_to_end(&mut full_body);
    srv.join().unwrap();
    (head.status, head.headers, full_body)
}

#[test]
fn bug1_telegram_extensionless_attachment_accepted_and_bot_token_redacted() {
    let tg_doc_url =
        "https://api.telegram.org/file/bot77889900:AAF-SuperSecretBotToken123/documents/file_42?token=priv99";
    let payload = serde_json::json!({
        "prompt": "Animate this product photo smoothly",
        "aspect_ratio": "9:16",
        "duration": 10,
        "image_url": tg_doc_url
    });

    let parsed = parse_and_validate_video_request(&serde_json::to_vec(&payload).unwrap())
        .expect("extensionless api.telegram.org document URL must validate");

    // Stored / public attachment_url and prompt MUST redact the bot token & query secret!
    let redacted = parsed.attachment_url.as_deref().unwrap();
    assert!(!redacted.contains("AAF-SuperSecretBotToken123"));
    assert!(!redacted.contains("priv99"));
    assert!(redacted.contains("bot[REDACTED]/documents/file_42"));
    assert_eq!(
        redact_sensitive_attachment_url(tg_doc_url),
        "https://api.telegram.org/file/bot[REDACTED]/documents/file_42?token=[REDACTED]"
    );

    let prompt_json: serde_json::Value = serde_json::from_slice(&parsed.request_json).unwrap();
    let prompt_str = prompt_json["messages"][0]["content"].as_str().unwrap();
    assert!(
        !prompt_str.contains("AAF-SuperSecretBotToken123"),
        "LLM prompt sent to Meta Muse must never leak TELEGRAM_BOT_TOKEN"
    );
    // Meanwhile internal download item keeps raw external_url for CVM staging
    assert_eq!(
        prompt_json["attachment_items"][0]["external_url"]
            .as_str()
            .unwrap(),
        tg_doc_url
    );

    // Magic-byte sniffer rejects HTML error pages disguised as images
    assert_eq!(
        sniff_image_magic_mime(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"),
        Some("image/png")
    );
    assert_eq!(
        sniff_image_magic_mime(b"\xFF\xD8\xFF\xE0\x00\x10JFIF"),
        Some("image/jpeg")
    );
    assert_eq!(
        sniff_image_magic_mime(b"RIFF\x24\x00\x00\x00WEBPVP8 "),
        Some("image/webp")
    );
    assert_eq!(sniff_image_magic_mime(b"<html>404 Not Found</html>"), None);
}

#[test]
fn bug3_websocket_sends_active_ping_keepalive_during_quiet_render_pause() {
    let _guard = TGBOT_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("GW_MUSEAI_WS_HEARTBEAT_SECS", "1");

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let received_pings = Arc::new(AtomicUsize::new(0));
    let pings_srv = Arc::clone(&received_pings);

    let srv = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut ws = tungstenite::accept(tcp).unwrap();
        // Stay silent > 1.2s so client triggers active Ping keepalive, verify Ping arrives, then send Binary!
        let msg = ws.read().unwrap();
        if let tungstenite::Message::Ping(payload) = msg {
            assert_eq!(payload, b"muse-hb");
            pings_srv.fetch_add(1, Ordering::SeqCst);
            ws.send(tungstenite::Message::Pong(payload)).unwrap();
        }
        thread::sleep(Duration::from_millis(100));
        ws.send(tungstenite::Message::Binary(b"cvm-video-ready".to_vec()))
            .unwrap();
    });

    let mut client = MuseWebSocket::connect(
        &format!("ws://127.0.0.1:{port}/v1/noise"),
        "http://127.0.0.1",
        "",
    )
    .unwrap();
    let frame = client.read_binary().unwrap();
    std::env::remove_var("GW_MUSEAI_WS_HEARTBEAT_SECS");
    srv.join().unwrap();

    assert_eq!(frame, b"cvm-video-ready");
    assert!(
        received_pings.load(Ordering::SeqCst) >= 1,
        "MuseWebSocket must actively send Ping keepalive during silent CVM render intervals"
    );
}

#[test]
fn bug4_ffmpeg_extracts_true_end_frame_preserves_mixed_audio_and_builds_thumbnail() {
    let tmp = std::env::temp_dir().join(format!("muse_ffmpeg_tgbot_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).unwrap();

    // 1. Create a 2s clip where 0..1s is pure RED and 1..2s is pure GREEN, plus 440Hz sine audio
    let clip1 = tmp.join("clip1_red_then_green_audio.mp4");
    let st1 = Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=320x568:d=1:r=24",
            "-f",
            "lavfi",
            "-i",
            "color=c=green:s=320x568:d=1:r=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2",
            "-filter_complex",
            "[0:v][1:v]concat=n=2:v=1:a=0,format=yuv420p[v]",
            "-map",
            "[v]",
            "-map",
            "2:a",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-c:a",
            "aac",
        ])
        .arg(&clip1)
        .status()
        .unwrap();
    assert!(st1.success());

    // Verify extract_last_frame_png extracts valid PNG dimensions (320x568) and raw RGB pixel at end is GREEN (G > R)!
    let last_png = extract_last_frame_png(&clip1).expect("extract last frame");
    assert_eq!(
        probe_image_dimensions_from_bytes(&last_png),
        Some((320, 568))
    );
    let png_file = tmp.join("last.png");
    std::fs::write(&png_file, &last_png).unwrap();
    let rgb_out = Command::new("ffmpeg")
        .args([
            "-loglevel",
            "error",
            "-i",
            png_file.to_str().unwrap(),
            "-vf",
            "scale=1:1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-",
        ])
        .output()
        .unwrap();
    assert_eq!(rgb_out.stdout.len(), 3);
    let (r, g, _b) = (rgb_out.stdout[0], rgb_out.stdout[1], rgb_out.stdout[2]);
    assert!(
        g > r + 50,
        "Last frame must come from the GREEN second half (t~2.0s), not RED start (t=0.0s): RGB=({r},{g},{_b})"
    );

    // 2. Create Clip 2 WITHOUT audio (silent video-only clip, slightly different resolution 360x640)
    let clip2 = tmp.join("clip2_silent.mp4");
    let st2 = Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=360x640:d=1:r=24",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&clip2)
        .status()
        .unwrap();
    assert!(st2.success());

    // Stitch Clip 1 (with audio) + Clip 2 (silent) -> MUST preserve audio track (`has_audio == true`)!
    let stitched = tmp.join("stitched_mixed.mp4");
    stitch_video_clips_with_aspect(&[clip1, clip2], &stitched, Some("9:16"))
        .expect("mixed audio/silent stitch must succeed");
    let meta = probe_local_video_metadata(&stitched).expect("probe stitched metadata");
    assert_eq!((meta.width, meta.height), (720, 1280));
    assert!(
        meta.has_audio,
        "Mixed audio + silent multi-scene stitch must preserve audio via anullsrc"
    );
    assert!(meta.duration_secs >= 2.5);

    // 3. Thumbnail extraction produces valid JPEG <= 320px & < 200 KB
    let thumb = tmp.join("stitched.thumb.jpg");
    ensure_video_thumbnail_jpeg(&stitched, &thumb).expect("thumbnail jpeg");
    let thumb_bytes = std::fs::read(&thumb).unwrap();
    assert_eq!(sniff_image_magic_mime(&thumb_bytes), Some("image/jpeg"));
    assert!(thumb_bytes.len() < 200 * 1024);
    let (tw, th) = probe_image_dimensions_from_bytes(&thumb_bytes).expect("jpeg dims");
    assert!(
        tw <= 320 && th <= 320,
        "Thumbnail dims ({tw}x{th}) must fit <= 320px"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn bug2_bug5_bug6_webp_to_jpeg_scene_retry_webhook_and_tgbot_rate_limit_isolation() {
    let _guard = TGBOT_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let iso_dir = std::env::temp_dir().join(format!("muse_tgbot_iso_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&iso_dir).unwrap();
    std::env::set_var("GW_STATE_DIR", &iso_dir);
    std::env::set_var("GW_API_KEY", "tgbot-secret-key");

    // 1. Save a real WebP image for job `img-webp-tg1` and verify `?format=jpg` converts to JPEG!
    let webp_path = iso_dir.join("sample.webp");
    let st_webp = Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=orange:s=640x640:d=0.1",
            "-frames:v",
            "1",
        ])
        .arg(&webp_path)
        .status()
        .unwrap();
    assert!(st_webp.success());
    let webp_bytes = std::fs::read(&webp_path).unwrap();
    assert_eq!(
        probe_image_dimensions_from_bytes(&webp_bytes),
        Some((640, 640))
    );
    save_image_media("img-webp-tg1", &webp_bytes, "webp").unwrap();

    let store = ConfigStore::new(Config::default(), iso_dir.join(".env"));
    // Verify dedicated image queue is distinct from video queue
    assert!(!Arc::ptr_eq(&store.muse_queue(), &store.muse_image_queue()));

    let (st_jpg, hdrs_jpg, jpg_body) = send_raw_http(
        &store,
        "GET",
        "/muse-ai/v1/images/img-webp-tg1/content?format=jpg",
        &[("Authorization", "Bearer tgbot-secret-key")],
        b"",
    );
    assert_eq!(st_jpg, 200);
    assert_eq!(sniff_image_magic_mime(&jpg_body), Some("image/jpeg"));
    assert!(hdrs_jpg
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v == "image/jpeg"));

    // 2. Verify BUG-5 scene-level retry + HMAC-SHA256 webhook delivery on multi-scene video!
    let hook_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let hook_port = hook_listener.local_addr().unwrap().port();
    let hook_captured = Arc::new(Mutex::new(None::<(String, String, Vec<u8>)>));
    let hook_captured_srv = Arc::clone(&hook_captured);
    let hook_srv = thread::spawn(move || {
        let (mut sock, _) = hook_listener.accept().unwrap();
        let req = toolcase_gateway::http::read_request(&mut sock).unwrap();
        let ts = toolcase_gateway::http::header_value(&req.headers, "x-muse-timestamp")
            .unwrap_or("")
            .to_string();
        let sig = toolcase_gateway::http::header_value(&req.headers, "x-muse-signature-256")
            .unwrap_or("")
            .to_string();
        *hook_captured_srv.lock().unwrap() = Some((ts, sig, req.body));
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .unwrap();
    });

    // Multi-scene with 2 scenes where Scene 2 fails on attempt 1 and succeeds on attempt 2!
    let scene_calls = Arc::new(AtomicUsize::new(0));
    let scene_calls_cl = Arc::clone(&scene_calls);
    let ms_body = serde_json::json!({
        "id": "vid-retry-hook-1",
        "aspect_ratio": "9:16",
        "continuity": false,
        "callback_url": format!("http://127.0.0.1:{hook_port}/hooks/muse"),
        "callback_secret": "tg-hmac-secret-99",
        "callback_metadata": {"chat_id": -100998877, "message_id": 321},
        "scenes": [
            {"prompt": "Scene one sunrise", "duration": 10},
            {"prompt": "Scene two bakery", "duration": 10}
        ]
    });
    let ms_res = toolcase_gateway::museai::video::create_video_with_completion(
        &serde_json::to_vec(&ms_body).unwrap(),
        &Config::default(),
        move |_body, _cfg, wait| {
            assert_eq!(wait, ArtifactWait::Video);
            let n = scene_calls_cl.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 2 {
                // Transient network timeout on Scene 2 attempt 1 -> must be retried!
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "transient CVM frame timeout",
                ));
            }
            Ok(serde_json::json!({
                "choices": [{"message": {"content": "https://scontent.xx.fbcdn.net/v/clip.mp4"}}],
                "thread_id": "thr-retry-1"
            })
            .to_string())
        },
    )
    .expect("scene 2 transient failure must recover on retry");

    assert_eq!(
        scene_calls.load(Ordering::SeqCst),
        3,
        "Expected 1 call for Scene 1 + 2 calls (1 fail + 1 retry) for Scene 2"
    );
    assert_eq!(ms_res["completed_scenes"], 2);

    hook_srv.join().unwrap();
    let (ts, sig, raw_hook_body) = hook_captured
        .lock()
        .unwrap()
        .take()
        .expect("webhook received");
    let mut signed_input = Vec::new();
    signed_input.extend_from_slice(ts.as_bytes());
    signed_input.push(b'.');
    signed_input.extend_from_slice(&raw_hook_body);
    let expected_sig = format!(
        "sha256={}",
        compute_hmac_sha256_hex(b"tg-hmac-secret-99", &signed_input)
    );
    assert_eq!(sig, expected_sig);
    let hook_json: serde_json::Value = serde_json::from_slice(&raw_hook_body).unwrap();
    assert_eq!(hook_json["event"], "video.completed");
    assert_eq!(hook_json["callback_metadata"]["chat_id"], -100998877);

    // 3. Verify BUG-6 rate-limit scoping: X-Telegram-User-Id isolates users & authenticated polling bypasses!
    assert_eq!(
        toolcase_gateway::runtime::rate_limit::classify_route_with_auth(
            "GET",
            "/muse-ai/v1/videos/vid-retry-hook-1",
            true
        ),
        toolcase_gateway::runtime::rate_limit::RateLimitTier::Bypass
    );
    let key_u1 = toolcase_gateway::runtime::rate_limit::extract_scoped_rate_limit_key(
        Some("203.0.113.50:55000".parse().unwrap()),
        &[("X-Telegram-User-Id".into(), "111222".into())],
        false,
        true,
    );
    let key_u2 = toolcase_gateway::runtime::rate_limit::extract_scoped_rate_limit_key(
        Some("203.0.113.50:55000".parse().unwrap()),
        &[("X-Telegram-User-Id".into(), "333444".into())],
        false,
        true,
    );
    assert_eq!(key_u1, "tguser:111222");
    assert_eq!(key_u2, "tguser:333444");

    std::env::remove_var("GW_API_KEY");
    std::env::remove_var("GW_STATE_DIR");
    let _ = std::fs::remove_dir_all(&iso_dir);
}
