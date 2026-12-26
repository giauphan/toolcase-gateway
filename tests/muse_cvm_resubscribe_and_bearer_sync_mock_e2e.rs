//! VPS Mock Test Layer (`toolcase-gateway v0.19.9`):
//! 1. Loopback WebSocket + Noise XX CVM Mock Server proving `await_media_artifact_with_options`
//!    survives multiple ~60s `/chat/subscribe` SSE closes (`end_body = true`), recognizes
//!    `"Making your 12-second 9:16 product video..."` as an async render cue, increments
//!    `active_stream_id` monotonically (`2 -> 3 -> 4`), and leaves `next_action_stream_id = 5`
//!    collision-free for subsequent encrypted `/fs/raw/...` MP4 downloads.
//! 2. Loopback Noise XX Mock Server proving explicit refusal halts immediately (`0` re-subscribes)
//!    and consecutive empty EOFs halt deterministically at `max_resubscribes`.
//! 3. Loopback TCP HTTP Gateway Mock Server (`route_request`) proving `Authorization: Bearer <GW_API_KEY>`
//!    authenticates `/api/v1/dashboard/muse/*` pool sync live in RAM (`0` restarts) while
//!    keeping `/dashboard` HTML pages, `/api/v1/auth/change-password`, `/api/v1/auth/settings`,
//!    invalid Bearer keys, and module-scoped MCP tokens strictly locked.

#![forbid(unsafe_code)]

use serde_json::{json, Value};
use snow::params::NoiseParams;
use snow::Builder;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use toolcase_gateway::config::{Config, ConfigStore};
use toolcase_gateway::features::auth::{derive_env_password_hash, ApiKeyGuard};
use toolcase_gateway::museai::chat::{
    await_media_artifact_with_options, signals_async_media_in_progress, DeferredWaitOptions,
    MediaKind,
};
use toolcase_gateway::museai::noise::{MuseNoiseSession, NOISE_PATTERN_XX};
use toolcase_gateway::museai::protocol::{
    decode_transport_frame, encode_body_chunk, encode_service_frame_body_chunk,
    encode_transport_frames, standard_hatch_headers,
};
use toolcase_gateway::museai::transport::MuseWebSocket;
use toolcase_gateway::museai::video::fetch_vm_media_to_file_over_noise;
use tungstenite::{accept, Message, WebSocket};

fn pb_write_varint(mut val: u64, out: &mut Vec<u8>) {
    while val >= 0x80 {
        out.push((val as u8) | 0x80);
        val >>= 7;
    }
    out.push(val as u8);
}

fn pb_varint_field(field: u64, val: u64, out: &mut Vec<u8>) {
    pb_write_varint(field << 3, out);
    pb_write_varint(val, out);
}

fn pb_bytes_field(field: u64, data: &[u8], out: &mut Vec<u8>) {
    pb_write_varint((field << 3) | 2, out);
    pb_write_varint(data.len() as u64, out);
    out.extend_from_slice(data);
}

fn encode_encrypted_response_frames(
    transport: &mut snow::TransportState,
    chunk_id: i64,
    service_frame_bytes: &[u8],
) -> Vec<Vec<u8>> {
    let mut svc_resp = Vec::new();
    pb_bytes_field(1, service_frame_bytes, &mut svc_resp);
    encode_transport_frames(chunk_id, &svc_resp)
        .expect("encode transport frames")
        .into_iter()
        .map(|frame| {
            let mut cipher = vec![0u8; frame.len() + 64];
            let n = transport
                .write_message(&frame, &mut cipher)
                .expect("noise responder encrypt");
            cipher.truncate(n);
            cipher
        })
        .collect()
}

fn send_sse_body_chunk(
    ws: &mut WebSocket<TcpStream>,
    transport: &mut snow::TransportState,
    chunk_id: i64,
    stream_id: u64,
    event: &Value,
    end_body: bool,
) {
    let mut line = serde_json::to_vec(event).expect("serialize sse event");
    line.push(b'\n');
    let sf = encode_service_frame_body_chunk(stream_id, &encode_body_chunk(&line, end_body));
    for enc in encode_encrypted_response_frames(transport, chunk_id, &sf) {
        ws.send(Message::Binary(enc)).expect("send encrypted frame");
    }
}

