use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;
use toolcase_gateway::config::{Config, ConfigStore};
use toolcase_gateway::features::dashboard::{mask_key, persist_jev_keys};
use toolcase_gateway::http::{header_value, read_response_head, ResponseHead};
use toolcase_gateway::providers::jev::accounts::JevAccountPool;
use toolcase_gateway::routes::route_request;

pub(crate) fn test_config() -> Config {
    Config {
        target_host: "127.0.0.1".into(),
        target_port: 20128,
        fallbacks: vec!["fail-try".into()],
        io_timeout: Some(Duration::from_secs(5)),
        retry_base_delay_ms: 100,
        max_retry_delay_ms: 5000,
        default_model: "gpt-5.6-sol".into(),
        museai_base_url: "https://muse.ai".into(),
        museai_cookie: "test-cookie".into(),
        museai_ws_url: "wss://hatch.metaaivm.com/v1/noise".into(),
        museai_access_token: "test-token".into(),
        museai_notary_token: "test-notary".into(),
        museai_vm_id: "test-vm".into(),
        museai_auto_cleanup_threads: true,
        museai_thread_retention_secs: 86400,
        jev_api_keys: vec![
            "sk-glm5-00bc9802bf5fd3545cbd00745429569fa4e871adb0c1d74b".into(),
            "sk-glm5-secondkey1234567890abcdef".into(),
        ],
        jev_base_url: "https://jev-ai.org".into(),
        ui_auth_enabled: false,
        ..Config::default()
    }
}

pub(crate) fn request_gateway(
    method: &str,
    path: &str,
    body: &[u8],
    store: &ConfigStore,
) -> (ResponseHead, Vec<u8>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let store_clone = store.clone();
    let handle = thread::spawn(move || {
        let (client, _) = listener.accept().unwrap();
        let _ = route_request(client, &store_clone);
    });

    let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        client,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .unwrap();
    if !body.is_empty() {
        client.write_all(body).unwrap();
    }
    client.flush().unwrap();
    let head = read_response_head(&mut client).unwrap();
    let mut resp_body = head.buffered_body.clone();
    let _ = client.read_to_end(&mut resp_body);
    handle.join().unwrap();
    (head, resp_body)
}

#[test]
fn dashboard_html_structure_and_assets() {
    let html = include_str!("../../assets/dashboard.html");
    let js = include_str!("../../assets/ui/dashboard.js");
    let combined = format!("{html}\n{js}");
    assert!(combined.contains("Gateway Dashboard"));
    assert!(combined.contains("OmniRoute Proxy"));
    assert!(combined.contains("Jev AI Decision API"));
    assert!(combined.contains("MuseAI Subsystem"));
    assert!(combined.contains("Jev AI Provider Multi-Account Pool"));
    assert!(combined.contains("Add Multi API Keys / Accounts"));
    assert!(combined.contains("Muse AI Subsystem Configuration"));
    assert!(combined.contains("Muse Sentinel Approval Mode"));
    assert!(combined.contains("Default Video Prompt"));
    assert!(combined.contains("/api/v1/dashboard/overview"));
    assert!(combined.contains("/api/v1/dashboard/accounts"));
    assert!(combined.contains("/api/v1/dashboard/muse-config"));
    assert!(combined.contains("DevTools HAR / Cookie Import"));
    assert!(combined.contains("muse-har-file"));
    assert!(combined.contains("muse-har-account-label"));
    assert!(combined.contains("muse-pool-card"));
    assert!(combined.contains("muse-pool-table"));
    assert!(combined.contains("muse-pool-tbody"));
    assert!(combined.contains("muse-pool-add-form"));
    assert!(combined.contains("muse-pool-cookies-input"));
    assert!(combined.contains("muse-pool-reset-all-btn"));
    assert!(combined.contains("/api/v1/dashboard/muse/accounts"));
    assert!(combined.contains("/muse-ai/v1/config/har"));
    assert!(combined.contains("/muse-config"));
    assert!(combined.contains("/muse-accounts"));
    assert!(!html.contains("style=\""));

    let accounts_html = include_str!("../../assets/muse-accounts.html");
    let accounts_js = include_str!("../../assets/ui/muse-accounts.js");
    assert!(accounts_html.contains("Muse Multi-Account Manager"));
    assert!(accounts_html.contains("/gateway-ui/muse-accounts.js"));
    assert!(!accounts_html.contains("style=\""));
    assert!(accounts_js.contains("/api/v1/dashboard/muse/accounts/update"));
    assert!(accounts_js.contains("/api/v1/dashboard/muse/accounts/remove"));
}

