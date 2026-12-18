//! Integration & E2E verification for toolcase-gateway v0.19.0 + muse-ai v0.4.0 sync:
//! 1. Capability-scoped 7-day rolling video limit + country/region blocks keeping Chat/Image active.
//! 2. Durable SQLite 7-day video clip ledger (`mod_muse_ai__video_clip_ledger`) + lowest-`clips_7d` routing.
//! 3. Dashboard `/api/v1/dashboard/muse/accounts` telemetry, scoped cooldown reset, and `/muse-accounts` UI.
//! 4. Muse Video 2 single-clip `11..=30s` planning & verbatim Dec 2026 limit classification.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use toolcase_gateway::config::{Config, ConfigStore};
use toolcase_gateway::museai::accounts::{
    CooldownResetScope, MuseAccount, MuseAccountPool, MuseVideoLedger, PoolCapability,
    ROLLING_VIDEO_WINDOW_SECS,
};
use toolcase_gateway::museai::chat::{
    classify_muse_limit_text, is_muse_video_region_unsupported_text, ArtifactWait, MuseLimitKind,
};
use toolcase_gateway::museai::video::{build_video_prompt, parse_multi_scene_plan};
use toolcase_gateway::routes::route_request;
use toolcase_gateway::storage::{DatabaseEngine, SqliteStorage, StorageRepository};

