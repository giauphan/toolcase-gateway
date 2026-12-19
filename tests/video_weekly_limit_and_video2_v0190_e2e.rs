//! Integration & E2E verification for toolcase-gateway v0.19.0 + muse-ai v0.4.0 sync:
//! 1. Capability-scoped 7-day rolling video limit + country/region blocks keeping Chat/Image active.
//! 2. Durable SQLite 7-day video clip ledger (`mod_muse_ai__video_clip_ledger`) + lowest-`clips_7d` routing.
//! 3. Dashboard `/api/v1/dashboard/muse/accounts` & `/api/v1/dashboard/overview` telemetry + 4-scope reset.
//! 4. Muse Video 2 single-clip `11..=30s` planning, Post-Probe I2V Auto-Continuation (`video2_fallback.rs`),
//!    30-account (`> 16` legacy cap) failover + HTTP `412` global cooldown, `> 45 MiB` H.264 `+faststart` normalization,
//!    and CVM `ServiceFrameKind::Reset { code: 5 }` (`Muse chat reset code=5`) pooled failover & cooldown E2E.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use toolcase_gateway::config::{Config, ConfigStore};
use toolcase_gateway::museai::accounts::{
    CooldownResetScope, MuseAccount, MuseAccountPool, MuseVideoLedger, PoolCapability,
    DEFAULT_7D_FALLBACK_COOLDOWN_SECS, MIN_7D_ROLLING_COOLDOWN_SECS, ROLLING_VIDEO_WINDOW_SECS,
};
use toolcase_gateway::museai::chat::{
    classify_chat_stream_reset, classify_muse_limit_text, dispatch_across_pool_with_runner,
    is_muse_video_region_unsupported_text, is_retryable_account_error,
    should_mark_account_cooldown, ArtifactWait, MuseLimitKind,
};
use toolcase_gateway::museai::protocol::{
    decode_service_frame, encode_service_frame_reset, ServiceFrameKind,
};
use toolcase_gateway::museai::video::{
    build_video_prompt, create_video_with_completion, ensure_video_aspect_ratio,
    parse_multi_scene_plan, probe_video_duration_secs, video_media_path,
    TELEGRAM_SAFE_VIDEO_MAX_BYTES,
};
use toolcase_gateway::routes::route_request;
use toolcase_gateway::storage::{DatabaseEngine, SqliteStorage, StorageRepository};

static GW_STATE_ENV_LOCK: Mutex<()> = Mutex::new(());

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

fn write_synthetic_mp4(dest: &Path, color: &str, duration_secs: &str) {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).expect("mkdir parent");
    }
    let v_src = format!("color=c={color}:s=720x1280:d={duration_secs}:r=24");
    let a_src = format!("sine=frequency=440:duration={duration_secs}");
    let status = Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &v_src,
            "-f",
            "lavfi",
            "-i",
            &a_src,
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(dest)
        .status()
        .expect("spawn ffmpeg");
    assert!(status.success(), "ffmpeg synthetic mp4 must succeed");
}

fn append_iso_bmff_free_box(mp4_path: &Path, box_size_bytes: u32) {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(mp4_path)
        .expect("open mp4");
    let orig_len = file.seek(SeekFrom::End(0)).expect("seek end");
    file.write_all(&box_size_bytes.to_be_bytes())
        .expect("write box size");
    file.write_all(b"free").expect("write free fourcc");
    file.set_len(orig_len + u64::from(box_size_bytes))
        .expect("extend free box");
    file.flush().expect("flush");
}

