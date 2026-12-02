use crate::config_storage_tests::{request_gateway, test_config};
use std::fs;
use toolcase_gateway::config::{load_persistent_config, ConfigStore};

#[test]
fn test_dashboard_update_muse_config_api_and_json_persistence() {
    let tmp_env = std::env::temp_dir().join(format!("test_env_{}", uuid::Uuid::new_v4()));
    let tmp_json = std::env::temp_dir().join(format!("test_cfg_{}.json", uuid::Uuid::new_v4()));
    let env_initial_content = "GW_LISTEN_PORT=20129\n";
    fs::write(&tmp_env, env_initial_content).unwrap();

    let store = ConfigStore::new_with_limits_and_config_file(
        test_config(),
        tmp_env.clone(),
        tmp_json.clone(),
        256,
        1024 * 1024,
    );

    let payload = serde_json::json!({
        "base_url": "https://custom-muse.example.com",
        "ws_url": "wss://custom-ws.example.com/v1/noise",
        "vm_id": "vm-xyz-123",
        "access_token": "sk-secret-token-abcdef123456",
        "notary_token": "notary-secret-7890",
        "cookie": "session=auth-cookie-value",
        "default_video_prompt": "Updated dynamic video prompt",
        "approval_mode": "on",
        "allowed_destinations": ["muse.ai", "api.muse.ai"],
        "allowed_types": ["network"],
        "timeout_secs": 45
    });
    let payload_bytes = serde_json::to_vec(&payload).unwrap();

    let (head, body) = request_gateway(
        "POST",
        "/api/v1/dashboard/muse-config",
        &payload_bytes,
        &store,
    );
    assert_eq!(head.status, 200);

    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(
        json["museai"]["base_url"],
        "https://custom-muse.example.com"
    );
    assert_eq!(
        json["museai"]["ws_url"],
        "wss://custom-ws.example.com/v1/noise"
    );
    assert_eq!(json["museai"]["vm_id"], "vm-xyz-123");
    assert_eq!(json["museai"]["configured"], true);
    assert_eq!(json["museai"]["has_access_token"], true);
    assert_eq!(json["museai"]["has_notary_token"], true);
    assert_eq!(json["museai"]["has_cookie"], true);
    assert_eq!(json["museai"]["masked_access_token"], "sk-sec...3456");
    assert_eq!(
        json["museai"]["default_video_prompt"],
        "Updated dynamic video prompt"
    );
    assert_eq!(json["museai"]["approval"]["mode"], "on");
    assert_eq!(
        json["museai"]["approval"]["allowed_destinations"],
        serde_json::json!(["muse.ai", "api.muse.ai"])
    );
    assert_eq!(
        json["museai"]["approval"]["allowed_types"],
        serde_json::json!(["network"])
    );
    assert_eq!(json["museai"]["approval"]["timeout_secs"], 45);

    // In-memory store snapshot updated
    let snapshot = store.snapshot();
    assert_eq!(snapshot.museai_base_url, "https://custom-muse.example.com");
    assert_eq!(
        snapshot.museai_ws_url,
        "wss://custom-ws.example.com/v1/noise"
    );
    assert_eq!(snapshot.museai_vm_id, "vm-xyz-123");
    assert_eq!(snapshot.museai_access_token, "sk-secret-token-abcdef123456");
    assert_eq!(snapshot.museai_notary_token, "notary-secret-7890");
    assert_eq!(snapshot.museai_cookie, "session=auth-cookie-value");
    assert_eq!(
        snapshot.default_video_prompt,
        "Updated dynamic video prompt"
    );
    assert_eq!(
        snapshot.muse_approval.mode,
        toolcase_gateway::config::MuseApprovalMode::ScopedAuto
    );
    assert_eq!(
        snapshot.muse_approval.allowed_destinations,
        vec!["muse.ai", "api.muse.ai"]
    );
    assert_eq!(snapshot.muse_approval.allowed_types, vec!["network"]);
    assert_eq!(snapshot.muse_approval.approval_timeout_secs, 45);

    // Persisted to standalone JSON file
    assert!(tmp_json.exists());
    let loaded = load_persistent_config(&tmp_json).expect("failed to read persisted json");
    assert_eq!(
        loaded.museai_base_url.as_deref(),
        Some("https://custom-muse.example.com")
    );
    assert_eq!(
        loaded.museai_ws_url.as_deref(),
        Some("wss://custom-ws.example.com/v1/noise")
    );
    assert_eq!(loaded.museai_vm_id.as_deref(), Some("vm-xyz-123"));
    assert_eq!(
        loaded.museai_access_token.as_deref(),
        Some("sk-secret-token-abcdef123456")
    );
    assert_eq!(
        loaded.museai_cookie.as_deref(),
        Some("session=auth-cookie-value")
    );
    assert_eq!(
        loaded.default_video_prompt.as_deref(),
        Some("Updated dynamic video prompt")
    );
    assert_eq!(loaded.muse_approval_mode.as_deref(), Some("on"));
    assert_eq!(
        loaded.muse_approval_allowed_destinations,
        Some(vec!["muse.ai".into(), "api.muse.ai".into()])
    );
    assert_eq!(
        loaded.muse_approval_allowed_types,
        Some(vec!["network".into()])
    );
    assert_eq!(loaded.muse_approval_timeout_secs, Some(45));

    // .env remains untouched
    let env_after = fs::read_to_string(&tmp_env).unwrap();
    assert_eq!(env_after, env_initial_content);

    let _ = fs::remove_file(tmp_env);
    let _ = fs::remove_file(tmp_json);
}

