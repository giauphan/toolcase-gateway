//! UI auth middleware routing tests: protected UI redirects/401s and non-UI bypass.

mod ui_auth_support;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;
use toolcase_gateway::gateway::modules::PersonalManifest;
use toolcase_gateway::http::header_value;
use ui_auth_support::{make_isolated_store, send_request};

#[test]
fn unauthenticated_ui_pages_redirect_to_login_and_ui_apis_return_401() {
    let fixture = make_isolated_store("TestSecret123!");
    let store = &fixture.store;

    let protected_pages = [
        "/",
        "/dashboard",
        "/muse-config",
        "/video-template",
        "/image-template",
        "/tiktok-config",
        "/modules/omniroute/config",
        "/modules/omniroute/doc",
        "/modules/omniroute/ui",
        "/omniroute",
        "/ominroute/dashboard",
        "/omniroute/home",
    ];

    for path in protected_pages {
        let (head, _) = send_request("GET", path, &[], b"", store);
        assert_eq!(head.status, 302, "expected 302 redirect for {path}");
        let loc = header_value(&head.headers, "location").expect("location header");
        let (loc_path, loc_query) = loc.split_once('?').unwrap_or((loc, ""));
        assert_eq!(
            loc_path, "/login",
            "expected redirect pathname /login for {path}, got {loc}"
        );
        if path != "/" {
            assert!(
                loc_query.starts_with("next="),
                "expected next query param for {path}, got {loc}"
            );
        }
    }

    let protected_apis = [
        ("GET", "/api/v1/dashboard/overview"),
        ("POST", "/api/v1/dashboard/accounts"),
        ("POST", "/api/v1/dashboard/config"),
        ("GET", "/api/v1/muse-config/current"),
        ("GET", "/muse-ai/v1/config"),
        ("POST", "/muse-ai/v1/config/har"),
        ("POST", "/api/v1/auth/change-password"),
    ];

    for (method, path) in protected_apis {
        let (head, body) = send_request(
            method,
            path,
            &[
                ("Accept", "application/json"),
                ("Content-Type", "application/json"),
            ],
            b"{}",
            store,
        );
        assert_eq!(head.status, 401, "expected 401 for {method} {path}");
        assert_eq!(
            header_value(&head.headers, "x-gateway-ui-auth"),
            Some("required"),
            "UI-enforced 401 must carry X-Gateway-UI-Auth: required"
        );
        let json: serde_json::Value = serde_json::from_slice(&body).expect("json error");
        assert_eq!(json["login_url"], "/login");
    }

    // HEAD request on JSON-only UI page gets 401 with UI-auth header and empty body
    let (head_only, body_only) = send_request(
        "HEAD",
        "/dashboard",
        &[("Accept", "application/json")],
        b"",
        store,
    );
    assert_eq!(head_only.status, 401);
    assert_eq!(
        header_value(&head_only.headers, "x-gateway-ui-auth"),
        Some("required")
    );
    assert!(body_only.is_empty(), "HEAD 401 must not send body bytes");

    // Non-JSON media types such as application/jsonx are rejected with 415
    let (head_ct, _) = send_request(
        "POST",
        "/api/v1/auth/login",
        &[("Content-Type", "application/jsonx")],
        br#"{"username":"admin","password":"TestSecret123!"}"#,
        store,
    );
    assert_eq!(head_ct.status, 415);

    // Server-rendered /login preserves query params in hidden next and shows non-JS error feedback
    let (head_login_err, body_login_err) = send_request(
        "GET",
        "/login?error=invalid&next=%2Fdashboard%3Ftab%3Dconfig",
        &[],
        b"",
        store,
    );
    assert_eq!(head_login_err.status, 200);
    let login_err_html = String::from_utf8_lossy(&body_login_err);
    assert!(login_err_html.contains("value=\"/dashboard?tab=config\""));
    assert!(login_err_html.contains(">Invalid username or password.<"));
}

