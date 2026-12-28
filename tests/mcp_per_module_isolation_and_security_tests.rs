use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use toolcase_gateway::api::mcp::parse_stdio_mcp_scope;
use toolcase_gateway::api::mcp::McpScope;
use toolcase_gateway::config::{Config, ConfigStore};
use toolcase_gateway::features::auth::ApiKeyGuard;
use toolcase_gateway::gateway::modules::{ModuleStatus, ModuleToolDefinition, PersonalManifest};
use toolcase_gateway::routes::route_request;

fn make_store() -> ConfigStore {
    let tmp_env = std::env::temp_dir().join(format!("mcp_sep_env_{}", uuid::Uuid::new_v4()));
    let cfg = Config {
        ui_auth_enabled: false,
        ..Config::default()
    };
    ConfigStore::new(cfg, tmp_env)
}

fn create_echo_module_script(dir: &std::path::Path, tag: &str) -> std::path::PathBuf {
    let _ = std::fs::create_dir_all(dir);
    let run_sh = dir.join(format!("run_{tag}.sh"));
    let script = format!(
        "#!/bin/sh\nwhile IFS= read -r _line; do\n  echo '{{\"status\":200,\"headers\":{{\"content-type\":\"application/json\"}},\"body\":{{\"module\":\"{tag}\",\"ok\":true}}}}'\ndone\n"
    );
    std::fs::write(&run_sh, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&run_sh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    run_sh
}

fn register_two_modules(store: &ConfigStore, dir: &std::path::Path) {
    let pg_sh = create_echo_module_script(dir, "proxy-guard");
    let muse_sh = create_echo_module_script(dir, "muse-ai");

    let pg = PersonalManifest {
        id: "proxy-guard".to_string(),
        name: "Proxy Guard".to_string(),
        short_name: Some("ProxyGuard".to_string()),
        version: "1.68.1".to_string(),
        namespace: "/custom/proxy-guard".to_string(),
        entrypoint: pg_sh.to_string_lossy().to_string(),
        protocol: "stdio-stream".to_string(),
        capabilities: vec!["mcp".to_string()],
        icon: None,
        config_schema: None,
        permissions: vec![],
        group: None,
        source: None,
        tools: Some(vec![
            ModuleToolDefinition {
                name: "evaluate_url".to_string(),
                description: "Evaluate URL filtering decision".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "url": { "type": "string", "minLength": 1 } },
                    "required": ["url"],
                    "additionalProperties": false
                }),
            },
            ModuleToolDefinition {
                name: "get_next_proxy".to_string(),
                description: "Lease next upstream proxy".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "region": { "type": "string" } }
                }),
            },
        ]),
        doc_url: None,
        doc_content: None,
        database: None,
        preserve_paths: Vec::new(),
    };

    let muse = PersonalManifest {
        id: "muse-ai".to_string(),
        name: "Muse AI Standalone".to_string(),
        short_name: Some("MuseAI".to_string()),
        version: "0.2.7".to_string(),
        namespace: "/custom/muse-ai".to_string(),
        entrypoint: muse_sh.to_string_lossy().to_string(),
        protocol: "stdio-stream".to_string(),
        capabilities: vec!["mcp".to_string()],
        icon: None,
        config_schema: None,
        permissions: vec![],
        group: None,
        source: None,
        tools: Some(vec![ModuleToolDefinition {
            name: "create_image".to_string(),
            description: "Generate image via Muse AI".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": { "prompt": { "type": "string" } },
                "required": ["prompt"]
            }),
        }]),
        doc_url: None,
        doc_content: None,
        database: None,
        preserve_paths: Vec::new(),
    };

    let reg = store.module_registry();
    let mut guard = reg.write().unwrap();
    guard.register_personal_module(pg).unwrap();
    guard.register_personal_module(muse).unwrap();
}