#[test]
fn test_dashboard_update_muse_config_validation_and_secrets_preservation() {
    let tmp_env = std::env::temp_dir().join(format!("test_env_{}", uuid::Uuid::new_v4()));
    let tmp_json = std::env::temp_dir().join(format!("test_cfg_{}.json", uuid::Uuid::new_v4()));
    let store = ConfigStore::new_with_limits_and_config_file(
        test_config(),
        tmp_env.clone(),
        tmp_json.clone(),
        256,
        1024 * 1024,
    );

    // Initial credentials
    {
        let mut conf = store.write_guard();
        conf.museai_access_token = "existing-token".into();
        conf.museai_cookie = "existing-cookie".into();
    }

    // Update only vm_id leaving tokens blank
    let partial_payload = br#"{"vm_id":"vm-new-456","base_url":"","access_token":""}"#;
    let (head, body) = request_gateway(
        "POST",
        "/api/v1/dashboard/muse-config",
        partial_payload,
        &store,
    );
    assert_eq!(head.status, 200);

    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["museai"]["vm_id"], "vm-new-456");
    assert_eq!(json["museai"]["has_access_token"], true);
    assert_eq!(json["museai"]["has_cookie"], true);

    let snapshot = store.snapshot();
    assert_eq!(snapshot.museai_vm_id, "vm-new-456");
    assert_eq!(snapshot.museai_access_token, "existing-token");
    assert_eq!(snapshot.museai_cookie, "existing-cookie");

    // Invalid base_url
    let bad_base = br#"{"base_url":"ftp://invalid-url"}"#;
    let (head_bad_base, _) =
        request_gateway("POST", "/api/v1/dashboard/muse-config", bad_base, &store);
    assert_eq!(head_bad_base.status, 400);

    // Invalid ws_url
    let bad_ws = br#"{"ws_url":"http://not-a-websocket"}"#;
    let (head_bad_ws, _) = request_gateway("POST", "/api/v1/dashboard/muse-config", bad_ws, &store);
    assert_eq!(head_bad_ws.status, 400);

    // Invalid approval_mode
    let bad_mode = br#"{"approval_mode":"super-allow-everything"}"#;
    let (head_bad_mode, _) =
        request_gateway("POST", "/api/v1/dashboard/muse-config", bad_mode, &store);
    assert_eq!(head_bad_mode.status, 400);

    // Invalid JSON
    let (head_bad_json, _) = request_gateway(
        "POST",
        "/api/v1/dashboard/muse-config",
        b"broken-json",
        &store,
    );
    assert_eq!(head_bad_json.status, 400);

    // Method Not Allowed
    let (head_get, _) = request_gateway("GET", "/api/v1/dashboard/muse-config", b"", &store);
    assert_eq!(head_get.status, 405);

    let _ = fs::remove_file(tmp_env);
    let _ = fs::remove_file(tmp_json);
}

