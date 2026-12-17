//! E2E tests for `toolcase-gateway v0.18.0`:
//! 1. Built-in `/muse-ai/v1/skills`, `/muse-ai/v1/accounts/{id}/bootstrap-skills`, and
//!    `/muse-ai/v1/memories[/{key}]` HTTP endpoints + `/mcp/muse` MCP tools (`list_video_skills`,
//!    `recall_video_memory`, `save_video_memory`).
//! 2. Multi-account 3-scene quota failover continuity E2E verifying cross-account Character Bible,
//!    Style Grade, Monotonic Prop State, and I2V Motion Delta compilation.

mod ui_auth_support;

use serde_json::{json, Value};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use toolcase_gateway::config::{Config, ConfigStore};
use toolcase_gateway::features::mcp::builtin_mcp::{
    call_builtin_module_tool, list_builtin_module_tools,
};
use toolcase_gateway::museai::accounts::{MuseAccount, MuseAccountPool, RotationStrategy};
use toolcase_gateway::museai::video::{
    execute_multi_scene_with_stitcher, parse_and_validate_video_request, save_video_media,
    VideoStitcherPort,
};
use toolcase_gateway::museai::{
    ensure_account_skills_bootstrapped, list_bootstrapped_accounts, recall_video_memory,
    record_thread_last_leased_account, BUILTIN_SKILL_PACK_VERSION,
};
use toolcase_gateway::storage::{DatabaseEngine, SqliteStorage, StorageRepository};
use ui_auth_support::{send_request, TempDirGuard};

static GW_SKILL_MEM_LOCK: Mutex<()> = Mutex::new(());

struct GatewayStubStitcher;

impl VideoStitcherPort for GatewayStubStitcher {
    fn extract_last_frame_png(&self, clip_path: &Path) -> io::Result<Vec<u8>> {
        if !clip_path.exists() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "clip missing"));
        }
        Ok(b"\x89PNG\r\n\x1a\ngw_last_frame".to_vec())
    }

    fn stitch_clips(
        &self,
        clip_paths: &[PathBuf],
        output_path: &Path,
        _target_aspect_ratio: Option<&str>,
    ) -> io::Result<()> {
        if let Some(parent) = output_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = b"\x00\x00\x00\x18ftypisom".to_vec();
        for p in clip_paths {
            out.extend_from_slice(&std::fs::read(p)?);
        }
        std::fs::write(output_path, out)
    }

    fn probe_duration_secs(&self, _video_path: &Path) -> Option<f64> {
        Some(30.0)
    }
}