fn send_http(method: &str, path: &str, body: &[u8], store: &ConfigStore) -> (u16, Vec<u8>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let store_clone = store.clone();
    let handle = std::thread::spawn(move || {
        let (server_stream, _) = listener.accept().expect("accept");
        let _ = route_request(server_stream, &store_clone);
    });

    let mut client = TcpStream::connect(addr).expect("connect");
    write!(
        client,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .expect("write head");
    if !body.is_empty() {
        client.write_all(body).expect("write body");
    }
    client.flush().expect("flush");

    let mut raw = Vec::new();
    client.read_to_end(&mut raw).expect("read response");
    let _ = handle.join();

    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("http header sep");
    let head = String::from_utf8_lossy(&raw[..sep]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .expect("status code");
    (status, raw[sep + 4..].to_vec())
}

fn sample_account(id: &str, label: &str) -> MuseAccount {
    MuseAccount {
        id: id.to_string(),
        label: label.to_string(),
        base_url: "https://muse.ai".to_string(),
        cookie: format!("hatch_sess={id}-cookie"),
        ws_url: format!("wss://{id}.metaaivm.com/"),
        vm_id: format!("vm-{id}"),
        access_token: format!("tok-{id}"),
        notary_token: String::new(),
        proxy_url: None,
        enabled: true,
    }
}

#[test]
fn capability_scoped_7d_ledger_persists_across_reopen_and_routes_lowest_clips_7d() {
    let tmp = std::env::temp_dir().join(format!("tg_v0190_ledger_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&tmp).expect("mkdir");
    let db_path = tmp.join("gateway.db");

    let ledger = Arc::new(MuseVideoLedger::open(db_path.clone(), "mod_muse_ai__").expect("ledger"));
    let now_epoch: u64 = 1_797_600_000;
    ledger
        .record_clip("acc-a", "job-1", 1, 30, now_epoch - 7_200)
        .expect("clip a1");
    ledger
        .record_clip("acc-a", "job-2", 1, 15, now_epoch - 3_600)
        .expect("clip a2");
    ledger
        .record_clip("acc-a", "job-3", 1, 10, now_epoch - 1_800)
        .expect("clip a3");
    ledger
        .record_clip("acc-b", "job-4", 1, 30, now_epoch - 1_200)
        .expect("clip b1");

    let pool = MuseAccountPool::new(
        vec![
            sample_account("acc-a", "Alpha"),
            sample_account("acc-b", "Beta"),
            sample_account("acc-c", "Gamma"),
        ],
        2,
        120,
        300,
    );
    pool.attach_ledger(ledger.clone());

    let cd_secs = pool.mark_video_7d_limit_reached(
        "acc-a",
        "Your video limit for the last 7 days has been reached. Please try again later.",
    );
    assert!((6 * 3600..=ROLLING_VIDEO_WINDOW_SECS).contains(&cd_secs));
    pool.mark_video_region_blocked(
        "acc-b",
        "video generation is not available for the country/region this account is in",
    );

    assert_eq!(pool.healthy_account_count(), 3);
    assert_eq!(pool.video_eligible_account_count(), 1);
    assert_eq!(pool.video_cooldown_count(), 1);
    assert_eq!(pool.video_region_blocked_count(), 1);

    let vid_lease = pool
        .acquire_next_account_for_capability(&[], PoolCapability::Video)
        .expect("video lease");
    assert_eq!(vid_lease.account_id(), "acc-c");
    drop(vid_lease);

    assert!(pool
        .acquire_specific_account_for_capability("acc-a", PoolCapability::Chat)
        .is_some());
    assert!(pool
        .acquire_specific_account_for_capability("acc-b", PoolCapability::Image)
        .is_some());

    let reopened_ledger =
        Arc::new(MuseVideoLedger::open(db_path, "mod_muse_ai__").expect("reopen ledger"));
    let reopened_pool = MuseAccountPool::new(
        vec![
            sample_account("acc-a", "Alpha"),
            sample_account("acc-b", "Beta"),
            sample_account("acc-c", "Gamma"),
        ],
        2,
        120,
        300,
    );
    reopened_pool.attach_ledger(reopened_ledger);
    assert_eq!(reopened_pool.healthy_account_count(), 3);
    assert_eq!(reopened_pool.video_eligible_account_count(), 1);
    assert_eq!(reopened_pool.video_region_blocked_count(), 1);

    reopened_pool.clear_cooldown_scoped(Some("acc-a"), CooldownResetScope::Video);
    assert_eq!(reopened_pool.video_eligible_account_count(), 2);
    assert_eq!(reopened_pool.video_region_blocked_count(), 1);

    fs::remove_dir_all(tmp).ok();
}

#[test]
fn dashboard_muse_accounts_exposes_7d_video_telemetry_and_scoped_cooldown_reset() {
    let tmp = std::env::temp_dir().join(format!("tg_v0190_dash_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&tmp).expect("mkdir");
    let db_path = tmp.join("gateway.db");
    let env_path = tmp.join(".env");
    let cfg_path = tmp.join("gateway_config.json");
    let storage: Arc<dyn StorageRepository> =
        Arc::new(SqliteStorage::open(DatabaseEngine::Sqlite(db_path), &tmp).expect("sqlite"));

    let cfg = Config {
        ui_auth_enabled: false,
        ..Default::default()
    };
    let store = ConfigStore::new_with_limits_config_file_and_storage(
        cfg, env_path, cfg_path, 64, 4_194_304, storage,
    );

    let upsert = serde_json::json!({
        "accounts": [
            sample_account("acc-1", "Muse US-1"),
            sample_account("acc-2", "MuseVN-Region")
        ]
    });
    let (st_add, _) = send_http(
        "POST",
        "/api/v1/dashboard/muse/accounts",
        &serde_json::to_vec(&upsert).unwrap(),
        &store,
    );
    assert_eq!(st_add, 200);

    store
        .muse_pool()
        .record_video_clip_generated("acc-1", "video-30s-1", 1, 30);
    store.muse_pool().mark_video_7d_limit_reached(
        "acc-1",
        "You’ve reached your weekly video generation limit. Upgrade now to create more videos.",
    );
    store.muse_pool().mark_video_region_blocked(
        "acc-2",
        "video generation is not available for the country/region this account is in",
    );

    let (st_list, list_body) = send_http("GET", "/api/v1/dashboard/muse/accounts", b"", &store);
    assert_eq!(st_list, 200);
    let snap: serde_json::Value = serde_json::from_slice(&list_body).unwrap();
    assert_eq!(snap["total_accounts"], 2);
    assert_eq!(snap["healthy_accounts"], 2);
    assert_eq!(snap["video_eligible_accounts"], 0);
    assert_eq!(snap["video_cooldown_accounts"], 1);
    assert_eq!(snap["video_region_blocked_accounts"], 1);

    let acc1 = snap["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "acc-1")
        .expect("acc-1 summary");
    assert_eq!(acc1["clips_7d"], 1);
    assert_eq!(acc1["seconds_7d"], 30);
    assert_eq!(acc1["on_video_cooldown"], true);
    assert_eq!(acc1["on_cooldown"], false);

    let (st_reset_vid, reset_vid_body) = send_http(
        "POST",
        "/api/v1/dashboard/muse/accounts/reset-cooldown",
        br#"{"scope":"video"}"#,
        &store,
    );
    assert_eq!(st_reset_vid, 200);
    let snap_after: serde_json::Value = serde_json::from_slice(&reset_vid_body).unwrap();
    assert_eq!(snap_after["video_eligible_accounts"], 1);
    assert_eq!(snap_after["video_cooldown_accounts"], 0);
    assert_eq!(snap_after["video_region_blocked_accounts"], 1);

    let (st_bad_scope, _) = send_http(
        "POST",
        "/api/v1/dashboard/muse/accounts/reset-cooldown",
        br#"{"scope":"bogus_scope"}"#,
        &store,
    );
    assert_eq!(st_bad_scope, 400);

    let (st_html, html_bytes) = send_http("GET", "/muse-accounts", b"", &store);
    assert_eq!(st_html, 200);
    let html = String::from_utf8_lossy(&html_bytes);
    assert!(html.contains("id=\"kpi-video-ready\""));
    assert!(html.contains("7d Video Quota"));
    assert!(!html.contains("style=\""));

    fs::remove_dir_all(tmp).ok();
}

#[test]
fn muse_video_2_single_clip_30s_planning_and_limit_classifiers_match_empirical_contract() {
    let p10 = build_video_prompt("muse-video", "sunset waves", "16:9", 10);
    assert!(p10.starts_with("Create a video with horizontal widescreen aspect ratio 16:9"));
    let p30 = build_video_prompt("muse-video-2", "sunset waves", "9:16", 30);
    assert!(p30.starts_with("Create a 30-second video with vertical portrait aspect ratio 9:16"));

    let body_30 = serde_json::json!({"prompt": "cinematic neon rain", "duration": 30});
    assert!(
        parse_multi_scene_plan(&body_30, "cinematic neon rain", 30, &[])
            .expect("30s plan")
            .is_none()
    );
    let body_60 = serde_json::json!({"prompt": "cinematic neon rain", "duration": 60});
    let plan_60 = parse_multi_scene_plan(&body_60, "cinematic neon rain", 60, &[])
        .expect("60s plan")
        .expect("must expand 60s");
    assert_eq!(plan_60.scenes.len(), 6);

    assert_eq!(
        classify_muse_limit_text(
            "You’ve reached your weekly video generation limit. Upgrade now to create more videos.",
            ArtifactWait::Video
        ),
        Some(MuseLimitKind::VideoRolling7DayCap)
    );
    assert_eq!(
        classify_muse_limit_text(
            "Your video limit for the last 7 days has been reached. Please try again later.",
            ArtifactWait::Video
        ),
        Some(MuseLimitKind::VideoRolling7DayCap)
    );
    assert_eq!(
        classify_muse_limit_text(
            "Muse chat returned HTTP 412 (account token quota exhausted)",
            ArtifactWait::Video
        ),
        Some(MuseLimitKind::GlobalTokenOrRateLimit)
    );
    assert!(is_muse_video_region_unsupported_text(
        "video generation is not available for the country/region this account is in"
    ));
    assert!(is_muse_video_region_unsupported_text(
        "当前帐号所在地区不支持视频生成"
    ));
}