#[test]
fn dashboard_accounts_openrouter_explicit_key_and_cookie_ingest_and_persistence() {
    let tmp_env = std::env::temp_dir().join(format!("test_env_{}", uuid::Uuid::new_v4()));
    fs::write(&tmp_env, "GW_LISTEN_PORT=20129\n").unwrap();

    let cfg = crate::dashboard_tests::test_config();
    let store = ConfigStore::new(cfg, tmp_env.clone());

    // Ingest with explicit openrouter-key provider
    let key_payload =
        br#"{"provider":"openrouter-key","api_keys":["custom-label:sk-or-v1-explicit-key"]}"#;
    let (head1, body1) = request_gateway("POST", "/api/v1/dashboard/accounts", key_payload, &store);
    assert_eq!(head1.status, 200);
    let parsed1: serde_json::Value = serde_json::from_slice(&body1).unwrap();
    assert_eq!(parsed1["ok"], true);
    assert_eq!(parsed1["added_count"], 1);

    // Ingest with explicit openrouter-cookie provider
    let cookie_payload =
        br#"{"provider":"openrouter-cookie","api_keys":["session-label:or_cookie_token=val"]}"#;
    let (head2, body2) =
        request_gateway("POST", "/api/v1/dashboard/accounts", cookie_payload, &store);
    assert_eq!(head2.status, 200);
    let parsed2: serde_json::Value = serde_json::from_slice(&body2).unwrap();
    assert_eq!(parsed2["ok"], true);
    assert_eq!(parsed2["added_count"], 1);

    let or_accounts = store.jev_pool().openrouter_accounts();
    assert_eq!(or_accounts.len(), 2);
    assert_eq!(or_accounts[0].api_key, "sk-or-v1-explicit-key");
    assert_eq!(or_accounts[0].cookie, "");
    assert_eq!(or_accounts[0].label, "custom-label");

    assert_eq!(or_accounts[1].api_key, "");
    assert_eq!(or_accounts[1].cookie, "or_cookie_token=val");
    assert_eq!(or_accounts[1].label, "session-label");

    let _ = fs::remove_file(tmp_env);
    let _ = fs::remove_file(store.config_file);
}

#[test]
fn test_dashboard_update_muse_config_nested_approval_and_overview_sync() {
    let tmp_env = std::env::temp_dir().join(format!("test_env_{}", uuid::Uuid::new_v4()));
    let tmp_json = std::env::temp_dir().join(format!("test_cfg_{}.json", uuid::Uuid::new_v4()));
    fs::write(&tmp_env, "GW_LISTEN_PORT=20129\n").unwrap();

    let store = ConfigStore::new_with_limits_and_config_file(
        test_config(),
        tmp_env.clone(),
        tmp_json.clone(),
        256,
        1024 * 1024,
    );

    // Payload mimicking exact format sent by dashboard.js initMuseForm()
    let payload = serde_json::json!({
        "base_url": "https://muse.example.com",
        "ws_url": "wss://vm-abc.metaaivm.com/",
        "vm_id": "vm-abc",
        "access_token": "sk-token-1234567890",
        "cookie": "hatch_sess=val1234567890",
        "default_video_prompt": "A soaring hawk",
        "approval": {
            "mode": "on",
            "timeout_secs": 60,
            "allowed_destinations": ["custom.muse.ai"],
            "allowed_types": ["network", "filesystem"]
        }
    });
    let (head, body) = request_gateway(
        "POST",
        "/api/v1/dashboard/muse-config",
        &serde_json::to_vec(&payload).unwrap(),
        &store,
    );
    assert_eq!(head.status, 200);

    let res: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(res["ok"], true);
    assert_eq!(res["museai"]["approval"]["mode"], "on");
    assert_eq!(res["museai"]["approval"]["timeout_secs"], 60);
    assert_eq!(
        res["museai"]["approval"]["allowed_destinations"],
        serde_json::json!(["custom.muse.ai"])
    );
    assert_eq!(
        res["museai"]["approval"]["allowed_types"],
        serde_json::json!(["network", "filesystem"])
    );

    // Check overview returns updated muse config in both config and providers.museai
    let (head_ov, body_ov) = request_gateway("GET", "/api/v1/dashboard/overview", b"", &store);
    assert_eq!(head_ov.status, 200);
    let overview: serde_json::Value = serde_json::from_slice(&body_ov).unwrap();
    assert_eq!(
        overview["config"]["museai_base_url"],
        "https://muse.example.com"
    );
    assert_eq!(
        overview["config"]["museai_ws_url"],
        "wss://vm-abc.metaaivm.com/"
    );
    assert_eq!(overview["config"]["museai_vm_id"], "vm-abc");
    assert_eq!(overview["config"]["default_video_prompt"], "A soaring hawk");

    assert_eq!(
        overview["providers"]["museai"]["base_url"],
        "https://muse.example.com"
    );
    assert_eq!(
        overview["providers"]["museai"]["ws_url"],
        "wss://vm-abc.metaaivm.com/"
    );
    assert_eq!(overview["providers"]["museai"]["vm_id"], "vm-abc");
    assert_eq!(overview["providers"]["museai"]["approval"]["mode"], "on");
    assert_eq!(
        overview["providers"]["museai"]["approval"]["timeout_secs"],
        60
    );

    let _ = fs::remove_file(tmp_env);
    let _ = fs::remove_file(tmp_json);
}

