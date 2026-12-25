//! Dashboard & HAR API tests for Muse multi-account pool management and encrypted persistence.

use crate::dashboard_tests::{request_gateway, test_config};
use std::fs;
use std::sync::Arc;
use toolcase_gateway::config::ConfigStore;
use toolcase_gateway::storage::{DatabaseEngine, SqliteStorage, StorageRepository};

#[test]
fn test_dashboard_muse_accounts_crud_and_encrypted_sqlite_persistence() {
    let tmp_dir = std::env::temp_dir().join(format!("muse_acc_db_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&tmp_dir).unwrap();
    let db_path = tmp_dir.join("gateway.db");
    let cfg_path = tmp_dir.join("gateway_config.json");
    let env_path = tmp_dir.join(".env");
    let enc_key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string();

    let storage: Arc<dyn StorageRepository> = Arc::new(
        SqliteStorage::open_with_key(
            DatabaseEngine::Sqlite(db_path.clone()),
            &tmp_dir,
            enc_key.clone(),
        )
        .unwrap(),
    );

    let mut cfg = test_config();
    cfg.museai_cookie.clear();
    cfg.museai_access_token.clear();
    cfg.museai_vm_id.clear();
    cfg.museai_ws_url.clear();
    let store = ConfigStore::new_with_limits_config_file_and_storage(
        cfg,
        env_path,
        cfg_path.clone(),
        1024,
        64 * 1024 * 1024,
        storage.clone(),
    );

    // 1. Add multiple Muse accounts via /api/v1/dashboard/accounts (cookies with commas & semicolons!)
    let payload = serde_json::json!({
        "provider": "muse",
        "accounts": [
            "alpha:datr=a1; layout_state=%5B1,2,3%5D; hatch_sess=secret-alpha-cookie",
            "beta:datr=b2; hatch_sess=secret-beta-cookie"
        ]
    });
    let (head, body) = request_gateway(
        "POST",
        "/api/v1/dashboard/accounts",
        &serde_json::to_vec(&payload).unwrap(),
        &store,
    );
    assert_eq!(head.status, 200);
    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["added_count"], 2);
    assert_eq!(parsed["total_accounts"], 2);
    assert_eq!(parsed["healthy_accounts"], 2);

    // Verify secrets are NOT leaked in API output
    let body_str = String::from_utf8_lossy(&body);
    assert!(!body_str.contains("secret-alpha-cookie"));
    assert!(!body_str.contains("secret-beta-cookie"));

    // 2. Verify accounts are persisted ENCRYPTED at rest in gateway.db
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let stored_raw: Vec<String> = conn
        .prepare("SELECT key FROM accounts WHERE provider = 'muse'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(stored_raw.len(), 2);
    for raw in &stored_raw {
        assert!(!raw.contains("secret-alpha-cookie"));
        assert!(!raw.contains("secret-beta-cookie"));
    }

    // Reopening storage with the same key recovers both full accounts cleanly
    let reopened =
        SqliteStorage::open_with_key(DatabaseEngine::Sqlite(db_path.clone()), &tmp_dir, enc_key)
            .unwrap();
    let recovered = reopened.get_accounts_by_provider("muse").unwrap();
    assert_eq!(recovered.len(), 2);
    let mut cookies_by_label = std::collections::HashMap::new();
    for item in &recovered {
        let acc: toolcase_gateway::museai::accounts::MuseAccount =
            serde_json::from_str(&item.key).unwrap();
        cookies_by_label.insert(acc.label.clone(), acc.cookie);
    }
    assert_eq!(
        cookies_by_label.get("alpha").map(String::as_str),
        Some("datr=a1; layout_state=%5B1,2,3%5D; hatch_sess=secret-alpha-cookie")
    );
    assert_eq!(
        cookies_by_label.get("beta").map(String::as_str),
        Some("datr=b2; hatch_sess=secret-beta-cookie")
    );

    // 3. List accounts & overview
    let (list_head, list_body) =
        request_gateway("GET", "/api/v1/dashboard/muse/accounts", b"", &store);
    assert_eq!(list_head.status, 200);
    let list_json: serde_json::Value = serde_json::from_slice(&list_body).unwrap();
    let first_id = list_json["accounts"][0]["id"].as_str().unwrap().to_string();

    let (ov_head, ov_body) = request_gateway("GET", "/api/v1/dashboard/overview", b"", &store);
    assert_eq!(ov_head.status, 200);
    let ov_json: serde_json::Value = serde_json::from_slice(&ov_body).unwrap();
    assert_eq!(ov_json["providers"]["museai"]["total_accounts"], 2);

    // 4. Toggle disabled & re-enable
    let (tog_head, tog_body) = request_gateway(
        "POST",
        "/api/v1/dashboard/muse/accounts/toggle",
        &serde_json::to_vec(&serde_json::json!({"id": first_id, "enabled": false})).unwrap(),
        &store,
    );
    assert_eq!(tog_head.status, 200);
    let tog_json: serde_json::Value = serde_json::from_slice(&tog_body).unwrap();
    assert_eq!(tog_json["healthy_accounts"], 1);

    // 5. Cooldown & reset-cooldown
    store
        .muse_pool()
        .mark_cooldown(list_json["accounts"][1]["id"].as_str().unwrap(), "test 429");
    assert_eq!(store.muse_pool().cooldown_count(), 1);
    let (cd_head, cd_body) = request_gateway(
        "POST",
        "/api/v1/dashboard/muse/accounts/reset-cooldown",
        b"{}",
        &store,
    );
    assert_eq!(cd_head.status, 200);
    let cd_json: serde_json::Value = serde_json::from_slice(&cd_body).unwrap();
    assert_eq!(cd_json["cooldown_accounts"], 0);

    // Malformed or blank cooldown-reset payloads must return 400 Bad Request and leave active cooldowns untouched.
    let target_cd_id = list_json["accounts"][1]["id"].as_str().unwrap();
    store.muse_pool().mark_cooldown(target_cd_id, "keep active");
    assert_eq!(store.muse_pool().cooldown_count(), 1);
    for invalid_body in [
        b"{not-valid-json".as_slice(),
        b"{\"id\":\"   \"}".as_slice(),
        b"{\"accountId\":\"acc-1\"}".as_slice(),
        b"{\"id\":null}".as_slice(),
    ] {
        let (bad_cd_head, _bad_cd_body) = request_gateway(
            "POST",
            "/api/v1/dashboard/muse/accounts/reset-cooldown",
            invalid_body,
            &store,
        );
        assert_eq!(bad_cd_head.status, 400);
        assert!(store
            .muse_pool()
            .summaries()
            .iter()
            .any(|s| s.id == target_cd_id && s.on_cooldown));
    }

    // 6. HAR import into named pool account (?account=har%20acc%201 -> percent-decoded label)
    let har = serde_json::json!({
        "log": {
            "entries": [{
                "request": {
                    "url": "https://muse.ai/api/session",
                    "headers": [{"name": "Cookie", "value": "hatch_sess=har-secret-cookie-99"}]
                },
                "response": {
                    "content": {
                        "text": r#"{"vm_id":"vm-har-99","endpoint_url":"wss://vm-har-99.metaaivm.com/","access_token":"tok-har-99"}"#
                    }
                }
            }]
        }
    });
    let default_ws_before = store.snapshot().museai_ws_url.clone();
    let default_vm_before = store.snapshot().museai_vm_id.clone();
    let (har_head, har_body) = request_gateway(
        "POST",
        "/muse-ai/v1/config/har?account=har%20acc%201",
        &serde_json::to_vec(&har).unwrap(),
        &store,
    );
    assert_eq!(har_head.status, 200);
    let har_body_str = String::from_utf8(har_body).unwrap();
    assert!(
        har_body_str.contains("\"account\":\"har acc 1\""),
        "pool-add HAR report must identify the imported account, got: {har_body_str}"
    );
    let config_section = har_body_str
        .split("\"config\":[")
        .nth(1)
        .and_then(|s| s.split("],\"kept\":").next())
        .expect("pool-add HAR report must contain config array");
    assert!(
        config_section.contains("\"key\":\"ws_url\",\"value\":\"wss://vm-har-99.metaaivm.com/\""),
        "pool-add HAR report must show the imported account's ws_url, got: {config_section}"
    );
    assert!(
        config_section.contains("\"key\":\"vm_id\",\"value\":\"vm-har-99\""),
        "pool-add HAR report must show the imported account's vm_id, got: {config_section}"
    );
    assert_eq!(store.snapshot().museai_ws_url, default_ws_before);
    assert_eq!(store.snapshot().museai_vm_id, default_vm_before);
    assert_eq!(store.muse_pool().account_count(), 3);
    assert!(store
        .muse_pool()
        .accounts()
        .iter()
        .any(|a| a.label == "har acc 1"));

    // 7. Token-only top-level account creation (no cookie)
    let tok_payload = serde_json::json!({
        "provider": "muse",
        "label": "token-only",
        "access_token": "tok-only-secret-xyz",
        "vm_id": "vm-tok-only"
    });
    let (tok_head, tok_body) = request_gateway(
        "POST",
        "/api/v1/dashboard/accounts",
        &serde_json::to_vec(&tok_payload).unwrap(),
        &store,
    );
    assert_eq!(tok_head.status, 200);
    let tok_json: serde_json::Value = serde_json::from_slice(&tok_body).unwrap();
    assert_eq!(tok_json["added_count"], 1);
    assert_eq!(tok_json["total_accounts"], 4);
    assert!(!String::from_utf8_lossy(&tok_body).contains("tok-only-secret-xyz"));
    assert!(tok_json["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["label"] == "token-only" && a["has_access_token"] == true));

    // 8. Remove account
    let (rm_head, rm_body) = request_gateway(
        "POST",
        "/api/v1/dashboard/muse/accounts/remove",
        &serde_json::to_vec(&serde_json::json!({"id": first_id})).unwrap(),
        &store,
    );
    assert_eq!(rm_head.status, 200);
    let rm_json: serde_json::Value = serde_json::from_slice(&rm_body).unwrap();
    assert_eq!(rm_json["total_accounts"], 3);

    drop(reopened);
    drop(conn);
    drop(store);
    drop(storage);
    fs::remove_dir_all(tmp_dir).unwrap();
}

#[test]
fn test_live_muse_activation_flow_config_har_and_route_dispatch() {
    let tmp_dir = std::env::temp_dir().join(format!("muse_flow_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&tmp_dir).unwrap();
    let db_path = tmp_dir.join("gateway.db");
    let cfg_path = tmp_dir.join("gateway_config.json");
    let env_path = tmp_dir.join(".env");
    fs::write(&env_path, "GW_MUSEAI_COOKIE=original-default-cookie\n").unwrap();
    let enc_key = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210".to_string();

    let storage: Arc<dyn StorageRepository> = Arc::new(
        SqliteStorage::open_with_key(
            DatabaseEngine::Sqlite(db_path.clone()),
            &tmp_dir,
            enc_key.clone(),
        )
        .unwrap(),
    );

    // Bind a loopback listener that briefly holds incoming bootstrap connections until
    // duplicate in-flight submission_key checks finish, ensuring zero external DNS/network.
    struct HoldServerGuard {
        stop: Arc<std::sync::atomic::AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for HoldServerGuard {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            if let Some(h) = self.join.take() {
                let _ = h.join();
            }
        }
    }

    let hold_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let dead_port = hold_listener.local_addr().unwrap().port();
    let local_base = format!("http://127.0.0.1:{dead_port}");
    let local_ws = format!("ws://127.0.0.1:{dead_port}/v1/noise");
    let hold_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hold_stop_srv = Arc::clone(&hold_stop);
    hold_listener.set_nonblocking(true).unwrap();
    let hold_guard = HoldServerGuard {
        stop: hold_stop,
        join: Some(std::thread::spawn(move || {
            let mut held = Vec::new();
            while !hold_stop_srv.load(std::sync::atomic::Ordering::Acquire) {
                match hold_listener.accept() {
                    Ok((sock, _)) => held.push(sock),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        })),
    };

    let mut cfg = test_config();
    cfg.museai_base_url = local_base.clone();
    cfg.museai_cookie.clear();
    cfg.museai_access_token.clear();
    cfg.museai_vm_id.clear();
    cfg.museai_ws_url.clear();
    cfg.museai_queue_workers = 2;
    cfg.museai_max_queue_depth = 64;
    let store = ConfigStore::new_with_limits_config_file_and_storage(
        cfg.clone(),
        env_path.clone(),
        cfg_path.clone(),
        256,
        32 * 1024 * 1024,
        storage.clone(),
    );

    // 1. Live runtime config update via POST /api/v1/dashboard/muse-config updates pool & queue limits.
    let upd_payload = serde_json::json!({
        "max_concurrent_per_account": 3,
        "account_cooldown_secs": 45,
        "session_cache_ttl_secs": 120,
        "queue_workers": 4,
        "max_queue_depth": 128,
        "round_robin_enabled": true,
        "rotation_strategy": "round_robin",
        "pool_wait_timeout_secs": 240
    });
    let (cfg_head, cfg_body) = request_gateway(
        "POST",
        "/api/v1/dashboard/muse-config",
        &serde_json::to_vec(&upd_payload).unwrap(),
        &store,
    );
    assert_eq!(cfg_head.status, 200);
    let cfg_json = serde_json::from_slice::<serde_json::Value>(&cfg_body).unwrap();
    assert_eq!(cfg_json["ok"], true);
    assert_eq!(cfg_json["museai"]["round_robin_enabled"], true);
    assert_eq!(cfg_json["museai"]["rotation_strategy"], "round_robin");
    assert_eq!(cfg_json["museai"]["pool_wait_timeout_secs"], 240);
    assert_eq!(store.muse_pool().max_concurrent_per_account(), 3);
    assert_eq!(store.muse_pool().session_cache_ttl_secs(), 120);
    assert!(store.muse_pool().round_robin_enabled());
    assert_eq!(
        store.muse_pool().rotation_strategy().as_str(),
        "round_robin"
    );
    assert_eq!(store.muse_pool().pool_wait_timeout_secs(), 240);
    assert_eq!(store.muse_queue().worker_count(), 4);
    assert_eq!(store.muse_queue().max_depth(), 128);

    let (pub_cfg_head, pub_cfg_body) = request_gateway("GET", "/muse-ai/v1/config", &[], &store);
    assert_eq!(pub_cfg_head.status, 200);
    let pub_cfg_json = serde_json::from_slice::<serde_json::Value>(&pub_cfg_body).unwrap();
    assert_eq!(pub_cfg_json["pool"]["round_robin_enabled"], true);
    assert_eq!(pub_cfg_json["pool"]["rotation_strategy"], "round_robin");
    assert_eq!(pub_cfg_json["pool"]["pool_wait_timeout_secs"], 240);

    // 2. Pool-add HAR import via /muse-ai/v1/config/har?account=team%20alpha preserves .env.
    let session_json = serde_json::json!({
        "vm_id": "vm-ta",
        "endpoint_url": local_ws,
        "access_token": "tok-ta"
    })
    .to_string();
    let har = serde_json::json!({
        "log": {
            "entries": [{
                "request": {
                    "url": "https://muse.ai/api/session",
                    "headers": [{"name": "Cookie", "value": "hatch_sess=team-alpha-ck"}]
                },
                "response": {
                    "content": {
                        "text": session_json
                    }
                }
            }]
        }
    });
    let (har_head, _har_body) = request_gateway(
        "POST",
        "/muse-ai/v1/config/har?account=team%20alpha",
        &serde_json::to_vec(&har).unwrap(),
        &store,
    );
    assert_eq!(har_head.status, 200);
    // Point imported account's base_url to dead loopback port before queuing background tasks.
    let (rebind_head, _) = request_gateway(
        "POST",
        "/api/v1/dashboard/accounts",
        &serde_json::to_vec(&serde_json::json!({
            "provider": "muse",
            "label": "team alpha",
            "base_url": local_base,
            "cookie": "hatch_sess=team-alpha-ck",
            "vm_id": "vm-ta",
            "ws_url": local_ws,
            "access_token": "tok-ta"
        }))
        .unwrap(),
        &store,
    );
    assert_eq!(rebind_head.status, 200);
    assert!(store
        .muse_pool()
        .accounts()
        .iter()
        .any(|a| a.label == "team alpha"));
    assert_eq!(
        fs::read_to_string(&env_path).unwrap(),
        "GW_MUSEAI_COOKIE=original-default-cookie\n",
        "pool-add HAR import must not overwrite .env default credentials"
    );

    // 3. Simulated gateway restart recovers pool accounts cleanly from encrypted SQLite.
    let restarted_storage: Arc<dyn StorageRepository> = Arc::new(
        SqliteStorage::open_with_key(DatabaseEngine::Sqlite(db_path), &tmp_dir, enc_key).unwrap(),
    );
    let restarted = ConfigStore::new_with_limits_config_file_and_storage(
        cfg,
        env_path,
        cfg_path,
        256,
        32 * 1024 * 1024,
        restarted_storage,
    );
    let alpha = restarted
        .muse_pool()
        .accounts()
        .into_iter()
        .find(|a| a.label == "team alpha")
        .expect("restarted pool must retain team alpha account");
    assert_eq!(alpha.base_url, local_base);
    assert_eq!(alpha.ws_url, local_ws);

    // 4. Async video & image submissions route cleanly through live router + bounded queue + O(1) dedup.
    let vid_key = format!("live-vid-key-{}", uuid::Uuid::new_v4());
    let vid_req = serde_json::json!({
        "prompt": "live activation video test",
        "submission_key": vid_key,
    });
    let (v1_head, v1_body) = request_gateway(
        "POST",
        "/muse-ai/v1/create-video?async=true",
        &serde_json::to_vec(&vid_req).unwrap(),
        &restarted,
    );
    assert_eq!(v1_head.status, 200);
    let v1_json: serde_json::Value = serde_json::from_slice(&v1_body).unwrap();
    assert_eq!(v1_json["status"], "submitting");
    let vid_id = v1_json["id"].as_str().unwrap().to_string();

    let (v2_head, v2_body) = request_gateway(
        "POST",
        "/muse-ai/v1/create-video?async=true",
        &serde_json::to_vec(&vid_req).unwrap(),
        &restarted,
    );
    assert_eq!(v2_head.status, 409);
    assert!(String::from_utf8_lossy(&v2_body).contains("in progress"));

    let img_key = format!("live-img-key-{}", uuid::Uuid::new_v4());
    let img_req = serde_json::json!({
        "prompt": "live activation image test",
        "submission_key": img_key,
    });
    let (i1_head, i1_body) = request_gateway(
        "POST",
        "/muse-ai/v1/create-image?async=true",
        &serde_json::to_vec(&img_req).unwrap(),
        &restarted,
    );
    assert_eq!(i1_head.status, 200);
    let i1_json: serde_json::Value = serde_json::from_slice(&i1_body).unwrap();
    assert_eq!(i1_json["status"], "submitting");
    let img_id = i1_json["id"].as_str().unwrap().to_string();

    let (i2_head, i2_body) = request_gateway(
        "POST",
        "/muse-ai/v1/create-image?async=true",
        &serde_json::to_vec(&img_req).unwrap(),
        &restarted,
    );
    assert_eq!(i2_head.status, 200);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&i2_body).unwrap()["id"],
        img_id
    );

    // Drop the held loopback listener so background jobs fail fast and finish cleanly.
    drop(hold_guard);

    // Wait until background tasks settle (failing test on timeout before deleting files).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut settled = false;
    while std::time::Instant::now() < deadline {
        let vid_done = toolcase_gateway::museai::lifecycle::load_video_job(&vid_id)
            .is_ok_and(|r| !matches!(r.status.as_str(), "submitting" | "processing"));
        let img_done = toolcase_gateway::museai::image::load_image_job(&img_id)
            .is_ok_and(|r| !matches!(r.status.as_str(), "submitting" | "processing"));
        if vid_done && img_done && restarted.muse_queue().active_workers() == 0 {
            settled = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // Assert settlement BEFORE removing job files and temp directory so running workers never race cleanup.
    assert!(
        settled,
        "background jobs or queue workers did not finish before cleanup timeout"
    );
    if let Ok(p) = toolcase_gateway::museai::lifecycle::job_file_path(&vid_id) {
        let _ = fs::remove_file(p);
    }
    if let Ok(p) = toolcase_gateway::museai::image::lifecycle::image_job_file_path(&img_id) {
        let _ = fs::remove_file(p);
    }
    drop(restarted);
    drop(store);
    drop(storage);
    fs::remove_dir_all(tmp_dir).unwrap();
}

#[test]
fn muse_accounts_update_endpoint_and_dedicated_page_work() {
    let tmp_dir = std::env::temp_dir().join(format!("gw_muse_update_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&tmp_dir).unwrap();
    let db_path = tmp_dir.join("gateway.db");
    let env_path = tmp_dir.join(".env");
    let cfg_path = tmp_dir.join("gateway_config.json");
    let storage = Arc::new(
        SqliteStorage::open(DatabaseEngine::Sqlite(db_path), &tmp_dir).expect("open sqlite"),
    );

    let mut cfg = test_config();
    cfg.ui_auth_enabled = false;
    let store = ConfigStore::new_with_limits_config_file_and_storage(
        cfg,
        env_path,
        cfg_path,
        64,
        1024 * 1024,
        storage.clone(),
    );

    // 1. Dedicated /muse-accounts page and its JS asset are served cleanly
    let (page_head, page_body) = request_gateway("GET", "/muse-accounts", &[], &store);
    assert_eq!(page_head.status, 200);
    let page_html = String::from_utf8(page_body).unwrap();
    assert!(page_html.contains("Muse Multi-Account Manager"));
    assert!(page_html.contains("/gateway-ui/muse-accounts.js"));

    let (js_head, js_body) = request_gateway("GET", "/gateway-ui/muse-accounts.js", &[], &store);
    assert_eq!(js_head.status, 200);
    assert!(String::from_utf8(js_body)
        .unwrap()
        .contains("/api/v1/dashboard/muse/accounts/update"));

    // 2. Add two Muse accounts
    let add_payload = serde_json::json!({
        "accounts": [
            { "label": "acc-alpha", "cookie": "hatch_sess=alpha-secret", "vm_id": "vm-alpha-1", "ws_url": "wss://vm-alpha-1.metaaivm.com/" },
            { "label": "acc-beta", "cookie": "hatch_sess=beta-secret", "vm_id": "vm-beta-1", "ws_url": "wss://vm-beta-1.metaaivm.com/" }
        ]
    });
    let (add_head, _) = request_gateway(
        "POST",
        "/api/v1/dashboard/muse/accounts",
        &serde_json::to_vec(&add_payload).unwrap(),
        &store,
    );
    assert_eq!(add_head.status, 200);

    let alpha_id = store
        .muse_pool()
        .accounts()
        .into_iter()
        .find(|a| a.label == "acc-alpha")
        .expect("alpha account")
        .id;

    // 3. Edit alpha account metadata while leaving secrets blank -> preserves existing cookie
    let update_payload = serde_json::json!({
        "id": alpha_id,
        "label": "acc-alpha-renamed",
        "ws_url": "wss://vm-alpha-2.metaaivm.com/",
        "vm_id": "vm-alpha-2",
        "cookie": "",
        "enabled": false
    });
    let (upd_head, upd_body) = request_gateway(
        "POST",
        "/api/v1/dashboard/muse/accounts/update",
        &serde_json::to_vec(&update_payload).unwrap(),
        &store,
    );
    assert_eq!(upd_head.status, 200);
    let upd_text = String::from_utf8(upd_body).unwrap();
    assert!(upd_text.contains("\"label\":\"acc-alpha-renamed\""));
    assert!(upd_text.contains("\"ws_url\":\"wss://vm-alpha-2.metaaivm.com/\""));
    assert!(upd_text.contains("\"vm_id\":\"vm-alpha-2\""));

    let updated = store
        .muse_pool()
        .accounts()
        .into_iter()
        .find(|a| a.id == alpha_id)
        .expect("updated alpha account");
    assert_eq!(updated.label, "acc-alpha-renamed");
    assert_eq!(updated.cookie, "hatch_sess=alpha-secret");
    assert!(!updated.enabled);

    // 4. Reject duplicate cookie collision with 409 Conflict
    let dup_payload = serde_json::json!({
        "id": alpha_id,
        "cookie": "hatch_sess=beta-secret"
    });
    let (dup_head, _) = request_gateway(
        "POST",
        "/api/v1/dashboard/muse/accounts/update",
        &serde_json::to_vec(&dup_payload).unwrap(),
        &store,
    );
    assert_eq!(dup_head.status, 409);

    // 5. Reject unknown id with 404 Not Found
    let missing_payload = serde_json::json!({ "id": "does-not-exist", "label": "nope" });
    let (missing_head, _) = request_gateway(
        "POST",
        "/api/v1/dashboard/muse/accounts/update",
        &serde_json::to_vec(&missing_payload).unwrap(),
        &store,
    );
    assert_eq!(missing_head.status, 404);

    // 6. Auth policy classifies /muse-accounts as a protected page
    let req = toolcase_gateway::http::Request {
        method: "GET".to_string(),
        path: "/muse-accounts".to_string(),
        headers: Vec::new(),
        body: Vec::new(),
    };
    assert_eq!(
        toolcase_gateway::features::auth::classify_ui_route(&req, &store, "/muse-accounts"),
        toolcase_gateway::features::auth::UiRouteKind::ProtectedPage
    );

    drop(store);
    drop(storage);
    fs::remove_dir_all(tmp_dir).unwrap();
}
