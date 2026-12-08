//! Auto-carved gateway test submodule.
#![allow(unused_imports)]
use super::common::*;

// ---------- Core admission, rate-limit, retry, and fail-closed route tests ----------

#[test]
fn test_cors_preflight_response() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();

    let handle = thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        toolcase_gateway::routes::handle_cors_preflight(&mut client).unwrap();
    });

    let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let head = read_response_head(&mut client).unwrap();
    assert_eq!(head.status, 200);
    assert_eq!(
        header_value(&head.headers, "access-control-allow-origin"),
        Some("*")
    );
    handle.join().unwrap();
}

#[test]
fn request_is_rejected_when_byte_budget_is_exceeded() {
    let client_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let client_port = client_listener.local_addr().unwrap().port();

    let mut config = test_config();
    config.target_port = 65530;
    let store = toolcase_gateway::config::ConfigStore::new_with_limits(
        config,
        std::path::PathBuf::from(".env"),
        1,
        4,
    );
    let gateway = thread::spawn(move || {
        let (client, _) = client_listener.accept().unwrap();
        let _ = toolcase_gateway::routes::route_request(client, &store);
    });

    let mut client = TcpStream::connect(("127.0.0.1", client_port)).unwrap();
    client
        .write_all(b"POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nConnection: close\r\n\r\n12345")
        .unwrap();
    let response = read_response_head(&mut client).unwrap();

    gateway.join().unwrap();
    assert_eq!(response.status, 503);
}

#[test]
fn chunked_request_is_rejected_when_byte_budget_is_exceeded() {
    let client_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let client_port = client_listener.local_addr().unwrap().port();

    let mut config = test_config();
    config.target_port = 65530;
    let store = toolcase_gateway::config::ConfigStore::new_with_limits(
        config,
        std::path::PathBuf::from(".env"),
        1,
        4,
    );
    let gateway = thread::spawn(move || {
        let (client, _) = client_listener.accept().unwrap();
        let _ = toolcase_gateway::routes::route_request(client, &store);
    });

    let mut client = TcpStream::connect(("127.0.0.1", client_port)).unwrap();
    client
        .write_all(b"POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\n12345\r\n0\r\n\r\n")
        .unwrap();
    let response = read_response_head(&mut client).unwrap();

    gateway.join().unwrap();
    assert_eq!(response.status, 503);
}

#[test]
fn oversized_request_returns_413() {
    let client_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let client_port = client_listener.local_addr().unwrap().port();
    let store = toolcase_gateway::config::ConfigStore::new(test_config(), ".env".into());
    let gateway = thread::spawn(move || {
        let (client, _) = client_listener.accept().unwrap();
        let _ = toolcase_gateway::routes::route_request(client, &store);
    });

    let mut client = TcpStream::connect(("127.0.0.1", client_port)).unwrap();
    client
        .write_all(b"POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Length: 67108865\r\nConnection: close\r\n\r\n")
        .unwrap();
    let response = read_response_head(&mut client).unwrap();

    gateway.join().unwrap();
    assert_eq!(response.status, 413);
}