#[test]
fn test_dashboard_muse_cleanup_cron_config_and_manual_trigger() {
    let tmp_env = std::env::temp_dir().join(format!("test_env_{}", uuid::Uuid::new_v4()));
    let tmp_json = std::env::temp_dir().join(format!("test_cfg_{}.json", uuid::Uuid::new_v4()));
    let env_initial_content = "GW_LISTEN_PORT=20130\n";
    fs::write(&tmp_env, env_initial_content).unwrap();

    let store = ConfigStore::new_with_limits_and_config_file(
        test_config(),
        tmp_env.clone(),
        tmp_json.clone(),
        256,
        1024 * 1024,
    );

    // 1. Update cleanup cronjob configuration via dashboard
    let update_payload = serde_json::json!({
        "auto_cleanup_threads": false,
        "thread_retention_secs": 3600,
        "cleanup_interval_secs": 120
    });
    let (head, body) = request_gateway(
        "POST",
        "/api/v1/dashboard/muse-config",
        &serde_json::to_vec(&update_payload).unwrap(),
        &store,
    );
    assert_eq!(head.status, 200);

    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["museai"]["auto_cleanup_threads"], false);
    assert_eq!(json["museai"]["thread_retention_secs"], 3600);
    assert_eq!(json["museai"]["cleanup_interval_secs"], 120);
    assert!(json["museai"]["cleanup_stats"].is_object());

    // 2. Verify in-memory snapshot updated
    let snapshot = store.snapshot();
    assert!(!snapshot.museai_auto_cleanup_threads);
    assert_eq!(snapshot.museai_thread_retention_secs, 3600);
    assert_eq!(snapshot.museai_cleanup_interval_secs, 120);

    // 3. Verify saved to persistent JSON file
    assert!(tmp_json.exists());
    let loaded = load_persistent_config(&tmp_json).expect("failed to load persistent json");
    assert_eq!(loaded.museai_auto_cleanup_threads, Some(false));
    assert_eq!(loaded.museai_thread_retention_secs, Some(3600));
    assert_eq!(loaded.museai_cleanup_interval_secs, Some(120));

    // 4. Trigger on-demand manual cleanup endpoint
    let (clean_head, clean_body) =
        request_gateway("POST", "/api/v1/dashboard/muse/cleanup", b"", &store);
    assert_eq!(clean_head.status, 200);
    let clean_res: serde_json::Value = serde_json::from_slice(&clean_body).unwrap();
    assert_eq!(clean_res["ok"], true);
    assert_eq!(clean_res["status"], "completed");
    assert_eq!(clean_res["auto_cleanup_threads"], false);
    assert_eq!(clean_res["thread_retention_secs"], 3600);
    assert_eq!(clean_res["cleanup_interval_secs"], 120);
    assert!(clean_res["threads_purged"].is_number());
    assert!(clean_res["stats"].is_object());

    // 5. Verify overview endpoint surfaces cleanup settings and stats
    let (ov_head, ov_body) = request_gateway("GET", "/api/v1/dashboard/overview", b"", &store);
    assert_eq!(ov_head.status, 200);
    let overview: serde_json::Value = serde_json::from_slice(&ov_body).unwrap();
    assert_eq!(
        overview["providers"]["museai"]["auto_cleanup_threads"],
        false
    );
    assert_eq!(
        overview["providers"]["museai"]["thread_retention_secs"],
        3600
    );
    assert_eq!(
        overview["providers"]["museai"]["cleanup_interval_secs"],
        120
    );
    assert!(overview["providers"]["museai"]["cleanup_stats"].is_object());

    let _ = fs::remove_file(tmp_env);
    let _ = fs::remove_file(tmp_json);
}

