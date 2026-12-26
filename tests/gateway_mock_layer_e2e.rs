//! End-to-End Integration Suite powered by the Unified VPS Mock Test Layer (`tests/mock_layer/`).

#![forbid(unsafe_code)]

mod mock_layer;

use mock_layer::cvm_noise::{synthetic_mp4_ftyp_bytes, CvmMockAction, MockCvmNoiseServer};
use mock_layer::http_upstream::{LoopbackHttpMockServer, MockHttpReply};
use mock_layer::stdio_module::{
    LoopbackGatewayHarness, MockStdioModuleFixture, MockStdioModuleMode,
};
use serde_json::json;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use toolcase_gateway::config::{Config, ConfigStore};
use toolcase_gateway::features::auth::{derive_env_password_hash, ApiKeyGuard};
use toolcase_gateway::museai::chat::{
    await_media_artifact_with_options, is_cold_wake_gateway_error, DeferredWaitOptions, MediaKind,
};
use toolcase_gateway::museai::noise::{MuseNoiseSession, NOISE_PATTERN_XX};
use toolcase_gateway::museai::protocol::standard_hatch_headers;
use toolcase_gateway::museai::transport::{ureq_agent_no_redirect_with_timeout, MuseWebSocket};
use toolcase_gateway::museai::video::fetch_vm_media_to_file_over_noise;
use toolcase_gateway::museai::video::multi_scene::{
    download_remote_clip_bytes_capped, has_valid_mp4_ftyp_magic,
};