#[test]
fn dashboard_page_route_serves_html_and_rejects_post() {
    let store = ConfigStore::new(test_config(), PathBuf::from(".env.test_dashboard"));

    // GET /dashboard
    let (head, body) = request_gateway("GET", "/dashboard", b"", &store);
    assert_eq!(head.status, 200);
    let content_type = header_value(&head.headers, "content-type").unwrap();
    assert!(content_type.contains("text/html"));
    let csp = header_value(&head.headers, "content-security-policy").unwrap();
    assert!(
        csp.contains("style-src 'self' 'unsafe-inline'"),
        "CSP must permit unsafe-inline for styles: {csp}"
    );
    let body_str = String::from_utf8_lossy(&body);
    assert!(body_str.contains("Gateway Dashboard"));
    assert!(
        !body_str.contains("style="),
        "Dashboard HTML must not declare inline style attributes"
    );

    // GET /dashboard/ (with trailing slash)
    let (head_slash, body_slash) = request_gateway("GET", "/dashboard/", b"", &store);
    assert_eq!(head_slash.status, 200);
    assert!(String::from_utf8_lossy(&body_slash).contains("Gateway Dashboard"));

    // POST /dashboard -> 405 Method Not Allowed
    let (head_post, _) = request_gateway("POST", "/dashboard", b"", &store);
    assert_eq!(head_post.status, 405);
}

#[test]
fn dashboard_overview_returns_masked_keys_and_providers() {
    let store = ConfigStore::new(test_config(), PathBuf::from(".env.test_dashboard"));

    // GET /api/v1/dashboard/overview
    let (head, body) = request_gateway("GET", "/api/v1/dashboard/overview", b"", &store);
    assert_eq!(head.status, 200);
    let content_type = header_value(&head.headers, "content-type").unwrap();
    assert!(content_type.contains("application/json"));

    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "ok");
    assert_eq!(json["providers"]["jev"]["total_accounts"], 2);

    let accounts = json["providers"]["jev"]["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[0]["label"], "account-1 (..d74b)");
    assert_eq!(accounts[0]["masked_key"], "sk-glm...d74b");
    assert_eq!(accounts[1]["label"], "account-2 (..cdef)");
    assert_eq!(accounts[1]["masked_key"], "sk-glm...cdef");

    let or_fallback_models = json["providers"]["openrouter_jev"]["fallback_models"]
        .as_array()
        .unwrap();
    assert_eq!(or_fallback_models.len(), 2);
    assert_eq!(or_fallback_models[0], "baseten/mammoth-1:free");
    assert_eq!(or_fallback_models[1], "nace-ai/drex-max");

    // Full key must NEVER be leaked in JSON output
    let body_str = String::from_utf8_lossy(&body);
    assert!(!body_str.contains("00bc9802bf5fd3545cbd00745429569fa4e871adb0c1d74b"));
    assert!(!body_str.contains("secondkey1234567890abcdef"));

    // POST /api/v1/dashboard/overview -> 405 Method Not Allowed
    let (head_post, _) = request_gateway("POST", "/api/v1/dashboard/overview", b"", &store);
    assert_eq!(head_post.status, 405);
}

#[test]
fn dashboard_accounts_add_and_live_pool_update() {
    let tmp_env = std::env::temp_dir().join(format!("test_env_{}", uuid::Uuid::new_v4()));
    fs::write(&tmp_env, "GW_LISTEN_PORT=20129\n").unwrap();

    let mut cfg = test_config();
    cfg.jev_api_keys = vec!["sk-glm5-existing1111111111".into()];
    let store = ConfigStore::new(cfg, tmp_env.clone());

    assert_eq!(store.jev_pool().len(), 1);

    let payload =
        br#"{"provider":"jev","api_keys":["sk-glm5-added2222222222","sk-glm5-added3333333333"]}"#;
    let (head, body) = request_gateway("POST", "/api/v1/dashboard/accounts", payload, &store);
    assert_eq!(head.status, 200);

    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["provider"], "jev");
    assert_eq!(json["added_count"], 2);
    assert_eq!(json["total_accounts"], 3);

    // Live pool reflects newly added accounts immediately
    assert_eq!(store.jev_pool().len(), 3);
    assert_eq!(store.snapshot().jev_api_keys.len(), 3);
    let all_accounts = store.jev_pool().accounts();
    assert_eq!(all_accounts.len(), 3);
    assert_eq!(all_accounts[1].api_key, "sk-glm5-added2222222222");
    assert_eq!(all_accounts[2].api_key, "sk-glm5-added3333333333");

    // Live candidate accounts can rotate across all 3
    let candidates = store.jev_pool().candidate_accounts();
    assert_eq!(candidates.len(), 3);

    // Verify JSON persistence instead of mutating .env
    assert!(store.config_file.exists());
    let json_content = fs::read_to_string(&store.config_file).unwrap();
    assert!(json_content.contains("sk-glm5-added2222222222"));
    assert!(json_content.contains("sk-glm5-added3333333333"));

    // .env remains untouched with its original content
    let env_content = fs::read_to_string(&tmp_env).unwrap();
    assert_eq!(env_content, "GW_LISTEN_PORT=20129\n");

    let _ = fs::remove_file(&tmp_env);
    let _ = fs::remove_file(&store.config_file);
}