#[test]
fn builtin_muse_skill_bootstrap_video_memory_http_mcp_and_failover_e2e() {
    let _g = GW_SKILL_MEM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let temp = TempDirGuard::new("gw_muse_skill_mem_v0180");
    let state_dir = temp.path.clone();
    std::env::set_var("GW_STATE_DIR", &state_dir);
    std::env::remove_var("MODULE_DATA_DIR");
    std::env::remove_var("MUSE_AI_BASE_DIR");
    std::env::remove_var("GW_MODULE_DB_PATH");

    let storage: Arc<dyn StorageRepository> = Arc::new(
        SqliteStorage::open(
            DatabaseEngine::Sqlite(state_dir.join("gateway.db")),
            &state_dir,
        )
        .expect("open gateway sqlite"),
    );
    let store = ConfigStore::new_with_limits_config_file_and_storage(
        Config::default(),
        state_dir.join(".env"),
        state_dir.join("gateway_config.json"),
        256,
        64 * 1024 * 1024,
        storage,
    );

    // 1. GET & POST /muse-ai/v1/skills + POST /muse-ai/v1/accounts/gw-acc-1/bootstrap-skills
    let (sk_head, sk_body) = send_request("GET", "/muse-ai/v1/skills", &[], b"", &store);
    assert_eq!(sk_head.status, 200);
    let sk_json: Value = serde_json::from_slice(&sk_body).expect("skills json");
    assert_eq!(sk_json["pack_version"], BUILTIN_SKILL_PACK_VERSION);
    assert!(sk_json["count"].as_u64().unwrap_or(0) >= 3);

    let custom_payload = serde_json::to_vec(&json!({
        "id": "gw-noir-grade",
        "name": "Gateway Noir Grade",
        "description": "High-contrast neon rain reflections",
        "content": "# Rules\nKeep wet asphalt specular reflections consistent."
    }))
    .expect("custom skill payload");
    let (up_head, _) = send_request(
        "POST",
        "/muse-ai/v1/skills",
        &[("Content-Type", "application/json")],
        &custom_payload,
        &store,
    );
    assert_eq!(up_head.status, 200);

    let (boot_head, boot_body) = send_request(
        "POST",
        "/muse-ai/v1/accounts/gw-acc-1/bootstrap-skills",
        &[("Content-Type", "application/json")],
        br#"{"vm_id":"vm-gw-01"}"#,
        &store,
    );
    assert_eq!(boot_head.status, 200);
    let boot_json: Value = serde_json::from_slice(&boot_body).expect("boot json");
    assert_eq!(boot_json["account"]["last_vm_id"], "vm-gw-01");

    // 2. Built-in /mcp/muse tool registry & execution
    let muse_tools = list_builtin_module_tools("muse");
    let tool_names: Vec<&str> = muse_tools.iter().map(|t| t.name.as_str()).collect();
    assert!(tool_names.contains(&"list_video_skills"));
    assert!(tool_names.contains(&"recall_video_memory"));
    assert!(tool_names.contains(&"save_video_memory"));

    call_builtin_module_tool(
        "muse",
        "save_video_memory",
        &json!({
            "memory_key": "series:gw-fox",
            "character_bible": "Red fox with woven satchel",
            "style_grade": "35mm Pixar warm twilight"
        }),
        &store,
    )
    .expect("mcp save_video_memory");

    let (mem_head, mem_body) = send_request(
        "GET",
        "/muse-ai/v1/memories/series:gw-fox",
        &[],
        b"",
        &store,
    );
    assert_eq!(mem_head.status, 200);
    let mem_json: Value = serde_json::from_slice(&mem_body).expect("mem json");
    assert_eq!(
        mem_json["memory"]["character_bible"],
        "Red fox with woven satchel"
    );

    // 3. Multi-account 3-scene quota failover continuity E2E
    let pool = Arc::new(MuseAccountPool::new(
        vec![
            MuseAccount {
                id: "gw-prim".into(),
                label: "GW Primary".into(),
                base_url: "https://muse.ai".into(),
                cookie: "hatch_sess=gw1".into(),
                ws_url: String::new(),
                vm_id: "vm-gw-p1".into(),
                access_token: String::new(),
                notary_token: String::new(),
                proxy_url: None,
                enabled: true,
            },
            MuseAccount {
                id: "gw-back".into(),
                label: "GW Backup".into(),
                base_url: "https://muse.ai".into(),
                cookie: "hatch_sess=gw2".into(),
                ws_url: String::new(),
                vm_id: "vm-gw-b2".into(),
                access_token: String::new(),
                notary_token: String::new(),
                proxy_url: None,
                enabled: true,
            },
        ],
        2,
        120,
        300,
    ));
    pool.update_routing_policy(false, RotationStrategy::LeastLoadedRoundRobin, 5);

    let req_bytes = serde_json::to_vec(&json!({
        "id": "video-gw-failover-0180",
        "memory_key": "series:gw-fox",
        "aspect_ratio": "9:16",
        "prompt": "Scene 1 (10s): Fox climbs misty ridge carrying heavy stones.\nScene 2 (10s): Tortoise points toward glowing valley lantern.\nScene 3 (10s): Fox sets stones down and runs into golden meadow."
    }))
    .expect("req bytes");
    let mut parsed_req = parse_and_validate_video_request(&req_bytes).expect("parse req");
    let plan = parsed_req.multi_scene.take().expect("3-scene plan");

    let recorded: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_cl = Arc::clone(&recorded);
    let pool_cl = Arc::clone(&pool);

    let out = execute_multi_scene_with_stitcher(
        parsed_req,
        plan,
        &Config::default(),
        &GatewayStubStitcher,
        move |clip_bytes, _cfg, _wait| {
            let val: Value = serde_json::from_slice(clip_bytes).expect("clip json");
            let cid = val["job_id"].as_str().unwrap_or("").to_string();
            let ptxt = val["messages"][0]["content"]
                .as_str()
                .unwrap_or("")
                .to_string();

            let mut excl: Vec<&str> = Vec::new();
            loop {
                let lease = pool_cl
                    .acquire_with_wait(&excl, None, std::time::Duration::from_secs(2))
                    .expect("acquire");
                let aid = lease.account_id().to_string();
                let _ = ensure_account_skills_bootstrapped(&aid, &lease.account().vm_id);
                record_thread_last_leased_account(Some(&aid));
                if cid.ends_with("-s2") && aid == "gw-prim" {
                    drop(lease);
                    pool_cl.mark_cooldown_for("gw-prim", 10_800, "24-hour quota reached");
                    excl.push("gw-prim");
                    continue;
                }
                recorded_cl.lock().unwrap().push((aid.clone(), ptxt));
                save_video_media(&cid, b"\x00\x00\x00\x18ftypmp42gwclip").expect("save clip");
                let u = format!(
                    "https://57004190-bb16-4e36-8c1f-695a4de1d5e1.metaaivm.com/fs/raw/workspace/your_files/{cid}.mp4"
                );
                return Ok(json!({
                    "id": format!("c-{cid}"),
                    "thread_id": format!("t-{aid}"),
                    "choices": [{ "message": { "role": "assistant", "content": u } }]
                })
                .to_string());
            }
        },
    )
    .expect("failover multi-scene render");

    assert_eq!(out["status"], "completed");
    assert_eq!(out["memory_key"], "series:gw-fox");
    let turns = recorded.lock().unwrap().clone();
    assert_eq!(turns[0].0, "gw-prim");
    assert_eq!(turns[1].0, "gw-back");
    assert_eq!(turns[2].0, "gw-back");
    assert!(turns[1]
        .1
        .contains("Character Bible: Red fox with woven satchel"));
    assert!(turns[1].1.contains("Prior Monotonic State (Scene 1):"));
    assert!(turns[1].1.contains(
        "[I2V Motion Delta — Scene 2/3]: Continue seamlessly from the attached final frame"
    ));

    let boot_all = list_bootstrapped_accounts().expect("bootstrapped");
    assert!(boot_all.iter().any(|b| b.account_id == "gw-back"));
    let final_mem = recall_video_memory("series:gw-fox")
        .expect("recall")
        .expect("exists");
    assert_eq!(final_mem.last_scene_index, 3);
    assert_eq!(final_mem.last_account_id, "gw-back");
}