fn spawn_test_server(store: ConfigStore) -> (u16, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let running = Arc::new(AtomicBool::new(true));
    let r_clone = Arc::clone(&running);
    let handle = thread::spawn(move || {
        while r_clone.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((client, _)) => {
                    let _ = client.set_nonblocking(false);
                    let sc = store.clone();
                    thread::spawn(move || {
                        let _ = route_request(client, &sc);
                    });
                }
                Err(_) => thread::sleep(Duration::from_millis(4)),
            }
        }
    });
    (port, running, handle)
}

fn send_raw_http(
    port: u16,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
) -> (u16, String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let payload = body.unwrap_or("");
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if body.is_some() {
        if !extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        {
            head.push_str("Content-Type: application/json\r\n");
        }
        head.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    if !payload.is_empty() {
        stream.write_all(payload.as_bytes()).unwrap();
    }
    stream.flush().unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let full = String::from_utf8_lossy(&raw).into_owned();
    let (hdrs, resp_body) = full.split_once("\r\n\r\n").unwrap_or((&full, ""));
    let status = hdrs
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status, hdrs.to_string(), resp_body.to_string())
}

#[test]
fn per_module_mcp_enforces_strict_tool_and_resource_isolation_and_standard_jsonrpc() {
    let store = make_store();
    let dir = std::env::temp_dir().join(format!("mcp_iso_{}", uuid::Uuid::new_v4()));
    register_two_modules(&store, &dir);
    let (port, running, handle) = spawn_test_server(store.clone());

    // 1. initialize on /mcp/proxy-guard negotiates 2025-11-25 and scopes serverInfo
    let (st, hdrs, body) = send_raw_http(
        port,
        "POST",
        "/mcp/proxy-guard",
        &[("MCP-Protocol-Version", "2025-11-25")],
        Some(
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-11-25" }
            })
            .to_string(),
        ),
    );
    assert_eq!(st, 200);
    assert!(hdrs
        .to_ascii_lowercase()
        .contains("cache-control: no-store"));
    let init_val: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(init_val["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(
        init_val["result"]["serverInfo"]["name"],
        "toolcase-gateway/proxy-guard"
    );
    assert_eq!(init_val["result"]["serverInfo"]["version"], "1.68.1");

    // 2. Unsupported MCP-Protocol-Version HTTP header fails closed with 400
    let (bad_ver_st, _, _) = send_raw_http(
        port,
        "POST",
        "/mcp/proxy-guard",
        &[("MCP-Protocol-Version", "1999-01-01")],
        Some(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#),
    );
    assert_eq!(bad_ver_st, 400);

    // 3. tools/list on /mcp/proxy-guard returns ONLY proxy-guard's unprefixed tools
    let (st, _, body) = send_raw_http(
        port,
        "POST",
        "/mcp/proxy-guard",
        &[],
        Some(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#),
    );
    assert_eq!(st, 200);
    let list_val: Value = serde_json::from_str(&body).unwrap();
    let names: Vec<&str> = list_val["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(names, vec!["evaluate_url", "get_next_proxy"]);

    // 4. tools/call executes unprefixed tool AND blocks core admin & sibling module tools (-32602)
    let (st, _, ok_body) = send_raw_http(
        port,
        "POST",
        "/mcp/proxy-guard",
        &[],
        Some(
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "evaluate_url", "arguments": { "url": "https://example.com" } }
            })
            .to_string(),
        ),
    );
    assert_eq!(st, 200);
    let ok_val: Value = serde_json::from_str(&ok_body).unwrap();
    assert!(ok_val["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("proxy-guard"));

    for forbidden_tool in [
        "gateway_install_personal_module",
        "gateway_list_modules",
        "muse-ai__create_image",
        "create_image",
    ] {
        let (_, _, err_body) = send_raw_http(
            port,
            "POST",
            "/mcp/proxy-guard",
            &[],
            Some(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/call",
                    "params": { "name": forbidden_tool, "arguments": {} }
                })
                .to_string(),
            ),
        );
        let err_val: Value = serde_json::from_str(&err_body).unwrap();
        assert_eq!(err_val["error"]["code"], -32602, "tool {forbidden_tool}");
    }

    // 5. Schema & NUL-byte validation enforced before dispatch (-32602)
    let (_, _, nul_body) = send_raw_http(
        port,
        "POST",
        "/mcp/proxy-guard",
        &[],
        Some(
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": { "name": "evaluate_url", "arguments": { "url": "https://bad\u{0000}.com" } }
            })
            .to_string(),
        ),
    );
    let nul_val: Value = serde_json::from_str(&nul_body).unwrap();
    assert_eq!(nul_val["error"]["code"], -32602);

    // 6. Resource isolation: only gateway://modules/proxy-guard is readable
    let (_, _, cross_res) = send_raw_http(
        port,
        "POST",
        "/mcp/proxy-guard",
        &[],
        Some(
            &json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "resources/read",
                "params": { "uri": "gateway://modules/muse-ai" }
            })
            .to_string(),
        ),
    );
    let cross_res_val: Value = serde_json::from_str(&cross_res).unwrap();
    assert!(cross_res_val["error"].is_object());

    // 7. Built-in modules (/mcp/omniroute, /mcp/muse, /mcp/jev) & /mcp/core also work independently
    for builtin_ep in ["/mcp/omniroute", "/mcp/muse", "/mcp/jev", "/mcp/core"] {
        let (b_st, _, b_body) = send_raw_http(
            port,
            "POST",
            builtin_ep,
            &[],
            Some(r#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#),
        );
        assert_eq!(b_st, 200, "endpoint {builtin_ep}");
        let b_val: Value = serde_json::from_str(&b_body).unwrap();
        assert!(
            !b_val["result"]["tools"].as_array().unwrap().is_empty(),
            "tools empty on {builtin_ep}"
        );
    }

    // 8. Unknown module -> 404; Disabled module -> 503
    let (nf_st, _, _) = send_raw_http(
        port,
        "POST",
        "/mcp/nonexistent-mod",
        &[],
        Some(r#"{"jsonrpc":"2.0","id":8,"method":"ping"}"#),
    );
    assert_eq!(nf_st, 404);

    {
        let reg = store.module_registry();
        reg.write()
            .unwrap()
            .set_module_status("proxy-guard", ModuleStatus::Disabled)
            .unwrap();
    }
    let (dis_st, _, _) = send_raw_http(
        port,
        "POST",
        "/mcp/proxy-guard",
        &[],
        Some(r#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#),
    );
    assert_eq!(dis_st, 503);

    running.store(false, Ordering::Relaxed);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn per_module_mcp_scoped_tokens_path_tokens_origin_and_sse_session_isolation() {
    let guard = Arc::new(
        ApiKeyGuard::default()
            .with_module_keys(vec![("proxy-guard".into(), "pg_scoped_secret_99".into())])
            .with_allowed_mcp_origins(vec!["https://mcp.genrostore.com".into()]),
    );
    let store = make_store().with_api_key_guard(guard);
    let dir = std::env::temp_dir().join(format!("mcp_sec_{}", uuid::Uuid::new_v4()));
    register_two_modules(&store, &dir);
    let (port, running, handle) = spawn_test_server(store);

    // 1. Missing token on /mcp/proxy-guard -> 401 (even though global GW_API_KEY is unset!)
    let (st_unauth, _, _) = send_raw_http(
        port,
        "POST",
        "/mcp/proxy-guard",
        &[],
        Some(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#),
    );
    assert_eq!(st_unauth, 401);

    // 2. Valid module-scoped token succeeds via Bearer header AND via /t/<token> path token
    let (st_bearer, _, _) = send_raw_http(
        port,
        "POST",
        "/mcp/proxy-guard",
        &[("Authorization", "Bearer pg_scoped_secret_99")],
        Some(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#),
    );
    assert_eq!(st_bearer, 200);

    let (st_pathtok, _, _) = send_raw_http(
        port,
        "POST",
        "/mcp/proxy-guard/t/pg_scoped_secret_99",
        &[],
        Some(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#),
    );
    assert_eq!(st_pathtok, 200);

    // 3. Least-privilege: using proxy-guard's scoped token on global /mcp or /mcp/muse-ai -> 403 Forbidden!
    for wrong_route in ["/mcp", "/mcp/core", "/mcp/muse-ai"] {
        let (st_forbid, _, _) = send_raw_http(
            port,
            "POST",
            wrong_route,
            &[("Authorization", "Bearer pg_scoped_secret_99")],
            Some(r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#),
        );
        assert_eq!(st_forbid, 403, "expected 403 on {wrong_route}");
    }

    // 4. DNS-rebinding Origin check: evil origin -> 403; allowlisted origin -> 200
    let (st_evil_origin, _, _) = send_raw_http(
        port,
        "POST",
        "/mcp/proxy-guard",
        &[
            ("Authorization", "Bearer pg_scoped_secret_99"),
            ("Origin", "https://evil-rebinding.example"),
        ],
        Some(r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#),
    );
    assert_eq!(st_evil_origin, 403);

    let (st_good_origin, hdrs_good, _) = send_raw_http(
        port,
        "POST",
        "/mcp/proxy-guard",
        &[
            ("Authorization", "Bearer pg_scoped_secret_99"),
            ("Origin", "https://mcp.genrostore.com"),
        ],
        Some(r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#),
    );
    assert_eq!(st_good_origin, 200);
    assert!(hdrs_good.contains("Access-Control-Allow-Origin: https://mcp.genrostore.com"));

    // 5. Scoped SSE stream & cross-scope session hijack rejection (403) + DELETE session (204)
    let mut sse_stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    sse_stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    write!(
        sse_stream,
        "GET /mcp/proxy-guard/t/pg_scoped_secret_99/sse HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\n\r\n"
    )
    .unwrap();
    sse_stream.flush().unwrap();

    let mut sse_buf = String::new();
    let mut chunk = [0u8; 512];
    while !sse_buf.contains("?sessionId=") {
        let n = sse_stream.read(&mut chunk).unwrap();
        assert!(n > 0);
        sse_buf.push_str(&String::from_utf8_lossy(&chunk[..n]));
    }
    let marker = "data: /mcp/proxy-guard/t/pg_scoped_secret_99?sessionId=";
    let idx = sse_buf.find(marker).expect("scoped SSE endpoint event");
    let sid = sse_buf[idx + marker.len()..]
        .lines()
        .next()
        .unwrap()
        .trim()
        .to_string();

    // Hijack attempt: use proxy-guard's sessionId against /mcp/muse-ai -> 403 Forbidden!
    let (st_hijack, _, _) = send_raw_http(
        port,
        "POST",
        &format!("/mcp/muse-ai?sessionId={sid}"),
        &[],
        Some(r#"{"jsonrpc":"2.0","id":5,"method":"tools/list"}"#),
    );
    assert_eq!(st_hijack, 403);

    // Terminate session cleanly via DELETE -> 204, then subsequent POST -> 404
    let (st_del, _, _) = send_raw_http(
        port,
        "DELETE",
        &format!("/mcp/proxy-guard/t/pg_scoped_secret_99?sessionId={sid}"),
        &[],
        None,
    );
    assert_eq!(st_del, 204);

    let (st_after_del, _, _) = send_raw_http(
        port,
        "POST",
        &format!("/mcp/proxy-guard/t/pg_scoped_secret_99?sessionId={sid}"),
        &[],
        Some(r#"{"jsonrpc":"2.0","id":6,"method":"ping"}"#),
    );
    assert_eq!(st_after_del, 404);

    // 6. CLI flag parsing for --mcp --module <id>
    assert_eq!(
        parse_stdio_mcp_scope(&[
            "toolcase-gateway".into(),
            "--mcp".into(),
            "--module".into(),
            "proxy-guard".into()
        ]),
        Some(Ok(McpScope::Module("proxy-guard".into())))
    );
    assert_eq!(
        parse_stdio_mcp_scope(&["toolcase-gateway".into(), "--mcp=core".into()]),
        Some(Ok(McpScope::Core))
    );

    drop(sse_stream);
    running.store(false, Ordering::Relaxed);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}