#[test]
fn dashboard_accounts_accepts_comma_and_newline_delimited_string() {
    let tmp_env = std::env::temp_dir().join(format!("test_env_{}", uuid::Uuid::new_v4()));
    let mut cfg = test_config();
    cfg.jev_api_keys = vec![];
    let store = ConfigStore::new(cfg, tmp_env.clone());

    let payload = br#"{"provider":"jev","keys":"sk-key-alpha12345678, sk-key-beta12345678\nsk-key-gamma12345678"}"#;
    let (head, body) = request_gateway("POST", "/api/v1/dashboard/accounts", payload, &store);
    assert_eq!(head.status, 200);

    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["added_count"], 3);
    assert_eq!(store.jev_pool().len(), 3);

    let _ = fs::remove_file(tmp_env);
}

#[test]
fn dashboard_accounts_rejects_malformed_and_unsupported_providers() {
    let store = ConfigStore::new(test_config(), PathBuf::from(".env.test_dashboard"));

    // Malformed JSON -> 400
    let (head_bad_json, _) =
        request_gateway("POST", "/api/v1/dashboard/accounts", b"not-json", &store);
    assert_eq!(head_bad_json.status, 400);

    // Unsupported provider -> 400
    let payload_unsupported = br#"{"provider":"unknown_provider","api_keys":["key1"]}"#;
    let (head_unsupported, body_unsupported) = request_gateway(
        "POST",
        "/api/v1/dashboard/accounts",
        payload_unsupported,
        &store,
    );
    assert_eq!(head_unsupported.status, 400);
    assert!(String::from_utf8_lossy(&body_unsupported).contains("Unsupported provider"));

    // Empty keys -> 400
    let payload_empty = br#"{"provider":"jev","api_keys":[]}"#;
    let (head_empty, body_empty) =
        request_gateway("POST", "/api/v1/dashboard/accounts", payload_empty, &store);
    assert_eq!(head_empty.status, 400);
    assert!(String::from_utf8_lossy(&body_empty).contains("No valid non-empty API keys"));

    // GET /api/v1/dashboard/accounts -> 405 Method Not Allowed
    let (head_get, _) = request_gateway("GET", "/api/v1/dashboard/accounts", b"", &store);
    assert_eq!(head_get.status, 405);
}

#[test]
fn dashboard_accounts_handles_duplicate_keys_gracefully() {
    let tmp_env = std::env::temp_dir().join(format!("test_env_{}", uuid::Uuid::new_v4()));
    let mut cfg = test_config();
    cfg.jev_api_keys = vec!["sk-glm5-existing1111111111".into()];
    let store = ConfigStore::new(cfg, tmp_env.clone());

    // Submit the duplicate key
    let payload = br#"{"provider":"jev","api_keys":["sk-glm5-existing1111111111"]}"#;
    let (head, body) = request_gateway("POST", "/api/v1/dashboard/accounts", payload, &store);
    assert_eq!(head.status, 200);

    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["added_count"], 0);
    assert_eq!(json["total_accounts"], 1);
    assert_eq!(store.jev_pool().len(), 1);

    let _ = fs::remove_file(tmp_env);
}

#[test]
fn dashboard_accounts_case_insensitive_provider_aliases() {
    let tmp_env = std::env::temp_dir().join(format!("test_env_{}", uuid::Uuid::new_v4()));
    let store = ConfigStore::new(test_config(), tmp_env.clone());

    for alias in ["JEV", "Jev-AI", "jev-ai"] {
        let payload = format!(r#"{{"provider":"{alias}","api_keys":["sk-alias-key-{alias}"]}}"#);
        let (head, body) = request_gateway(
            "POST",
            "/api/v1/dashboard/accounts",
            payload.as_bytes(),
            &store,
        );
        assert_eq!(head.status, 200, "alias {alias} must be accepted");
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["ok"], true);
    }
    let _ = fs::remove_file(tmp_env);
}