fn top_level_mp4_atoms(mp4_path: &Path) -> Vec<String> {
    let mut file = fs::File::open(mp4_path).expect("open mp4");
    let total_len = file.metadata().expect("metadata").len();
    let mut pos = 0_u64;
    let mut atoms = Vec::new();
    while pos + 8 <= total_len {
        file.seek(SeekFrom::Start(pos)).expect("seek");
        let mut hdr = [0_u8; 8];
        file.read_exact(&mut hdr).expect("read hdr");
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let fourcc = String::from_utf8_lossy(&hdr[4..8]).to_string();
        let box_len = if size32 == 1 {
            let mut ext = [0_u8; 8];
            file.read_exact(&mut ext).expect("read ext");
            u64::from_be_bytes(ext)
        } else if size32 == 0 {
            total_len - pos
        } else {
            u64::from(size32)
        };
        atoms.push(fourcc);
        if box_len < 8 {
            break;
        }
        pos = pos.saturating_add(box_len);
    }
    atoms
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
    assert!((MIN_7D_ROLLING_COOLDOWN_SECS..=ROLLING_VIDEO_WINDOW_SECS).contains(&cd_secs));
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
fn dashboard_muse_accounts_and_overview_expose_7d_video_telemetry_and_all_reset_scopes() {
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
            sample_account("acc-2", "MuseVN-Region"),
            sample_account("acc-3", "Muse HTTP-412")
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
    store
        .muse_pool()
        .mark_cooldown_for("acc-3", 10_800, "Muse chat returned HTTP 412");

    let (st_list, list_body) = send_http("GET", "/api/v1/dashboard/muse/accounts", b"", &store);
    assert_eq!(st_list, 200);
    let snap: serde_json::Value = serde_json::from_slice(&list_body).unwrap();
    assert_eq!(snap["total_accounts"], 3);
    assert_eq!(snap["healthy_accounts"], 2);
    assert_eq!(snap["cooldown_accounts"], 1);
    assert_eq!(snap["video_eligible_accounts"], 0);
    assert_eq!(snap["video_cooldown_accounts"], 1);
    assert_eq!(snap["video_region_blocked_accounts"], 1);

    let (st_ov, ov_body) = send_http("GET", "/api/v1/dashboard/overview", b"", &store);
    assert_eq!(st_ov, 200);
    let ov: serde_json::Value = serde_json::from_slice(&ov_body).unwrap();
    assert_eq!(ov["providers"]["museai"]["video_eligible_accounts"], 0);
    assert_eq!(ov["providers"]["museai"]["video_cooldown_accounts"], 1);
    assert_eq!(
        ov["providers"]["museai"]["video_region_blocked_accounts"],
        1
    );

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
    let snap_vid: serde_json::Value = serde_json::from_slice(&reset_vid_body).unwrap();
    assert_eq!(snap_vid["video_eligible_accounts"], 1);
    assert_eq!(snap_vid["video_cooldown_accounts"], 0);
    assert_eq!(snap_vid["video_region_blocked_accounts"], 1);
    assert_eq!(snap_vid["cooldown_accounts"], 1);

    let (st_reset_reg, reset_reg_body) = send_http(
        "POST",
        "/api/v1/dashboard/muse/accounts/reset-cooldown",
        br#"{"id":"acc-2","scope":"region"}"#,
        &store,
    );
    assert_eq!(st_reset_reg, 200);
    let snap_reg: serde_json::Value = serde_json::from_slice(&reset_reg_body).unwrap();
    assert_eq!(snap_reg["video_eligible_accounts"], 2);
    assert_eq!(snap_reg["video_region_blocked_accounts"], 0);
    assert_eq!(snap_reg["cooldown_accounts"], 1);

    let (st_reset_glb, reset_glb_body) = send_http(
        "POST",
        "/api/v1/dashboard/muse/accounts/reset-cooldown",
        br#"{"scope":"global"}"#,
        &store,
    );
    assert_eq!(st_reset_glb, 200);
    let snap_glb: serde_json::Value = serde_json::from_slice(&reset_glb_body).unwrap();
    assert_eq!(snap_glb["video_eligible_accounts"], 3);
    assert_eq!(snap_glb["cooldown_accounts"], 0);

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
    assert!(html.contains("id=\"btn-reset-video\""));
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

#[test]
fn muse_video_2_post_probe_i2v_auto_continuation_stitches_short_single_clip() {
    let _env_guard = GW_STATE_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let state_dir = std::env::temp_dir().join(format!("tg_v0190_v2fb_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&state_dir).unwrap();
    std::env::set_var("GW_STATE_DIR", &state_dir);

    let job_id = format!("vid-tg-v2fb-{}", uuid::Uuid::new_v4());
    let req_body = serde_json::to_vec(&serde_json::json!({
        "id": job_id,
        "model": "muse-video",
        "aspect_ratio": "9:16",
        "duration": 20,
        "prompt": "Lantern boat drifting across Hoi An river at dusk"
    }))
    .unwrap();

    let turns = Arc::new(AtomicUsize::new(0));
    let turns_cl = Arc::clone(&turns);
    let result =
        create_video_with_completion(&req_body, &Config::default(), move |bytes, _cfg, _wait| {
            let turn = turns_cl.fetch_add(1, Ordering::SeqCst);
            let parsed: serde_json::Value = serde_json::from_slice(bytes).unwrap();
            let target_job = parsed["job_id"].as_str().unwrap();
            let clip_dest = video_media_path(target_job);
            if turn == 0 {
                write_synthetic_mp4(&clip_dest, "midnightblue", "2");
            } else {
                assert!(
                    parsed.get("attachment_items").is_some(),
                    "continuation turn {turn} must carry extracted last-frame I2V attachment"
                );
                write_synthetic_mp4(&clip_dest, "darkslategray", "2");
            }
            Ok(serde_json::json!({
                "choices": [{
                    "message": {
                        "content": format!("sandbox:///workspace/{target_job}.mp4")
                    }
                }]
            })
            .to_string())
        })
        .expect("20s single-clip returning 2s must auto-continue via I2V and stitch");

    assert_eq!(result["status"], "completed");
    assert_eq!(turns.load(Ordering::SeqCst), 3);
    let final_path = video_media_path(&job_id);
    let stitched_dur = probe_video_duration_secs(&final_path).expect("probe stitched fallback mp4");
    assert!(
        stitched_dur >= 5.5,
        "stitched output must combine all 3 parts (~6s), got {stitched_dur}"
    );
    assert!(
        !final_path
            .with_file_name(format!("{job_id}-part1.mp4"))
            .exists(),
        "temporary -part1.mp4 must be cleaned up after stitching"
    );

    fs::remove_dir_all(state_dir).ok();
}

#[test]
fn oversized_45mib_mp4_normalizes_to_telegram_safe_h264_faststart() {
    let dir = std::env::temp_dir().join(format!("tg_v0190_45mib_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();

    let small_mp4 = dir.join("compliant_15s.mp4");
    write_synthetic_mp4(&small_mp4, "forestgreen", "2");
    let small_before = fs::metadata(&small_mp4).unwrap().len();
    assert!(small_before < TELEGRAM_SAFE_VIDEO_MAX_BYTES);
    ensure_video_aspect_ratio(&small_mp4, "9:16").expect("small mp4 fast-path");
    assert_eq!(fs::metadata(&small_mp4).unwrap().len(), small_before);

    let large_mp4 = dir.join("oversized_30s.mp4");
    write_synthetic_mp4(&large_mp4, "darkslateblue", "2");
    append_iso_bmff_free_box(&large_mp4, 46 * 1024 * 1024);
    assert!(fs::metadata(&large_mp4).unwrap().len() > TELEGRAM_SAFE_VIDEO_MAX_BYTES);

    ensure_video_aspect_ratio(&large_mp4, "9:16").expect("normalize >45 MiB mp4");
    let after_len = fs::metadata(&large_mp4).unwrap().len();
    assert!(after_len <= TELEGRAM_SAFE_VIDEO_MAX_BYTES);
    assert!(
        after_len < 2 * 1024 * 1024,
        "normalized MP4 must shrink safely under 45 MiB, got {after_len}"
    );
    let dur = probe_video_duration_secs(&large_mp4).expect("probe normalized mp4");
    assert!(
        dur >= 1.8,
        "normalized duration must remain intact, got {dur}"
    );

    let atoms = top_level_mp4_atoms(&large_mp4);
    let moov_idx = atoms.iter().position(|a| a == "moov").expect("moov atom");
    let mdat_idx = atoms.iter().position(|a| a == "mdat").expect("mdat atom");
    assert!(
        moov_idx < mdat_idx,
        "+faststart must place moov ahead of mdat, got {atoms:?}"
    );

    fs::remove_dir_all(dir).ok();
}

#[test]
fn thirty_account_pool_failover_reaches_past_16_cap_and_enforces_cooldown_clamps() {
    let accounts: Vec<MuseAccount> = (1..=30)
        .map(|i| sample_account(&format!("acc-{i:02}"), &format!("Pool {i:02}")))
        .collect();
    let pool = MuseAccountPool::new(accounts, 2, 120, 300);

    for i in 1..=18 {
        pool.mark_video_7d_limit_reached(&format!("acc-{i:02}"), "weekly video generation limit");
    }
    for i in 19..=20 {
        pool.mark_video_region_blocked(
            &format!("acc-{i:02}"),
            "not available for the country/region",
        );
    }
    pool.mark_cooldown_for("acc-21", 10_800, "Muse chat returned HTTP 412");

    for i in 22..=29 {
        let id = format!("acc-{i:02}");
        for c in 1..=5 {
            pool.record_video_clip_generated(&id, &format!("job-{c}"), 1, 10);
        }
    }
    pool.record_video_clip_generated("acc-30", "job-low", 1, 15);

    assert_eq!(pool.healthy_account_count(), 29);
    assert_eq!(pool.cooldown_count(), 1);
    assert_eq!(pool.video_cooldown_count(), 18);
    assert_eq!(pool.video_region_blocked_count(), 2);
    assert_eq!(pool.video_eligible_account_count(), 9);
    assert_eq!(
        pool.mark_video_7d_limit_reached("acc-01", "weekly video generation limit"),
        DEFAULT_7D_FALLBACK_COOLDOWN_SECS
    );

    let picked = pool
        .acquire_with_wait_for_capability(&[], None, PoolCapability::Video, Duration::from_secs(1))
        .expect("must reach acc-30 past old 16-account ceiling");
    assert_eq!(picked.account_id(), "acc-30");
    drop(picked);

    assert!(pool
        .acquire_specific_account_for_capability("acc-01", PoolCapability::Chat)
        .is_some());
    assert!(pool
        .acquire_specific_account_for_capability("acc-19", PoolCapability::Image)
        .is_some());
    assert!(pool
        .acquire_specific_account_for_capability("acc-21", PoolCapability::Chat)
        .is_none());
}

#[test]
fn muse_chat_reset_code_5_and_cvm_stream_resets_fail_over_across_pool_e2e() {
    let _env_guard = GW_STATE_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("tg_reset_c5_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    std::env::set_var("GW_STATE_DIR", &dir);

    let raw_reset = encode_service_frame_reset(2, 5, "");
    let decoded = decode_service_frame(&raw_reset).expect("decode ServiceFrameKind::Reset");
    assert_eq!(decoded.stream_id, 2);
    let reset_err = match decoded.kind {
        ServiceFrameKind::Reset { code, reason } => classify_chat_stream_reset(code, &reason),
        other => panic!("expected Reset frame, got {other:?}"),
    };
    assert_eq!(reset_err.kind(), io::ErrorKind::ConnectionReset);
    assert_eq!(reset_err.to_string(), "Muse chat reset code=5");
    assert!(is_retryable_account_error(&reset_err));
    assert!(should_mark_account_cooldown(&reset_err));

    let ledger =
        Arc::new(MuseVideoLedger::open(dir.join("reset_e2e.db"), "mod_muse_ai__").expect("ledger"));
    let pool = Arc::new(MuseAccountPool::new(
        (1..=6)
            .map(|i| sample_account(&format!("acc-{i}"), &format!("Pool {i}")))
            .collect(),
        2,
        120,
        300,
    ));
    pool.attach_ledger(Arc::clone(&ledger));

    let job_id = format!("video-msj-reset5-{}", uuid::Uuid::new_v4());
    let req_body = serde_json::to_vec(&serde_json::json!({
        "id": job_id,
        "submission_key": "msj_2e407532a8e8",
        "model": "muse-video",
        "aspect_ratio": "16:9",
        "duration": 10,
        "prompt": "Cinematic drone shot of a futuristic neon cyberpunk street in Tokyo at night"
    }))
    .unwrap();

    let visited = Arc::new(Mutex::new(Vec::<String>::new()));
    let visited_cl = Arc::clone(&visited);
    let pool_cl = Arc::clone(&pool);

    let result =
        create_video_with_completion(&req_body, &Config::default(), move |bytes, _cfg, wait| {
            let parsed: serde_json::Value = serde_json::from_slice(bytes).unwrap();
            let jid = parsed["job_id"].as_str().unwrap().to_string();
            let visited_inner = Arc::clone(&visited_cl);
            dispatch_across_pool_with_runner(&pool_cl, bytes, Some(&jid), wait, |lease| {
                let id = lease.account_id().to_string();
                visited_inner.lock().unwrap().push(id.clone());
                match id.as_str() {
                    "acc-1" => Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "Muse WebSocket authentication failed (HTTP 403): cookie or session token expired",
                    )),
                    "acc-2" => Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Muse video generation completed without a supported public HTTPS artifact",
                    )),
                    "acc-3" => Err(classify_chat_stream_reset(5, "")),
                    "acc-4" => Err(io::Error::other("Muse chat reset code=5")),
                    "acc-5" => Err(classify_chat_stream_reset(
                        5,
                        "You’ve reached your weekly video generation limit. Upgrade now to create more videos.",
                    )),
                    "acc-6" => {
                        write_synthetic_mp4(&video_media_path(&jid), "midnightblue", "2");
                        Ok(serde_json::json!({
                            "choices": [{
                                "message": { "content": format!("sandbox:///workspace/{jid}.mp4") }
                            }]
                        })
                        .to_string())
                    }
                    other => panic!("unexpected account {other}"),
                }
            })
        })
        .expect("Muse chat reset code=5 must fail over across pooled accounts and complete");

    assert_eq!(result["status"], "completed");
    assert_eq!(visited.lock().unwrap().len(), 6);
    assert_eq!(pool.cooldown_count(), 3);
    assert_eq!(pool.video_cooldown_count(), 2);
    assert_eq!(pool.video_eligible_account_count(), 1);

    let summaries = pool.summaries();
    let winner = summaries.iter().find(|s| s.id == "acc-6").unwrap();
    assert_eq!(winner.clips_7d, 1);
    assert_eq!(winner.seconds_7d, 10);
    assert!(pool
        .acquire_specific_account_for_capability("acc-5", PoolCapability::Chat)
        .is_some());

    fs::remove_dir_all(dir).ok();
}