#[test]
fn status_400_does_not_retry_or_fail_over() {
    let client_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let client_port = client_listener.local_addr().unwrap().port();
    let upstream_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let upstream_port = upstream_listener.local_addr().unwrap().port();

    let mut config = test_config();
    config.target_host = "127.0.0.1".into();
    config.target_port = upstream_port;
    config.fallbacks = vec!["fallback-model".into()];
    config.retry_base_delay_ms = 0;
    config.max_retry_delay_ms = 0;

    let store =
        toolcase_gateway::config::ConfigStore::new(config, std::path::PathBuf::from(".env"));
    let gateway = thread::spawn(move || {
        let (client, _) = client_listener.accept().unwrap();
        toolcase_gateway::routes::route_request(client, &store).unwrap();
    });

    let upstream_accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let upstream_accepted_clone = upstream_accepted.clone();
    let upstream = thread::spawn(move || {
        let (mut socket, _) = upstream_listener.accept().unwrap();
        upstream_accepted_clone.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _req = toolcase_gateway::http::read_request(&mut socket).unwrap();
        let body = b"bad request error";
        write!(
            socket,
            "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        socket.write_all(body).unwrap();
    });

    let mut client = TcpStream::connect(("127.0.0.1", client_port)).unwrap();
    let req = b"{\"model\":\"primary-model\",\"messages\":[]}";
    write!(
        client,
        "POST /ominroute/v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{}",
        req.len(),
        std::str::from_utf8(req).unwrap()
    )
    .unwrap();
    client.flush().unwrap();

    let head = read_response_head(&mut client).unwrap();
    assert_eq!(head.status, 400);
    let mut body = head.buffered_body;
    let _ = client.read_to_end(&mut body);
    assert!(String::from_utf8_lossy(&body).contains("bad request error"));

    gateway.join().unwrap();
    upstream.join().unwrap();

    // Verify upstream was only hit once (no failover retry attempted for 400)
    assert_eq!(
        upstream_accepted.load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

#[test]
fn retry_classification_handles_429_and_5xx_correctly() {
    use toolcase_gateway::omniroute::is_status_retryable;
    assert!(is_status_retryable(429));
    assert!(is_status_retryable(500));
    assert!(is_status_retryable(502));
    assert!(is_status_retryable(503));
    assert!(is_status_retryable(504));
    assert!(!is_status_retryable(400));
    assert!(!is_status_retryable(404));
}

#[test]
fn candidate_planning_determinism_and_edge_cases() {
    use toolcase_gateway::omniroute::candidate_models;
    let fallbacks = vec!["fb1".to_string(), "fb2".to_string()];

    // Empty body or missing model field falls back to configured fallback rotation.
    // (Default model only used when no candidates and no fallbacks.)
    let c1 = candidate_models(b"{}", &fallbacks, 0, "default-mod");
    assert_eq!(c1[0], "fb1");
    assert_eq!(c1[1], "fb2");

    // Rotation offset is deterministic
    let c2 = candidate_models(b"{}", &fallbacks, 1, "default-mod");
    assert_eq!(c2[0], "fb2");
    assert_eq!(c2[1], "fb1");

    // Malformed JSON does not panic, uses fallbacks rotation.
    let c3 = candidate_models(b"not-json", &fallbacks, 0, "default-mod");
    assert_eq!(c3[0], "fb1");
    assert_eq!(c3[1], "fb2");
}

#[test]
fn admission_controller_quota_guards_and_release() {
    use toolcase_gateway::runtime::admission::AdmissionController;

    let controller = AdmissionController::new(1, 100);
    {
        let conn_guard = controller.acquire_connection();
        assert!(conn_guard.is_some());
        // Second acquisition fails while guard is alive
        assert!(controller.acquire_connection().is_none());

        let byte_guard = controller.acquire_bytes(60);
        assert!(byte_guard.is_some());
        // Exceeds 100 limit
        assert!(controller.acquire_bytes(50).is_none());
    } // guards dropped here

    // Quotas must be fully released after drop
    let conn_guard2 = controller.acquire_connection();
    assert!(conn_guard2.is_some());

    let byte_guard2 = controller.acquire_bytes(100);
    assert!(byte_guard2.is_some());
}

#[test]
fn route_namespace_fail_closed_behavior_offline() {
    // Verify that requests to protected namespaces return proper error/status and don't fall through
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let store =
        toolcase_gateway::config::ConfigStore::new(test_config(), std::path::PathBuf::from(".env"));
    let handle = thread::spawn(move || {
        let (client, _) = listener.accept().unwrap();
        let _ = toolcase_gateway::routes::route_request(client, &store);
    });

    let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        client,
        "POST /jev/v1/unknown-action HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    client.flush().unwrap();

    let head = read_response_head(&mut client).unwrap();
    assert_eq!(head.status, 405); // Method not allowed / route gating
    handle.join().unwrap();
}

#[test]
fn unowned_route_fails_closed_without_upstream_contact() {
    let upstream_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    upstream_listener.set_nonblocking(true).unwrap();
    let upstream_port = upstream_listener.local_addr().unwrap().port();

    let client_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let client_port = client_listener.local_addr().unwrap().port();
    let mut config = test_config();
    config.target_port = upstream_port;
    let store =
        toolcase_gateway::config::ConfigStore::new(config, std::path::PathBuf::from(".env"));
    let gateway = thread::spawn(move || {
        let (client, _) = client_listener.accept().unwrap();
        toolcase_gateway::routes::route_request(client, &store).unwrap();
    });

    let mut client = TcpStream::connect(("127.0.0.1", client_port)).unwrap();
    write!(
        client,
        "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
    )
    .unwrap();
    client.flush().unwrap();

    let head = read_response_head(&mut client).unwrap();
    assert_eq!(head.status, 404);
    assert_eq!(head.reason, "Not Found");
    gateway.join().unwrap();
    // Upstream should have received zero connections
    assert!(upstream_listener.accept().is_err());
}

#[test]
fn traffic_rate_limiter_returns_429_with_headers_and_isolates_generation_tier() {
    use std::sync::Arc;
    use toolcase_gateway::runtime::rate_limit::{RateLimitConfig, TrafficRateLimiter};

    let client_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let client_port = client_listener.local_addr().unwrap().port();
    let limiter = Arc::new(TrafficRateLimiter::new(RateLimitConfig {
        enabled: true,
        general_rpm: 60,
        general_burst: 2,
        generation_rpm: 6,
        generation_burst: 1,
    }));
    let store = toolcase_gateway::config::ConfigStore::new(test_config(), ".env".into())
        .with_rate_limiter(limiter);

    let gateway = thread::spawn(move || {
        for _ in 0..4 {
            let (client, _) = client_listener.accept().unwrap();
            let _ = toolcase_gateway::routes::route_request(client, &store);
        }
    });

    let send_raw = |raw: &[u8]| -> (toolcase_gateway::http::ResponseHead, String) {
        let mut s = TcpStream::connect(("127.0.0.1", client_port)).unwrap();
        s.write_all(raw).unwrap();
        s.flush().unwrap();
        let head = read_response_head(&mut s).unwrap();
        let mut rest = head.buffered_body.clone();
        let _ = s.read_to_end(&mut rest);
        (head, String::from_utf8_lossy(&rest).into_owned())
    };

    // 1st generation POST consumes the single generation burst token (passes rate limiter)
    let (h1, _) = send_raw(
        b"POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    );
    assert_ne!(h1.status, 429);

    // 2nd generation POST is immediately throttled with 429 + Retry-After + X-RateLimit-* headers
    let (h2, b2) = send_raw(
        b"POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    );
    assert_eq!(h2.status, 429);
    assert!(header_value(&h2.headers, "retry-after").is_some());
    assert_eq!(header_value(&h2.headers, "x-ratelimit-limit"), Some("6"));
    assert_eq!(
        header_value(&h2.headers, "x-ratelimit-remaining"),
        Some("0")
    );
    assert!(b2.contains("RATE_LIMIT_EXCEEDED"));
    assert!(b2.contains("generation"));

    // CORS preflight OPTIONS bypasses rate limiting
    let (h3, _) = send_raw(
        b"OPTIONS /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(h3.status, 200);

    // General tier GET polling is isolated from the exhausted generation bucket
    let (h4, _) = send_raw(
        b"GET /muse-ai/v1/models HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert_ne!(h4.status, 429);

    gateway.join().unwrap();
}

#[test]
fn traffic_rate_limiter_respects_forwarded_ip_when_trusted() {
    use std::sync::Arc;
    use toolcase_gateway::runtime::rate_limit::{RateLimitConfig, TrafficRateLimiter};

    let client_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let client_port = client_listener.local_addr().unwrap().port();
    let mut cfg = test_config();
    cfg.ui_trust_proxy_headers = true;
    let limiter = Arc::new(TrafficRateLimiter::new(RateLimitConfig {
        enabled: true,
        general_rpm: 60,
        general_burst: 1,
        generation_rpm: 6,
        generation_burst: 1,
    }));
    let store =
        toolcase_gateway::config::ConfigStore::new(cfg, ".env".into()).with_rate_limiter(limiter);

    let gateway = thread::spawn(move || {
        for _ in 0..3 {
            let (client, _) = client_listener.accept().unwrap();
            let _ = toolcase_gateway::routes::route_request(client, &store);
        }
    });

    let send_for_ip = |ip: &str| -> u16 {
        let mut s = TcpStream::connect(("127.0.0.1", client_port)).unwrap();
        let raw = format!(
            "GET /muse-ai/v1/models HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: {ip}\r\nConnection: close\r\n\r\n"
        );
        s.write_all(raw.as_bytes()).unwrap();
        s.flush().unwrap();
        read_response_head(&mut s).unwrap().status
    };

    assert_ne!(send_for_ip("198.51.100.1"), 429);
    assert_eq!(send_for_ip("198.51.100.1"), 429);
    assert_ne!(send_for_ip("198.51.100.2"), 429);

    gateway.join().unwrap();
}

#[test]
fn api_key_guard_enforces_bearer_and_x_api_key_headers_when_configured() {
    use std::sync::Arc;
    use toolcase_gateway::features::auth::ApiKeyGuard;

    let client_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let client_port = client_listener.local_addr().unwrap().port();
    let token_val = format!("gw-test-{}", std::process::id());
    let guard = Arc::new(ApiKeyGuard::from_keys(vec![token_val.clone()]));
    let store = toolcase_gateway::config::ConfigStore::new(test_config(), ".env".into())
        .with_api_key_guard(guard);

    let gateway = thread::spawn(move || {
        for _ in 0..4 {
            let (client, _) = client_listener.accept().unwrap();
            let _ = toolcase_gateway::routes::route_request(client, &store);
        }
    });

    let send_req = |extra_header: &str| -> (u16, String) {
        let mut s = TcpStream::connect(("127.0.0.1", client_port)).unwrap();
        let raw = format!(
            "GET /muse-ai/v1/models HTTP/1.1\r\nHost: localhost\r\n{extra_header}Connection: close\r\n\r\n"
        );
        s.write_all(raw.as_bytes()).unwrap();
        s.flush().unwrap();
        let head = read_response_head(&mut s).unwrap();
        let mut body = head.buffered_body.clone();
        let _ = s.read_to_end(&mut body);
        (head.status, String::from_utf8_lossy(&body).into_owned())
    };

    // Missing key -> 401
    let (s1, b1) = send_req("");
    assert_eq!(s1, 401);
    assert!(b1.contains("UNAUTHORIZED"));

    // Wrong key -> 401
    let (s2, _) = send_req("Authorization: Bearer wrong-token\r\n");
    assert_eq!(s2, 401);

    // Valid Bearer token -> allowed (not 401)
    let (s3, _) = send_req(&format!("Authorization: Bearer {token_val}\r\n"));
    assert_ne!(s3, 401);

    // Valid X-API-Key -> allowed (not 401)
    let (s4, _) = send_req(&format!("X-API-Key: {token_val}\r\n"));
    assert_ne!(s4, 401);

    gateway.join().unwrap();
}

#[test]
fn mcp_tools_call_rejects_invalid_schema_arguments_with_invalid_params() {
    let store = toolcase_gateway::config::ConfigStore::new(test_config(), ".env".into());
    // gateway_get_module_info requires "id" (string)
    let missing_req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"gateway_get_module_info","arguments":{}}}"#;
    let resp_str =
        toolcase_gateway::api::mcp::process_json_rpc(missing_req, &store).expect("rpc response");
    assert!(resp_str.contains("-32602"));
    assert!(resp_str.contains("Missing parameter 'id'"));

    let wrong_type = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"gateway_get_module_info","arguments":{"id":123}}}"#;
    let resp_type =
        toolcase_gateway::api::mcp::process_json_rpc(wrong_type, &store).expect("rpc response");
    assert!(resp_type.contains("-32602"));
    assert!(resp_type.contains("expected type 'string'"));
}

#[test]
fn muse_output_contract_fails_closed_on_mismatched_media_urls() {
    use toolcase_gateway::museai::{image_job_response, ImageJobRecord};

    // Completed image job accidentally carrying a video link must fail closed
    let bad_image = ImageJobRecord {
        job_id: "image-contract-test".into(),
        owner_id: "owner".into(),
        model: "muse-image".into(),
        requested_model: "muse-image".into(),
        prompt: "sunset".into(),
        aspect_ratio: "1:1".into(),
        thread_id: None,
        requested_thread_id: None,
        created_at: 1,
        last_activity_at: 1,
        status: "completed".into(),
        media_validated: true,
        output_verified: true,
        image_url: "/muse-ai/v1/videos/video-999/content".into(),
        submission_key: None,
        error: None,
    };
    let resp = image_job_response(&bad_image);
    assert_eq!(resp["status"], "failed");
    assert_eq!(resp["image_url"], "");
    assert_eq!(resp["data"].as_array().map(Vec::len), Some(0));
    assert_eq!(resp["media_validated"], false);
    assert!(resp["error"]
        .as_str()
        .unwrap_or("")
        .contains("contract violation"));

    // Failed image job must never leak stale image URLs or embedded credentials
    let failed_image = ImageJobRecord {
        status: "failed".into(),
        image_url: "/muse-ai/v1/images/stale/content".into(),
        error: Some("proxy error https://u1:p1@proxy.example.com:443".into()),
        ..bad_image
    };
    let resp_failed = image_job_response(&failed_image);
    assert_eq!(resp_failed["status"], "failed");
    assert_eq!(resp_failed["image_url"], "");
    assert_eq!(resp_failed["data"].as_array().map(Vec::len), Some(0));
    let err_str = resp_failed["error"].as_str().unwrap_or("");
    assert!(!err_str.contains("u1:p1"));
    assert!(err_str.contains("[REDACTED]"));
}