#[test]
fn test_dashboard_update_muse_config_returns_500_when_persistent_save_fails() {
    let tmp_env = std::env::temp_dir().join(format!("test_env_fail_{}", uuid::Uuid::new_v4()));
    let bad_json_dir = std::env::temp_dir().join(format!("test_cfg_dir_{}", uuid::Uuid::new_v4()));
    fs::write(&tmp_env, "GW_LISTEN_PORT=20129\n").unwrap();
    fs::create_dir_all(&bad_json_dir).unwrap();

    let store = ConfigStore::new_with_limits_and_config_file(
        test_config(),
        tmp_env.clone(),
        bad_json_dir.clone(),
        256,
        1024 * 1024,
    );

    let payload = serde_json::to_vec(&serde_json::json!({
        "base_url": "https://persisted-fail.example.com",
        "max_concurrent_per_account": 3
    }))
    .unwrap();
    let (head, body) = request_gateway("POST", "/api/v1/dashboard/muse-config", &payload, &store);
    assert_eq!(head.status, 500);
    let err_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let msg = err_json["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        msg.contains("runtime configuration updated") && msg.contains("failed to save"),
        "unexpected error body: {err_json}"
    );
    assert_eq!(
        store.snapshot().museai_base_url,
        "https://persisted-fail.example.com"
    );

    let _ = fs::remove_file(tmp_env);
    let _ = fs::remove_dir_all(bad_json_dir);
}

#[test]
fn test_dashboard_muse_config_rejects_invalid_zeros_and_reports_pool_configured() {
    let tmp_env = std::env::temp_dir().join(format!("test_env_zero_{}", uuid::Uuid::new_v4()));
    let tmp_json =
        std::env::temp_dir().join(format!("test_cfg_zero_{}.json", uuid::Uuid::new_v4()));
    fs::write(&tmp_env, "GW_LISTEN_PORT=20129\n").unwrap();

    let mut cfg = test_config();
    cfg.museai_cookie = String::new();
    cfg.museai_access_token = String::new();
    let store = ConfigStore::new_with_limits_and_config_file(
        cfg,
        tmp_env.clone(),
        tmp_json.clone(),
        256,
        1024 * 1024,
    );
    store
        .add_muse_accounts_persisted(vec![toolcase_gateway::museai::MuseAccount {
            id: "pool-only".to_string(),
            label: "Pool Only".to_string(),
            base_url: "https://muse.ai".to_string(),
            cookie: "pool-cookie-only".to_string(),
            ws_url: String::new(),
            vm_id: String::new(),
            access_token: String::new(),
            notary_token: String::new(),
            proxy_url: None,
            enabled: true,
        }])
        .unwrap();

    for field in [
        "queue_workers",
        "max_concurrent_per_account",
        "account_cooldown_secs",
        "max_queue_depth",
    ] {
        let bad = serde_json::to_vec(&serde_json::json!({ field: 0 })).unwrap();
        let (head, _) = request_gateway("POST", "/api/v1/dashboard/muse-config", &bad, &store);
        assert_eq!(head.status, 400, "expected 400 when {field}=0");
    }

    // session_cache_ttl_secs=0 remains valid and pool-only setup reports configured=true.
    let ok_payload = serde_json::to_vec(&serde_json::json!({
        "session_cache_ttl_secs": 0,
        "max_queue_depth": 500
    }))
    .unwrap();
    let (ok_head, ok_body) =
        request_gateway("POST", "/api/v1/dashboard/muse-config", &ok_payload, &store);
    assert_eq!(ok_head.status, 200);
    let json: serde_json::Value = serde_json::from_slice(&ok_body).unwrap();
    assert_eq!(json["museai"]["configured"], true);

    let _ = fs::remove_file(tmp_env);
    let _ = fs::remove_file(tmp_json);
}
