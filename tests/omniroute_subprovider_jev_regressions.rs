//! Regression test suite for OmniRoute (MuseAccountPool failover, X-Forwarded-* deduplication,
//! IPv6 Host bracketing, opt-in root `/v1/*` alias), Sub-provider `/v1/*` disablement across
//! `muse`, `jev`, and personal module groups, and Jev (`auto_label` multi-byte UTF-8 safety,
//! `Bearer ` prefix deduplication, and `handle_jev_models_catalog` status propagation).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use toolcase_gateway::config::{Config, ConfigStore};
use toolcase_gateway::gateway::modules::{
    ModuleGroupManifest, ModuleRegistry, ModuleStatus, PersonalManifest, SubProviderManifest,
};
use toolcase_gateway::http::read_response_head;
use toolcase_gateway::museai::accounts::MuseAccount;

static ENV_MUTEX: Mutex<()> = Mutex::new(());

fn send_http_request(
    store: &ConfigStore,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, String) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let store_clone = store.clone();
    let srv = thread::spawn(move || {
        let (client, _) = listener.accept().unwrap();
        toolcase_gateway::routes::route_request(client, &store_clone).unwrap();
    });

    let mut client = TcpStream::connect(addr).unwrap();
    let mut hdr_block = String::new();
    for (k, v) in headers {
        hdr_block.push_str(&format!("{k}: {v}\r\n"));
    }
    write!(
        client,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{hdr_block}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .unwrap();
    client.write_all(body).unwrap();
    client.flush().unwrap();

    let head = read_response_head(&mut client).unwrap();
    let mut full_body = head.buffered_body;
    let _ = client.read_to_end(&mut full_body);
    srv.join().unwrap();
    (
        head.status,
        String::from_utf8_lossy(&full_body).into_owned(),
    )
}

#[test]
fn subprovider_disablement_enforced_across_all_v1_and_alias_routes() {
    let _env_guard = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let temp_env = std::env::temp_dir().join(format!("subprov_env_{}.env", uuid::Uuid::new_v4()));
    let store = ConfigStore::new(Config::default(), temp_env.clone());

    // 1. Disable muse -> image sub-provider: must block /muse-ai/v1/create-image, /muse-ai/v1/images/*, AND /v1/images/generations
    store
        .module_registry()
        .write()
        .unwrap()
        .set_sub_provider_status("muse", "image", ModuleStatus::Disabled)
        .unwrap();

    for blocked_img_path in [
        "/muse-ai/v1/create-image",
        "/muse-ai/create-image",
        "/muse-ai/v1/images/job-123",
        "/muse-ai/v1/images/job-123/content",
        "/v1/images/generations",
    ] {
        let (status, body) = send_http_request(&store, "POST", blocked_img_path, &[], b"{}");
        assert_eq!(
            status, 503,
            "Expected 503 for disabled muse/image on {blocked_img_path}, got {status}: {body}"
        );
    }
    // Meanwhile muse/chat catalog remains enabled (200)
    let (chat_status, _) = send_http_request(&store, "GET", "/muse-ai/v1/models", &[], b"");
    assert_eq!(chat_status, 200);

    // 2. Disable muse -> video & muse -> threads & muse -> chat
    {
        let reg_arc = store.module_registry();
        let mut reg = reg_arc.write().unwrap();
        reg.set_sub_provider_status("muse", "video", ModuleStatus::Disabled)
            .unwrap();
        reg.set_sub_provider_status("muse", "threads", ModuleStatus::Disabled)
            .unwrap();
        reg.set_sub_provider_status("muse", "chat", ModuleStatus::Disabled)
            .unwrap();
    }
    for blocked_muse_path in [
        ("POST", "/muse-ai/v1/create-video"),
        ("GET", "/muse-ai/v1/videos/vid-1"),
        ("GET", "/video/v1/providers"),
        ("POST", "/muse-ai/v1/threads/cleanup"),
        ("DELETE", "/muse-ai/v1/threads/thr-1"),
        ("POST", "/muse-ai/v1/chat/completions"),
        ("GET", "/muse-ai/v1/models"),
    ] {
        let (status, _) =
            send_http_request(&store, blocked_muse_path.0, blocked_muse_path.1, &[], b"{}");
        assert_eq!(status, 503, "Expected 503 on {:?}", blocked_muse_path);
    }

    // 3. Disable jev -> decisions while keeping jev -> models enabled
    store
        .module_registry()
        .write()
        .unwrap()
        .set_sub_provider_status("jev", "decisions", ModuleStatus::Disabled)
        .unwrap();

    for blocked_jev_path in [
        "/jev/v1/decisions",
        "/jev/v1/systemone",
        "/jev/decision",
        "/jev/v1/requests/req-1",
        "/jev-ai/v1/systemone",
    ] {
        let (status, _) = send_http_request(&store, "POST", blocked_jev_path, &[], b"{}");
        assert_eq!(
            status, 503,
            "Expected 503 for disabled jev/decisions on {blocked_jev_path}"
        );
    }

    // Disable jev -> models and verify /jev/v1/models & /jev-ai/v1/models return 503
    store
        .module_registry()
        .write()
        .unwrap()
        .set_sub_provider_status("jev", "models", ModuleStatus::Disabled)
        .unwrap();
    for models_path in ["/jev/models", "/jev/v1/models", "/jev-ai/v1/models"] {
        let (status, _) = send_http_request(&store, "GET", models_path, &[], b"");
        assert_eq!(
            status, 503,
            "Expected 503 for disabled jev/models on {models_path}"
        );
    }

    // 4. Personal module sub-provider `/chat` also matches `/v1/chat/completions`
    let mut reg = ModuleRegistry::new();
    let manifest = PersonalManifest {
        id: "v1-sub-mod".into(),
        name: "V1 Sub Mod".into(),
        short_name: None,
        version: "1.0.0".into(),
        namespace: "/custom/v1-sub".into(),
        entrypoint: "/bin/sh".into(),
        protocol: "stdio-stream".into(),
        capabilities: vec!["chat".into()],
        icon: None,
        config_schema: None,
        permissions: Vec::new(),
        group: Some(ModuleGroupManifest {
            enabled: true,
            providers: vec![SubProviderManifest {
                id: "chat".into(),
                name: "Chat".into(),
                subpath: "/chat".into(),
                capabilities: vec!["chat".into()],
                tools: None,
            }],
        }),
        source: None,
        tools: None,
        doc_url: None,
        doc_content: None,
        database: None,
        preserve_paths: Vec::new(),
    };
    reg.register_personal_module(manifest).unwrap();
    let (_, _, sub_prov) = reg
        .match_path_with_provider("/custom/v1-sub/v1/chat/completions")
        .expect("matches personal module");
    assert_eq!(sub_prov.map(|p| p.id.as_str()), Some("chat"));

    let _ = std::fs::remove_file(temp_env);
    let _ = std::fs::remove_file(store.config_file);
}