#[test]
fn non_ui_api_mcp_and_unowned_routes_bypass_ui_auth_middleware() {
    let fixture = make_isolated_store("TestSecret123!");
    let store = &fixture.store;

    // 1. Built-in Muse catalog API (no UI cookie needed)
    let (head_muse, _) = send_request("GET", "/muse-ai/models", &[], b"", store);
    assert_eq!(head_muse.status, 200);

    // 2. Built-in Muse create-image validation (returns 400 from handler, NOT 302/401)
    let (head_img, _) = send_request(
        "POST",
        "/muse-ai/v1/create-image",
        &[("Content-Type", "application/json")],
        b"{}",
        store,
    );
    assert_eq!(head_img.status, 400);

    // 3. MCP HTTP JSON-RPC endpoint (no UI cookie needed)
    let mcp_req = br#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#;
    let (head_mcp, _) = send_request(
        "POST",
        "/mcp",
        &[("Content-Type", "application/json")],
        mcp_req,
        store,
    );
    assert_eq!(head_mcp.status, 200);

    // 4. Personal module UI paths are protected while personal module API paths remain open
    let mock_listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock upstream");
    let mock_port = mock_listener.local_addr().expect("mock local addr").port();
    let mock_handle = thread::spawn(move || {
        let (mut upstream_client, _) = mock_listener.accept().expect("mock accept");
        upstream_client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("mock read timeout");
        let mut raw_req = Vec::new();
        let mut chunk = [0u8; 1024];
        let mut header_end = None;
        while header_end.is_none() && raw_req.len() < 8192 {
            let n = upstream_client.read(&mut chunk).expect("mock read request");
            if n == 0 {
                break;
            }
            raw_req.extend_from_slice(&chunk[..n]);
            header_end = raw_req
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map(|pos| pos + 4);
        }
        let body_start = header_end.expect("mock request header terminator");
        let (first_line, content_len) = {
            let head_text = String::from_utf8_lossy(&raw_req[..body_start]);
            let first = head_text.lines().next().unwrap_or("").to_string();
            let cl = head_text
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            (first, cl)
        };
        assert!(
            first_line.contains("/v1/chat/completions"),
            "unexpected upstream request line: {first_line}"
        );
        while raw_req.len() < body_start + content_len {
            let n = upstream_client.read(&mut chunk).expect("mock read body");
            if n == 0 {
                break;
            }
            raw_req.extend_from_slice(&chunk[..n]);
        }
        let payload = br#"{"ok":true,"upstream":"mock"}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        upstream_client
            .write_all(resp.as_bytes())
            .expect("mock write head");
        upstream_client
            .write_all(payload)
            .expect("mock write payload");
        upstream_client.flush().expect("mock flush");
    });

    {
        let reg = store.module_registry();
        let mut guard = reg.write().expect("reg write");
        guard
            .register_personal_module(PersonalManifest {
                id: "sample-social".to_string(),
                name: "Sample Social".to_string(),
                short_name: None,
                version: "1.0.0".to_string(),
                namespace: "/custom/sample-social".to_string(),
                entrypoint: format!("http://127.0.0.1:{mock_port}"),
                protocol: "local-http".to_string(),
                capabilities: vec!["chat_completions".to_string()],
                icon: None,
                config_schema: None,
                permissions: vec![],
                group: None,
                source: None,
                tools: None,
                doc_url: None,
                doc_content: None,
                database: None,
                preserve_paths: Vec::new(),
            })
            .expect("register personal module");
    }

    for ui_path in [
        "/custom/sample-social",
        "/custom/sample-social/",
        "/custom/sample-social/ui",
        "/custom/sample-social/settings",
        "/custom/sample-social/config-page",
        "/custom/sample-social/studio/ui",
    ] {
        let (head, _) = send_request("GET", ui_path, &[], b"", store);
        assert_eq!(
            head.status, 302,
            "personal module UI {ui_path} must redirect"
        );
        let loc = header_value(&head.headers, "location").expect("loc");
        let (loc_path, loc_query) = loc.split_once('?').unwrap_or((loc, ""));
        assert_eq!(
            loc_path, "/login",
            "expected redirect pathname /login for {ui_path}, got {loc}"
        );
        assert!(
            loc_query.starts_with("next="),
            "expected next query param for {ui_path}, got {loc}"
        );
    }

    // Personal module UI API subpath returns 401 JSON even when ending in `/ui`
    let (head_mod_api, body_mod_api) = send_request(
        "GET",
        "/custom/sample-social/api/ui/studio/ui",
        &[],
        b"",
        store,
    );
    assert_eq!(head_mod_api.status, 401);
    assert_eq!(
        header_value(&head_mod_api.headers, "x-gateway-ui-auth"),
        Some("required"),
        "personal module UI API 401 must carry X-Gateway-UI-Auth: required"
    );
    let mod_api_json: serde_json::Value =
        serde_json::from_slice(&body_mod_api).expect("personal module UI API 401 must be JSON");
    assert_eq!(mod_api_json["login_url"], "/login");

    // Personal module API call does NOT get blocked by UI auth (reaches mock upstream -> 200)
    let (head_api, body_api) = send_request(
        "POST",
        "/custom/sample-social/v1/chat/completions",
        &[("Content-Type", "application/json")],
        b"{}",
        store,
    );
    assert_eq!(head_api.status, 200);
    let body_api_str = String::from_utf8_lossy(&body_api);
    assert!(
        body_api_str.contains("\"upstream\":\"mock\""),
        "expected mock upstream response, got {body_api_str}"
    );
    mock_handle.join().expect("mock upstream join");

    // 5. Unowned paths stay fail-closed 404 (not redirected to /login)
    let (head_404, _) = send_request("GET", "/home", &[], b"", store);
    assert_eq!(head_404.status, 404);
}