fn build_isolated_gateway_store(
    ui_auth_enabled: bool,
    global_key: &str,
    module_keys: Vec<(&str, &str)>,
) -> (std::path::PathBuf, ConfigStore) {
    let dir = std::env::temp_dir().join(format!("gw_mock_layer_store_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp store dir");
    let env_file = dir.join(".env");
    let cfg_file = dir.join("gateway.json");
    std::fs::write(&env_file, format!("GW_API_KEY={global_key}\n")).expect("write .env");
    std::fs::write(&cfg_file, "{}\n").expect("write gateway.json");

    let pw_hash = derive_env_password_hash("", "mock-layer-admin-pass").expect("pw hash");
    let cfg = Config {
        ui_auth_enabled,
        ui_auth_username: "admin".to_string(),
        ui_auth_password_hash: pw_hash,
        ..Config::default()
    };
    let guard = Arc::new(
        ApiKeyGuard::from_keys(vec![global_key.to_string()]).with_module_keys(
            module_keys
                .into_iter()
                .map(|(m, k)| (m.to_string(), k.to_string()))
                .collect(),
        ),
    );
    let store =
        ConfigStore::new_with_limits_and_config_file(cfg, env_file, cfg_file, 64, 16 * 1024 * 1024)
            .with_api_key_guard(guard);
    (dir, store)
}

#[test]
fn mock_layer_cvm_noise_handles_multi_cycle_sse_eof_and_raw_mp4_stream() {
    let expected_mp4 = synthetic_mp4_ftyp_bytes(3072);
    assert!(has_valid_mp4_ftyp_magic(&expected_mp4));

    let thread_id = "mock-layer-thread-9x16";
    let vm_rel = "workspace/video-projects/mock-layer/clip-9x16.mp4";
    let sandbox_url = format!("sandbox://{vm_rel}");

    let cvm = MockCvmNoiseServer::spawn(vec![
        CvmMockAction::SendSseEvent {
            stream_id: 2,
            chunk_id: 201,
            event: json!({ "event": "task.complete" }),
            end_body: true,
        },
        CvmMockAction::ExpectEncryptedRequest {
            expected_substring: b"/chat/subscribe".to_vec(),
        },
        CvmMockAction::SendSseEvent {
            stream_id: 3,
            chunk_id: 301,
            event: json!({
                "event": "delta.text_append",
                "delta": { "text": "Đang dựng cảnh chuyển động sản phẩm 9:16..." }
            }),
            end_body: false,
        },
        CvmMockAction::SendSseEvent {
            stream_id: 3,
            chunk_id: 302,
            event: json!({ "event": "delta.message_done" }),
            end_body: true,
        },
        CvmMockAction::ExpectEncryptedRequest {
            expected_substring: b"/chat/subscribe".to_vec(),
        },
        CvmMockAction::SendSseEvent {
            stream_id: 4,
            chunk_id: 401,
            event: json!({
                "event": "message.assistant",
                "content": format!("Video hoàn tất: {sandbox_url}")
            }),
            end_body: false,
        },
        CvmMockAction::ExpectEncryptedRequest {
            expected_substring: format!("/fs/raw/{vm_rel}").into_bytes(),
        },
        CvmMockAction::SendRawMediaResponse {
            stream_id: 5,
            chunk_id: 501,
            status: 200,
            body: expected_mp4.clone(),
            end_body: true,
        },
    ]);

    let mut ws = MuseWebSocket::connect(&cvm.ws_url(), "http://127.0.0.1", "hatch_sess=mock")
        .expect("connect mock CVM");
    let mut noise = MuseNoiseSession::new_initiator(NOISE_PATTERN_XX, None).expect("noise session");
    noise
        .perform_client_handshake(&mut ws, "notary-mock")
        .expect("noise handshake");

    let headers = standard_hatch_headers("text/event-stream");
    let mut active_stream_id = 2u64;
    let found = await_media_artifact_with_options(
        &mut ws,
        &mut noise,
        &Config::default(),
        &headers,
        &mut active_stream_id,
        thread_id,
        MediaKind::Video,
        "Making your 10-second 9:16 video from the reference image...",
        None,
        DeferredWaitOptions {
            full_budget: Duration::from_secs(5),
            fast_idle_budget: Duration::from_secs(2),
            resubscribe_delay: Duration::ZERO,
            max_resubscribes: 5,
        },
    )
    .expect("await artifact")
    .expect("resolved video url");

    assert_eq!(found, sandbox_url);
    assert_eq!(active_stream_id, 4);

    let out_dir = std::env::temp_dir().join(format!("gw_mock_mp4_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&out_dir).expect("mkdir");
    let out_file = out_dir.join("out.mp4");
    let bytes_written = fetch_vm_media_to_file_over_noise(
        &mut ws,
        &mut noise,
        active_stream_id + 1,
        vm_rel,
        &out_file,
    )
    .expect("fetch raw mp4 over noise");
    assert_eq!(bytes_written, expected_mp4.len() as u64);
    assert_eq!(
        std::fs::read(&out_file).expect("read out.mp4"),
        expected_mp4
    );

    let captured = cvm.finish();
    assert_eq!(captured.len(), 3);
    let _ = std::fs::remove_dir_all(out_dir);
}

#[test]
fn mock_layer_cvm_noise_propagates_service_reset_errors_cleanly() {
    let cvm = MockCvmNoiseServer::spawn(vec![CvmMockAction::SendServiceReset {
        stream_id: 2,
        chunk_id: 201,
        code: 7,
        reason: "CVM stream aborted by upstream supervisor".to_string(),
    }]);

    let mut ws = MuseWebSocket::connect(&cvm.ws_url(), "http://127.0.0.1", "hatch_sess=rst")
        .expect("connect mock CVM");
    let mut noise = MuseNoiseSession::new_initiator(NOISE_PATTERN_XX, None).expect("noise");
    noise
        .perform_client_handshake(&mut ws, "")
        .expect("handshake");

    let headers = standard_hatch_headers("text/event-stream");
    let mut sid = 2u64;
    let err = await_media_artifact_with_options(
        &mut ws,
        &mut noise,
        &Config::default(),
        &headers,
        &mut sid,
        "thread-reset",
        MediaKind::Video,
        "Making your video...",
        None,
        DeferredWaitOptions {
            full_budget: Duration::from_secs(3),
            fast_idle_budget: Duration::from_secs(1),
            resubscribe_delay: Duration::ZERO,
            max_resubscribes: 3,
        },
    )
    .expect_err("reset code 7 must surface an error");
    assert!(
        err.to_string().contains("CVM stream aborted") || err.to_string().contains("reset"),
        "unexpected reset error message: {err}"
    );
    let _ = cvm.finish();
}

#[test]
fn mock_layer_http_upstream_blocks_ssrf_redirect_and_truncation_overflow() {
    let secret_internal = LoopbackHttpMockServer::start(vec![MockHttpReply::raw_bytes(
        200,
        "OK",
        "video/mp4",
        synthetic_mp4_ftyp_bytes(512),
    )]);
    let secret_url = secret_internal.url("/internal-secret.mp4");

    let valid_mp4 = synthetic_mp4_ftyp_bytes(1024);
    let oversized_mp4 = synthetic_mp4_ftyp_bytes(2049);
    let spoofed_html = b"<html><body>Error 200 disguised as mp4</body></html>".to_vec();

    let cdn = LoopbackHttpMockServer::start(vec![
        MockHttpReply::raw_bytes(200, "OK", "video/mp4", valid_mp4.clone()),
        MockHttpReply::raw_bytes(200, "OK", "video/mp4", oversized_mp4),
        MockHttpReply::raw_bytes(200, "OK", "video/mp4", spoofed_html),
        MockHttpReply::redirect_302(&secret_url),
    ]);

    let got_ok = download_remote_clip_bytes_capped(&cdn.url("/clip-ok.mp4"), None, 64, 2048)
        .expect("ok mp4");
    assert_eq!(got_ok, valid_mp4);
    assert!(has_valid_mp4_ftyp_magic(&got_ok));

    let got_overflow =
        download_remote_clip_bytes_capped(&cdn.url("/clip-too-big.mp4"), None, 64, 2048);
    assert!(
        got_overflow.is_none(),
        "MAX_BYTES + 1 payload must be rejected"
    );

    let got_spoof = download_remote_clip_bytes_capped(&cdn.url("/clip-html.mp4"), None, 64, 2048);
    assert!(got_spoof.is_none());

    let got_redir = download_remote_clip_bytes_capped(&cdn.url("/clip-redir.mp4"), None, 64, 2048);
    assert!(got_redir.is_none());
    assert!(
        secret_internal.recorded_requests().is_empty(),
        "SSRF redirect target must receive 0 requests"
    );
    assert_eq!(cdn.recorded_requests().len(), 4);
}

#[test]
fn mock_layer_http_upstream_records_502_cold_wake_and_429_retry_after_headers() {
    let upstream = LoopbackHttpMockServer::start(vec![
        MockHttpReply::bad_gateway_502("CVM warming up"),
        MockHttpReply::too_many_requests_429(3),
    ]);
    upstream.enqueue(MockHttpReply::json_ok(
        &json!({"status": "ready", "vm_state": "RUNNING"}),
    ));

    let default_agent =
        ureq_agent_no_redirect_with_timeout(&upstream.url("/probe"), None, Duration::from_secs(3))
            .expect("build ureq agent");

    let err1 = default_agent
        .get(&upstream.url("/probe?attempt=1"))
        .call()
        .expect_err("502 surfaces as StatusCode error under default ureq config");
    assert!(is_cold_wake_gateway_error(&io::Error::other(format!(
        "Muse chat returned HTTP {}",
        match err1 {
            ureq::Error::StatusCode(code) => code,
            other => panic!("expected StatusCode(502), got {other:?}"),
        }
    ))));

    let raw_status_agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(3)))
        .build()
        .new_agent();

    let r2 = raw_status_agent
        .post(&upstream.url("/probe?attempt=2"))
        .header("X-Test-Trace", "trace-429")
        .send(br#"{"ping":1}"#)
        .expect("call 2");
    assert_eq!(r2.status().as_u16(), 429);
    assert_eq!(
        r2.headers()
            .get("Retry-After")
            .and_then(|v| v.to_str().ok()),
        Some("3")
    );

    let mut r3 = default_agent
        .get(&upstream.url("/probe?attempt=3"))
        .call()
        .expect("call 3");
    assert_eq!(r3.status().as_u16(), 200);
    let body_str = r3.body_mut().read_to_string().expect("read json");
    assert!(body_str.contains("RUNNING"));

    let reqs = upstream.recorded_requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[1].method, "POST");
    assert_eq!(reqs[1].path, "/probe?attempt=2");
    assert_eq!(reqs[1].header("x-test-trace"), Some("trace-429"));
    assert_eq!(reqs[1].body, br#"{"ping":1}"#);
    assert_eq!(upstream.addr().ip().to_string(), "127.0.0.1");
}

#[test]
fn mock_layer_stdio_module_enforces_header_sanitization_mcp_scope_and_sendfile_guards() {
    let (store_dir, store) = build_isolated_gateway_store(
        true,
        "gw-master-bearer-key",
        vec![
            ("alpha-mod", "tok-alpha-only"),
            ("beta-mod", "tok-beta-only"),
        ],
    );

    let alpha =
        MockStdioModuleFixture::create("alpha-mod", MockStdioModuleMode::HealthyMcpAndSendfile);
    let beta =
        MockStdioModuleFixture::create("beta-mod", MockStdioModuleMode::HealthyMcpAndSendfile);
    alpha.register_into(&store);
    beta.register_into(&store);

    let gw = LoopbackGatewayHarness::start(store);

    let echo = gw.request(
        "GET",
        "/custom/alpha-mod/echo-headers",
        &[
            ("Authorization", "Bearer gw-master-bearer-key"),
            ("X-Gateway-Sendfile", "/etc/passwd"),
            ("X-Gateway-Sendfile-Range", "0-99"),
        ],
        None,
    );
    assert_eq!(echo.status, 200);
    assert!(!echo.headers.is_empty());
    let echo_json = echo.json();
    let recv_headers = &echo_json["received_headers"];
    assert!(recv_headers.get("x-gateway-sendfile").is_none());
    assert!(recv_headers.get("x-gateway-sendfile-range").is_none());
    assert_eq!(recv_headers["x-gateway-sendfile-capable"], "1");

    let mcp_ok = gw.request(
        "POST",
        "/custom/alpha-mod/mcp",
        &[("Authorization", "Bearer tok-alpha-only")],
        Some(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})),
    );
    assert_eq!(mcp_ok.status, 200);
    assert_eq!(
        mcp_ok.json()["result"]["tools"][0]["name"],
        "inspect_headers"
    );

    let mcp_cross = gw.request(
        "POST",
        "/custom/beta-mod/mcp",
        &[("Authorization", "Bearer tok-alpha-only")],
        Some(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})),
    );
    assert!(
        matches!(mcp_cross.status, 401 | 403),
        "cross-module MCP token must be rejected, got {}",
        mcp_cross.status
    );

    let dash_cross = gw.request(
        "GET",
        "/api/v1/dashboard/muse/accounts",
        &[("Authorization", "Bearer tok-alpha-only")],
        None,
    );
    assert_eq!(dash_cross.status, 401);

    let media_full = gw.request(
        "GET",
        "/custom/alpha-mod/media/valid",
        &[("Authorization", "Bearer gw-master-bearer-key")],
        None,
    );
    assert_eq!(media_full.status, 200);
    assert_eq!(media_full.body, alpha.sample_mp4_bytes);

    let media_range = gw.request(
        "GET",
        "/custom/alpha-mod/media/range",
        &[("Authorization", "Bearer gw-master-bearer-key")],
        None,
    );
    assert_eq!(media_range.status, 206);
    assert_eq!(&media_range.body, b"ftypmp42");

    for forbidden_route in [
        "/custom/alpha-mod/media/symlink",
        "/custom/alpha-mod/media/outside",
    ] {
        let blocked = gw.request(
            "GET",
            forbidden_route,
            &[("Authorization", "Bearer gw-master-bearer-key")],
            None,
        );
        assert!(
            blocked.status >= 400,
            "{forbidden_route} must be rejected, got {}",
            blocked.status
        );
        assert!(
            !blocked.text().contains("SECRET_DATA"),
            "{forbidden_route} must never leak secret bytes"
        );
    }

    let _ = std::fs::remove_dir_all(store_dir);
}