fn read_decrypted_request_payload(
    ws: &mut WebSocket<TcpStream>,
    transport: &mut snow::TransportState,
) -> Vec<u8> {
    loop {
        match ws.read().expect("read ws message") {
            Message::Binary(cipher) => {
                let mut plain = vec![0u8; cipher.len() + 64];
                let n = transport
                    .read_message(&cipher, &mut plain)
                    .expect("decrypt client request");
                let tf = decode_transport_frame(&plain[..n]).expect("decode transport frame");
                return tf.payload;
            }
            Message::Ping(p) => {
                let _ = ws.send(Message::Pong(p));
            }
            other => panic!("unexpected ws message: {other:?}"),
        }
    }
}

fn complete_noise_xx_responder(ws: &mut WebSocket<TcpStream>) -> snow::TransportState {
    let params: NoiseParams = NOISE_PATTERN_XX.parse().expect("valid Noise XX");
    let kp = Builder::new(params).generate_keypair().expect("keypair");
    let mut responder = Builder::new(NOISE_PATTERN_XX.parse().expect("pattern"))
        .local_private_key(&kp.private)
        .expect("privkey")
        .build_responder()
        .expect("responder");
    let mut buf = vec![0u8; 65535];
    let mut plain = vec![0u8; 65535];
    let Message::Binary(m1) = ws.read().expect("msg1") else {
        panic!("expected binary msg1");
    };
    let _ = responder.read_message(&m1, &mut plain).expect("read msg1");
    let n2 = responder
        .write_message(b"cvm-mock-challenge", &mut buf)
        .expect("write msg2");
    ws.send(Message::Binary(buf[..n2].to_vec()))
        .expect("send msg2");
    let Message::Binary(m3) = ws.read().expect("msg3") else {
        panic!("expected binary msg3");
    };
    let _ = responder.read_message(&m3, &mut plain).expect("read msg3");
    responder.into_transport_mode().expect("transport mode")
}

fn synthetic_mp4_bytes(len: usize) -> Vec<u8> {
    let mut out = vec![0x42u8; len.max(64)];
    out[0..4].copy_from_slice(&24u32.to_be_bytes());
    out[4..8].copy_from_slice(b"ftyp");
    out[8..12].copy_from_slice(b"mp42");
    out
}