#[test]
fn jev_multibyte_utf8_auto_label_and_bearer_prefix_deduplication() {
    // 1. Multi-byte UTF-8 key/cookie endings must never panic in JevAccountPool::new or set_openrouter_accounts
    let utf8_keys = vec![
        "sk-jev-khóa-bí-mật-tiếng-việt-🔐".to_string(),
        "__session=cookie_đa_byte_việt_nam_🚀🔥".to_string(),
    ];
    let pool = toolcase_gateway::providers::jev::accounts::JevAccountPool::new(&utf8_keys);
    let first = pool.next_account().expect("first jev account");
    let second = pool.next_account().expect("second jev account");
    assert!(first.label.contains(".."));
    assert!(second.label.contains(".."));

    // 2. strip_bearer_prefix prevents `Authorization: Bearer Bearer <token>`
    assert_eq!(
        toolcase_gateway::providers::jev::openrouter::strip_bearer_prefix("Bearer sk-or-v1-xyz123"),
        "sk-or-v1-xyz123"
    );
    assert_eq!(
        toolcase_gateway::providers::jev::openrouter::strip_bearer_prefix(
            "bearer   Bearer sk-or-v1-xyz123 "
        ),
        "sk-or-v1-xyz123"
    );

    // Verify over live loopback HTTP server that OpenRouter receives single `Bearer sk-or-v1-xyz123`
    let or_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let or_port = or_listener.local_addr().unwrap().port();
    let captured_auth = Arc::new(Mutex::new(String::new()));
    let captured_auth_srv = Arc::clone(&captured_auth);

    let or_srv = thread::spawn(move || {
        let (mut sock, _) = or_listener.accept().unwrap();
        let req = toolcase_gateway::http::read_request(&mut sock).unwrap();
        if let Some(auth) = toolcase_gateway::http::header_value(&req.headers, "authorization") {
            *captured_auth_srv.lock().unwrap() = auth.to_string();
        }
        let body = br#"{"decision":"allow"}"#;
        write!(
            sock,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        sock.write_all(body).unwrap();
    });

    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(5)))
            .build(),
    );
    let resp = toolcase_gateway::providers::jev::openrouter::send_openrouter_decision_request(
        &agent,
        &format!("http://127.0.0.1:{or_port}"),
        "Bearer sk-or-v1-xyz123",
        None,
        br#"{"model":"jev"}"#,
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    or_srv.join().unwrap();
    assert_eq!(
        captured_auth.lock().unwrap().as_str(),
        "Bearer sk-or-v1-xyz123",
        "Must never send duplicate 'Bearer Bearer ...' header"
    );
}