#[test]
fn mock_layer_crashed_stdio_module_surfaces_502_and_bearer_admin_lock_holds() {
    let (store_dir, store) = build_isolated_gateway_store(true, "gw-cron-sync-key", Vec::new());
    let crashed = MockStdioModuleFixture::create(
        "crash-mod",
        MockStdioModuleMode::CrashWithStderr("simulated fatal worker panic".to_string()),
    );
    crashed.register_into(&store);

    let gw = LoopbackGatewayHarness::start(store);

    let crash_resp = gw.request(
        "GET",
        "/custom/crash-mod/health",
        &[("Authorization", "Bearer gw-cron-sync-key")],
        None,
    );
    assert_eq!(crash_resp.status, 502);
    assert!(crash_resp.text().contains("simulated fatal worker panic"));

    let muse_accs = gw.request(
        "GET",
        "/api/v1/dashboard/muse/accounts",
        &[("Authorization", "Bearer gw-cron-sync-key")],
        None,
    );
    assert_eq!(muse_accs.status, 200);

    let auth_set = gw.request(
        "POST",
        "/api/v1/auth/settings",
        &[("Authorization", "Bearer gw-cron-sync-key")],
        Some(&json!({"auth_enabled": false})),
    );
    assert_eq!(auth_set.status, 401);

    let _ = std::fs::remove_dir_all(store_dir);
}