#[test]
fn dashboard_cors_preflight_supported() {
    let store = ConfigStore::new(test_config(), PathBuf::from(".env.test_dashboard"));
    for path in [
        "/gateway-config/dashboard",
        "/api/v1/dashboard/overview",
        "/api/v1/dashboard/accounts",
        "/api/v1/dashboard/config",
        "/api/v1/dashboard/muse-config",
    ] {
        let (head, _) = request_gateway("OPTIONS", path, b"", &store);
        assert_eq!(head.status, 200, "OPTIONS {path} must return 200");
        let allow_origin = header_value(&head.headers, "access-control-allow-origin").unwrap();
        assert_eq!(allow_origin, "*");
    }
}

#[test]
fn mask_key_security_unit_tests() {
    assert_eq!(mask_key(""), "");
    assert_eq!(mask_key("   "), "");
    assert_eq!(mask_key("123"), "***");
    assert_eq!(mask_key("1234567890"), "***");
    assert_eq!(
        mask_key("sk-glm5-00bc9802bf5fd3545cbd00745429569fa4e871adb0c1d74b"),
        "sk-glm...d74b"
    );
    assert_eq!(mask_key("abcdefghijklmnop"), "abcdef...mnop");
    assert_eq!(mask_key("🔑secret-value-12345"), "🔑secre...2345");
}

#[test]
fn jev_account_pool_short_key_labeling() {
    let pool = JevAccountPool::new(&["tiny".into()]);
    assert_eq!(pool.len(), 1);
    let accounts = pool.accounts();
    assert_eq!(accounts[0].label, "account-1");
    assert_eq!(accounts[0].api_key, "tiny");
}

#[test]
fn persist_jev_keys_preserves_other_variables_and_creates_clean_file() {
    let tmp_env = std::env::temp_dir().join(format!("test_env_{}", uuid::Uuid::new_v4()));
    let initial_content =
        "GW_LISTEN_PORT=20129\nexport GW_JEV_API_KEYS=\"old-key\"\nGW_JEV_BASE_URL=https://jev-ai.org\n";
    fs::write(&tmp_env, initial_content).unwrap();

    let keys = vec!["key-1".to_string(), "key-2".to_string()];
    persist_jev_keys(&tmp_env, &keys).unwrap();

    let content = fs::read_to_string(&tmp_env).unwrap();
    assert!(content.contains("GW_LISTEN_PORT=20129"));
    assert!(content.contains("GW_JEV_BASE_URL=https://jev-ai.org"));
    assert!(content.contains("GW_JEV_API_KEYS=\"key-1,key-2\""));
    assert!(!content.contains("old-key"));

    // Empty keys does nothing
    persist_jev_keys(&tmp_env, &[]).unwrap();
    let _ = fs::remove_file(&tmp_env);

    // Missing file creation
    let new_tmp = std::env::temp_dir().join(format!("test_env_new_{}", uuid::Uuid::new_v4()));
    persist_jev_keys(&new_tmp, &["fresh-key".to_string()]).unwrap();
    let content_new = fs::read_to_string(&new_tmp).unwrap();
    assert!(content_new.contains("GW_JEV_API_KEYS=\"fresh-key\""));
    let _ = fs::remove_file(new_tmp);
}

#[test]
fn test_root_and_alias_redirect_to_dashboard() {
    let tmp_env = std::env::temp_dir().join(format!("test_env_{}", uuid::Uuid::new_v4()));
    fs::write(&tmp_env, "GW_LISTEN_PORT=20129\n").unwrap();
    let cfg = test_config();
    let store = ConfigStore::new(cfg, tmp_env.clone());

    // Test GET /
    let (head_root, _) = request_gateway("GET", "/", b"", &store);
    assert_eq!(head_root.status, 302);
    assert_eq!(
        header_value(&head_root.headers, "location"),
        Some("/dashboard")
    );

    // Test GET /gateway-config/dashboard
    let (head_alias, _) = request_gateway("GET", "/gateway-config/dashboard", b"", &store);
    assert_eq!(head_alias.status, 302);
    assert_eq!(
        header_value(&head_alias.headers, "location"),
        Some("/dashboard")
    );

    // Test GET /sw.js
    let (head_sw, _) = request_gateway("GET", "/sw.js", b"", &store);
    assert_eq!(head_sw.status, 200);

    let _ = fs::remove_file(tmp_env);
    let _ = fs::remove_file(store.config_file);
}