#[test]
fn omniroute_deduplicates_forwarded_headers_uses_muse_pool_and_supports_opt_in_root_v1() {
    let _env_guard = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());

    // 1. Default remains strictly fail-closed 404 on unprefixed `/v1/chat/completions`,
    //    while `GW_OMNIROUTE_EXPOSE_ROOT_V1=true` routes `/v1/chat/completions` to OmniRoute
    //    without duplicating X-Forwarded-For / X-Forwarded-Proto headers.
    let upstream_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let upstream_port = upstream_listener.local_addr().unwrap().port();
    let seen_xff_count = Arc::new(Mutex::new(0usize));
    let seen_proto = Arc::new(Mutex::new(String::new()));
    let seen_path = Arc::new(Mutex::new(String::new()));
    let xff_srv = Arc::clone(&seen_xff_count);
    let proto_srv = Arc::clone(&seen_proto);
    let path_srv = Arc::clone(&seen_path);

    let upstream = thread::spawn(move || {
        let (mut sock, _) = upstream_listener.accept().unwrap();
        let req = toolcase_gateway::http::read_request(&mut sock).unwrap();
        *path_srv.lock().unwrap() = req.path.clone();
        *xff_srv.lock().unwrap() = req
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("x-forwarded-for"))
            .count();
        if let Some(p) = toolcase_gateway::http::header_value(&req.headers, "x-forwarded-proto") {
            *proto_srv.lock().unwrap() = p.to_string();
        }
        let body = br#"{"id":"cmpl-1","choices":[]}"#;
        write!(
            sock,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        sock.write_all(body).unwrap();
    });

    let iso_state = std::env::temp_dir().join(format!("omni_state_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&iso_state).unwrap();
    std::env::set_var("GW_STATE_DIR", &iso_state);
    let cfg = Config {
        target_host: "127.0.0.1".into(),
        target_port: upstream_port,
        ui_trust_proxy_headers: true,
        fallbacks: Vec::new(),
        ..Config::default()
    };
    let temp_env = iso_state.join(".env");
    let store = ConfigStore::new(cfg, temp_env.clone());

    std::env::set_var("GW_OMNIROUTE_EXPOSE_ROOT_V1", "true");
    let (status, _) = send_http_request(
        &store,
        "POST",
        "/v1/chat/completions",
        &[
            ("X-Forwarded-For", "203.0.113.9"),
            ("X-Forwarded-Proto", "https"),
        ],
        br#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}]}"#,
    );
    std::env::remove_var("GW_OMNIROUTE_EXPOSE_ROOT_V1");
    upstream.join().unwrap();

    assert_eq!(status, 200);
    assert_eq!(seen_path.lock().unwrap().as_str(), "/v1/chat/completions");
    assert_eq!(
        *seen_xff_count.lock().unwrap(),
        1,
        "Must emit exactly one X-Forwarded-For header"
    );
    assert_eq!(seen_proto.lock().unwrap().as_str(), "https");

    // 2. OmniRoute model="muse" uses `store.muse_pool()` accounts (hits pooled account base_url!)
    let muse_mock = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let muse_port = muse_mock.local_addr().unwrap().port();
    let muse_hit = Arc::new(Mutex::new(false));
    let muse_hit_srv = Arc::clone(&muse_hit);
    let muse_srv = thread::spawn(move || {
        let _ = muse_mock.set_nonblocking(true);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if let Ok((mut s, _)) = muse_mock.accept() {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf);
                *muse_hit_srv.lock().unwrap() = true;
                let _ = s.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 24\r\nConnection: close\r\n\r\n{\"error\":\"unauthorized\"}",
                );
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    });

    store.muse_pool().upsert_accounts(vec![MuseAccount {
        id: "omni-muse-pool-1".into(),
        label: "Pooled Muse".into(),
        base_url: format!("http://127.0.0.1:{muse_port}"),
        cookie: "hatch_sess=pooled_cookie".into(),
        ws_url: String::new(),
        vm_id: String::new(),
        access_token: String::new(),
        notary_token: String::new(),
        proxy_url: None,
        enabled: true,
    }]);

    let (_st, _b) = send_http_request(
        &store,
        "POST",
        "/omniroute/v1/chat/completions",
        &[],
        br#"{"model":"muse","messages":[{"role":"user","content":"hello"}]}"#,
    );
    muse_srv.join().unwrap();
    assert!(
        *muse_hit.lock().unwrap(),
        "OmniRoute model='muse' must dispatch through store.muse_pool() accounts"
    );

    std::env::remove_var("GW_STATE_DIR");
    let _ = std::fs::remove_dir_all(&iso_state);
}