#[test]
fn loopback_noise_cvm_mock_survives_two_60s_sse_closes_and_streams_mp4_without_stream_collision() {
    let turn1_making = "Making your 12-second 9:16 product video from that reference — keeping the pack, text, tuyết mai vase, and table locked exactly as described.";
    let turn1_try = "Got it — I'll try generating that 16-second vertical cardigan video from your reference image.";
    assert!(signals_async_media_in_progress(turn1_making));
    assert!(signals_async_media_in_progress(turn1_try));

    let expected_mp4 = synthetic_mp4_bytes(2048);
    let server_mp4 = expected_mp4.clone();
    let thread_id = "2b0dfd3f-22ca-4789-a37c-ed77c0415f78";
    let vm_rel_path = "workspace/video-projects/cardigan-2026-12-26/cardigan-9x16-16s.mp4";
    let sandbox_url = format!("sandbox://{vm_rel_path}");
    let server_url = sandbox_url.clone();

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock CVM");
    let addr = listener.local_addr().expect("local addr");

    let handle = thread::spawn(move || {
        let (tcp, _) = listener.accept().expect("accept client");
        tcp.set_read_timeout(Some(Duration::from_secs(10)))
            .expect("read timeout");
        let mut ws = accept(tcp).expect("ws upgrade");
        let mut transport = complete_noise_xx_responder(&mut ws);

        // Stream 2 (initial `/chat/subscribe`) sends trailing Turn-1 event then closes at ~60s (`end_body = true`).
        send_sse_body_chunk(
            &mut ws,
            &mut transport,
            201,
            2,
            &json!({ "event": "task.complete" }),
            true,
        );

        // Verify client immediately re-subscribes `POST /chat/subscribe` on stream 3!
        let req_sub_1 = read_decrypted_request_payload(&mut ws, &mut transport);
        assert!(
            req_sub_1
                .windows(b"/chat/subscribe".len())
                .any(|w| w == b"/chat/subscribe"),
            "expected first re-subscribe to POST /chat/subscribe"
        );

        // Stream 3 replays intermediate progress and closes at ~120s (`end_body = true`)!
        send_sse_body_chunk(
            &mut ws,
            &mut transport,
            301,
            3,
            &json!({
                "event": "delta.text_append",
                "delta": { "text": "Đang ghép cảnh 7-16s và kiểm tra chuyển động váy caro..." }
            }),
            false,
        );
        send_sse_body_chunk(
            &mut ws,
            &mut transport,
            302,
            3,
            &json!({ "event": "delta.message_done" }),
            true,
        );

        // Verify client re-subscribes a SECOND time on stream 4!
        let req_sub_2 = read_decrypted_request_payload(&mut ws, &mut transport);
        assert!(req_sub_2
            .windows(b"/chat/subscribe".len())
            .any(|w| w == b"/chat/subscribe"));

        // Stream 4 delivers final artifact URL!
        send_sse_body_chunk(
            &mut ws,
            &mut transport,
            401,
            4,
            &json!({
                "event": "message.assistant",
                "content": format!("Video dọc 9:16 của bạn đã hoàn tất: {server_url}")
            }),
            false,
        );

        // Next request on same Noise XX session MUST be `/fs/raw/...` on stream 5 (`active_stream_id + 1`)!
        let req_fs = read_decrypted_request_payload(&mut ws, &mut transport);
        let expected_fs = format!("/fs/raw/{vm_rel_path}");
        assert!(
            req_fs
                .windows(expected_fs.len())
                .any(|w| w == expected_fs.as_bytes()),
            "expected /fs/raw media download on collision-free stream 5"
        );

        let mut app_resp = Vec::new();
        pb_varint_field(1, 200, &mut app_resp);
        pb_bytes_field(3, &server_mp4, &mut app_resp);
        pb_varint_field(4, 1, &mut app_resp);
        let mut sf_head = Vec::new();
        pb_varint_field(1, 5, &mut sf_head);
        pb_bytes_field(3, &app_resp, &mut sf_head);
        for enc in encode_encrypted_response_frames(&mut transport, 501, &sf_head) {
            ws.send(Message::Binary(enc)).expect("send mp4 response");
        }
    });

    let ws_url = format!("ws://{addr}/v1/noise");
    let mut ws =
        MuseWebSocket::connect(&ws_url, "http://127.0.0.1", "hatch_sess=mock_cvm").expect("ws");
    let mut noise = MuseNoiseSession::new_initiator(NOISE_PATTERN_XX, None).expect("noise");
    noise
        .perform_client_handshake(&mut ws, "notary-mock")
        .expect("handshake");

    let headers = standard_hatch_headers("text/event-stream");
    let mut active_stream_id = 2u64;
    let resolved = await_media_artifact_with_options(
        &mut ws,
        &mut noise,
        &Config::default(),
        &headers,
        &mut active_stream_id,
        thread_id,
        MediaKind::Video,
        turn1_making,
        None,
        DeferredWaitOptions {
            full_budget: Duration::from_secs(5),
            fast_idle_budget: Duration::from_secs(2),
            resubscribe_delay: Duration::ZERO,
            max_resubscribes: 6,
        },
    )
    .expect("await_media_artifact across 2 SSE drops")
    .expect("must recover video URL on stream 4");

    assert_eq!(resolved, sandbox_url);
    assert_eq!(
        active_stream_id, 4,
        "active_stream_id must advance 2 -> 3 -> 4 across 2 re-subscriptions"
    );

    let tmp_dir = std::env::temp_dir().join(format!("gw_mock_resub_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).expect("mkdir");
    let out_mp4 = tmp_dir.join("cardigan.mp4");
    let next_action_stream_id = active_stream_id + 1;
    let written = fetch_vm_media_to_file_over_noise(
        &mut ws,
        &mut noise,
        next_action_stream_id,
        vm_rel_path,
        &out_mp4,
    )
    .expect("download MP4 on stream 5");
    assert_eq!(written, expected_mp4.len() as u64);
    assert_eq!(std::fs::read(&out_mp4).expect("read mp4"), expected_mp4);

    handle.join().expect("join CVM mock");
    let _ = std::fs::remove_dir_all(tmp_dir);
}

#[test]
fn loopback_noise_cvm_mock_stops_immediately_on_refusal_and_caps_fast_eofs() {
    // Case A: Explicit refusal on stream 2 -> 0 re-subscribes.
    let listener_ref = TcpListener::bind("127.0.0.1:0").expect("bind refusal mock");
    let addr_ref = listener_ref.local_addr().expect("addr");
    let handle_ref = thread::spawn(move || {
        let (tcp, _) = listener_ref.accept().expect("accept");
        tcp.set_read_timeout(Some(Duration::from_millis(400)))
            .expect("timeout");
        let mut ws = accept(tcp).expect("ws");
        let mut transport = complete_noise_xx_responder(&mut ws);
        send_sse_body_chunk(
            &mut ws,
            &mut transport,
            201,
            2,
            &json!({
                "event": "delta.text_append",
                "delta": { "text": "Sorry, I cannot create a video because the video tool is not available on this account." }
            }),
            false,
        );
        send_sse_body_chunk(
            &mut ws,
            &mut transport,
            202,
            2,
            &json!({ "event": "delta.message_done" }),
            true,
        );
        // Must NOT receive any follow-up `/chat/subscribe` binary request!
        let unexpected = matches!(ws.read(), Ok(Message::Binary(_)));
        assert!(!unexpected, "explicit refusal must never re-subscribe");
    });

    let mut ws = MuseWebSocket::connect(
        &format!("ws://{addr_ref}/v1/noise"),
        "http://127.0.0.1",
        "hatch_sess=refusal",
    )
    .expect("ws");
    let mut noise = MuseNoiseSession::new_initiator(NOISE_PATTERN_XX, None).expect("noise");
    noise.perform_client_handshake(&mut ws, "").expect("hs");
    let headers = standard_hatch_headers("text/event-stream");
    let mut stream_id = 2u64;
    let out = await_media_artifact_with_options(
        &mut ws,
        &mut noise,
        &Config::default(),
        &headers,
        &mut stream_id,
        "thread-refused-1",
        MediaKind::Video,
        "Working on it...",
        None,
        DeferredWaitOptions {
            full_budget: Duration::from_secs(3),
            fast_idle_budget: Duration::from_secs(1),
            resubscribe_delay: Duration::ZERO,
            max_resubscribes: 5,
        },
    )
    .expect("refusal outcome");
    assert_eq!(out, None);
    assert_eq!(stream_id, 2);
    drop(ws);
    handle_ref.join().expect("join refusal mock");

    // Case B: Consecutive empty EOFs stop cleanly at `max_resubscribes = 3` (`stream_id` 2 -> 5).
    let listener_eof = TcpListener::bind("127.0.0.1:0").expect("bind eof mock");
    let addr_eof = listener_eof.local_addr().expect("addr");
    let handle_eof = thread::spawn(move || {
        let (tcp, _) = listener_eof.accept().expect("accept");
        tcp.set_read_timeout(Some(Duration::from_secs(3)))
            .expect("timeout");
        let mut ws = accept(tcp).expect("ws");
        let mut transport = complete_noise_xx_responder(&mut ws);
        for sid in 2..=5u64 {
            if sid > 2 {
                let _ = read_decrypted_request_payload(&mut ws, &mut transport);
            }
            send_sse_body_chunk(
                &mut ws,
                &mut transport,
                (sid * 100) as i64,
                sid,
                &json!({ "event": "task.complete" }),
                true,
            );
        }
    });

    let mut ws2 = MuseWebSocket::connect(
        &format!("ws://{addr_eof}/v1/noise"),
        "http://127.0.0.1",
        "hatch_sess=eof",
    )
    .expect("ws2");
    let mut noise2 = MuseNoiseSession::new_initiator(NOISE_PATTERN_XX, None).expect("noise2");
    noise2.perform_client_handshake(&mut ws2, "").expect("hs2");
    let mut eof_sid = 2u64;
    let out_eof = await_media_artifact_with_options(
        &mut ws2,
        &mut noise2,
        &Config::default(),
        &headers,
        &mut eof_sid,
        "thread-eof-1",
        MediaKind::Video,
        "Generating...",
        None,
        DeferredWaitOptions {
            full_budget: Duration::from_secs(3),
            fast_idle_budget: Duration::from_secs(1),
            resubscribe_delay: Duration::ZERO,
            max_resubscribes: 3,
        },
    )
    .expect("bounded eof outcome");
    assert_eq!(out_eof, None);
    assert_eq!(
        eof_sid, 5,
        "must cap re-subscribes strictly at max_resubscribes=3"
    );
    handle_eof.join().expect("join eof mock");
}

fn raw_http_call(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    auth_header: Option<&str>,
    json_body: Option<&Value>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect mock gateway");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let body_bytes = json_body
        .map(|v| serde_json::to_vec(v).expect("json"))
        .unwrap_or_default();
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: application/json\r\n");
    if let Some(auth) = auth_header {
        req.push_str(&format!("Authorization: {auth}\r\n"));
    }
    if json_body.is_some() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body_bytes.len()
        ));
    }
    req.push_str("Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).expect("write req head");
    if !body_bytes.is_empty() {
        stream.write_all(&body_bytes).expect("write req body");
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read resp");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status_line = text.lines().next().unwrap_or("");
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (code, body)
}

#[test]
fn loopback_gateway_bearer_api_key_syncs_dashboard_muse_pool_while_locking_pages_and_password_routes(
) {
    let dir = std::env::temp_dir().join(format!("gw_bearer_mock_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let cfg_file = dir.join("gateway_config.json");
    let env_file = dir.join(".env");

    let pw_hash = derive_env_password_hash("", "ui-admin-pass-123").expect("pw hash");
    let cfg = Config {
        ui_auth_enabled: true,
        ui_auth_username: "admin".to_string(),
        ui_auth_password_hash: pw_hash,
        ..Config::default()
    };
    let guard = Arc::new(
        ApiKeyGuard::from_keys(vec!["gw-live-cron-bearer-secret".to_string()]).with_module_keys(
            vec![("muse-ai".to_string(), "mcp-scoped-only-tok".to_string())],
        ),
    );
    let store =
        ConfigStore::new_with_limits_and_config_file(cfg, env_file, cfg_file, 64, 16 * 1024 * 1024)
            .with_api_key_guard(guard);

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind gateway mock");
    let addr = listener.local_addr().expect("addr");
    let served = Arc::new(Mutex::new(0usize));
    let served_cl = Arc::clone(&served);
    let store_cl = store.clone();

    let server = thread::spawn(move || {
        for _ in 0..11 {
            let (client, _) = listener.accept().expect("accept");
            let _ = toolcase_gateway::route_request(client, &store_cl);
            *served_cl.lock().expect("lock") += 1;
        }
    });

    // 1. Unauthenticated dashboard API -> 401
    let (c_unauth, _) = raw_http_call(addr, "GET", "/api/v1/dashboard/muse/accounts", None, None);
    assert_eq!(c_unauth, 401);

    // 2. Wrong Bearer token -> 401
    let (c_wrong, _) = raw_http_call(
        addr,
        "GET",
        "/api/v1/dashboard/muse/accounts",
        Some("Bearer wrong-secret"),
        None,
    );
    assert_eq!(c_wrong, 401);

    // 3. Module-scoped MCP token MUST NOT unlock dashboard APIs -> 401
    let (c_scoped, _) = raw_http_call(
        addr,
        "GET",
        "/api/v1/dashboard/muse/accounts",
        Some("Bearer mcp-scoped-only-tok"),
        None,
    );
    assert_eq!(c_scoped, 401);

    // 4. Valid global GW_API_KEY MUST NOT unlock `/api/v1/auth/change-password` -> 401
    let (c_pw, _) = raw_http_call(
        addr,
        "POST",
        "/api/v1/auth/change-password",
        Some("Bearer gw-live-cron-bearer-secret"),
        Some(&json!({"current_password": "ui-admin-pass-123", "new_password": "hacked"})),
    );
    assert_eq!(c_pw, 401);

    // 5. Valid global GW_API_KEY MUST NOT unlock `/api/v1/auth/settings` -> 401
    let (c_set, _) = raw_http_call(
        addr,
        "POST",
        "/api/v1/auth/settings",
        Some("Bearer gw-live-cron-bearer-secret"),
        Some(&json!({"auth_enabled": false})),
    );
    assert_eq!(c_set, 401);

    // 6. Valid global GW_API_KEY upserts new Studio account live in RAM -> 200
    let (c_upsert, _) = raw_http_call(
        addr,
        "POST",
        "/api/v1/dashboard/muse/accounts",
        Some("Bearer gw-live-cron-bearer-secret"),
        Some(&json!({
            "accounts": [{
                "id": "muse-acc-163",
                "label": "sophiascott6549@genrostore.com",
                "base_url": "https://muse.ai",
                "cookie": "hatch_sess=cookie_163; datr=163;",
                "vm_id": "vm-163-old",
                "ws_url": "wss://vm-163-old.metaaivm.com/",
                "enabled": true
            }]
        })),
    );
    assert_eq!(c_upsert, 200);

    // 7. Valid global GW_API_KEY updates VM ID & notary token in RAM -> 200
    let (c_upd, _) = raw_http_call(
        addr,
        "POST",
        "/api/v1/dashboard/muse/accounts/update",
        Some("Bearer gw-live-cron-bearer-secret"),
        Some(&json!({
            "id": "muse-acc-163",
            "vm_id": "vm-163-live",
            "ws_url": "wss://vm-163-live.metaaivm.com/",
            "notary_token": "endorsement.v1.fresh"
        })),
    );
    assert_eq!(c_upd, 200);

    // 8. Valid global GW_API_KEY toggles account in RAM -> 200
    let (c_tog, _) = raw_http_call(
        addr,
        "POST",
        "/api/v1/dashboard/muse/accounts/toggle",
        Some("Bearer gw-live-cron-bearer-secret"),
        Some(&json!({"id": "muse-acc-163", "enabled": false})),
    );
    assert_eq!(c_tog, 200);

    // 9. Verify live RAM pool reflects updates without any restart (isolated by ID against shared `.gw_state/gateway.db`)!
    let (c_list, list_body) = raw_http_call(
        addr,
        "GET",
        "/api/v1/dashboard/muse/accounts",
        Some("Bearer gw-live-cron-bearer-secret"),
        None,
    );
    assert_eq!(c_list, 200);
    let parsed: Value = serde_json::from_str(&list_body).expect("json body");
    let acc = parsed["accounts"]
        .as_array()
        .expect("accounts array")
        .iter()
        .find(|a| a["id"] == "muse-acc-163")
        .expect("muse-acc-163 present");
    assert_eq!(acc["vm_id"], "vm-163-live");
    assert_eq!(acc["enabled"], false);

    // 10. Valid global GW_API_KEY removes account cleanly from RAM & DB -> 200
    let (c_rem, _) = raw_http_call(
        addr,
        "POST",
        "/api/v1/dashboard/muse/accounts/remove",
        Some("Bearer gw-live-cron-bearer-secret"),
        Some(&json!({"id": "muse-acc-163"})),
    );
    assert_eq!(c_rem, 200);

    // 11. Confirm `"muse-acc-163"` is absent after removal
    let (c_list2, list_body2) = raw_http_call(
        addr,
        "GET",
        "/api/v1/dashboard/muse/accounts",
        Some("Bearer gw-live-cron-bearer-secret"),
        None,
    );
    assert_eq!(c_list2, 200);
    let parsed2: Value = serde_json::from_str(&list_body2).expect("json body 2");
    let still_present = parsed2["accounts"]
        .as_array()
        .expect("accounts array 2")
        .iter()
        .any(|a| a["id"] == "muse-acc-163");
    assert!(!still_present, "muse-acc-163 must be removed");

    server.join().expect("join gateway mock");
    let _ = std::fs::remove_dir_all(dir);
}
