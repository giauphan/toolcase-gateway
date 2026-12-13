//! Regression tests for the Muse AI & built-in modules security, pool, cleanup, and routing audit.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use toolcase_gateway::config::{Config, ConfigStore};
use toolcase_gateway::gateway::modules::{ModuleRegistry, ModuleStatus};
use toolcase_gateway::providers::jev::accounts::JevAccountPool;
use toolcase_gateway::providers::museai::accounts::{MuseAccount, MuseAccountPool};
use toolcase_gateway::providers::museai::image::{
    cleanup_expired_image_jobs, load_image_job, save_image_job, save_image_media, ImageJobRecord,
};
use toolcase_gateway::providers::museai::lifecycle::{
    cleanup_expired_video_jobs, is_valid_job_id, save_video_job, VideoJobRecord,
};
use toolcase_gateway::providers::museai::session::build_museai_ws_url;
use toolcase_gateway::providers::museai::threads::{
    register_cleanup_account_pool, resolve_thread_cleanup_config,
};
use toolcase_gateway::providers::museai::video::{
    media::checked_video_media_path, parse_and_validate_video_request, parse_multipart_form,
    save_scene_manifest, save_video_media, MultiSceneManifest, SceneProgressRecord,
};

static STATE_LOCK: Mutex<()> = Mutex::new(());

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn make_account(id: &str, cookie: &str, proxy_url: Option<&str>) -> MuseAccount {
    MuseAccount {
        id: id.to_string(),
        label: id.to_string(),
        base_url: "https://muse.ai".to_string(),
        cookie: cookie.to_string(),
        ws_url: String::new(),
        vm_id: String::new(),
        access_token: String::new(),
        notary_token: String::new(),
        proxy_url: proxy_url.map(str::to_string),
        enabled: true,
    }
}

#[test]
fn multipart_rejects_local_file_path_reads() {
    let boundary = "----MuseAuditBoundary";
    let body = format!(
        "--{boundary}\r\n\
         Content-Disposition: form-data; name=\"prompt\"\r\n\r\n\
         test prompt\r\n\
         --{boundary}\r\n\
         Content-Disposition: form-data; name=\"image\"\r\n\r\n\
         /etc/passwd\r\n\
         --{boundary}--\r\n"
    );
    let err = parse_multipart_form(body.as_bytes()).expect_err("must reject local file path");
    assert!(
        err.to_string().contains("local file reads are forbidden"),
        "unexpected error: {err}"
    );
}

#[test]
fn video_path_traversal_blocked_on_read_and_write() {
    assert!(!is_valid_job_id("../../../etc/passwd"));
    assert!(!is_valid_job_id("foo/bar"));
    assert!(!is_valid_job_id(""));
    assert!(!is_valid_job_id(&"a".repeat(129)));
    assert!(is_valid_job_id("video-123_abc"));

    assert!(checked_video_media_path("../../../tmp/evil").is_err());

    let malicious_body = br#"{"id":"../../../tmp/evil","prompt":"hello"}"#;
    let err = parse_and_validate_video_request(malicious_body)
        .expect_err("malicious id must be rejected");
    assert!(err.to_string().contains("invalid job 'id'"));
}

#[test]
fn attachment_ssrf_blocks_cgnat_localhost_and_single_label() {
    for bad in [
        "https://100.64.0.1/img.png",
        "https://100.127.255.254/img.png",
        "https://sub.localhost/img.png",
        "https://host.localdomain/img.png",
        "https://intranet/img.png",
    ] {
        let body = serde_json::json!({
            "prompt": "test",
            "image_url": bad
        })
        .to_string();
        assert!(
            parse_and_validate_video_request(body.as_bytes()).is_err(),
            "SSRF URL should be blocked: {bad}"
        );
    }
}

#[test]
fn ws_url_builder_avoids_double_percent_encoding_and_allows_uppercase_scheme() {
    let cfg = Config {
        museai_ws_url: "WSS://hatch.metaaivm.com/v1/noise?auth_token=abc%2Bdef%3D%3D&vm_id=vm-1"
            .to_string(),
        ..Config::default()
    };
    let built = build_museai_ws_url(&cfg, "req-1").expect("valid wss url");
    assert!(
        !built.contains("%252B") && !built.contains("%253D"),
        "query must not be double-encoded: {built}"
    );
    assert!(built.contains("auth_token=abc%2Bdef%3D%3D"));
}

#[test]
fn pool_specific_account_respects_cooldown_and_acquire_with_wait_fails_fast() {
    let acc1 = make_account("acc-1", "sess=one", None);
    let pool = MuseAccountPool::new(vec![acc1], 1, 120, 300);

    // Put acc-1 on cooldown
    pool.mark_cooldown_until(
        "acc-1",
        Instant::now() + Duration::from_secs(60),
        "429 rate limit",
    );

    // Specific acquisition must respect cooldown
    assert!(pool.acquire_specific_account("acc-1").is_none());

    // acquire_with_wait must fail fast (< 2s) instead of hanging for 180s
    let started = Instant::now();
    let err = match pool.acquire_with_wait(&[], Some("acc-1"), Duration::from_secs(30)) {
        Ok(_) => panic!("must fail fast when specific account is on cooldown"),
        Err(e) => e,
    };
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "took too long: {:?}",
        started.elapsed()
    );
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

    // Clear cooldown, then exclude acc-1 -> must also fail fast
    pool.clear_cooldown(Some("acc-1"));
    let started2 = Instant::now();
    let err2 = match pool.acquire_with_wait(&["acc-1"], None, Duration::from_secs(30)) {
        Ok(_) => panic!("must fail fast when all healthy accounts are excluded"),
        Err(e) => e,
    };
    assert!(started2.elapsed() < Duration::from_secs(2));
    assert_eq!(err2.kind(), std::io::ErrorKind::PermissionDenied);
}

#[test]
fn thread_cleanup_hydrates_credentials_from_registered_pool() {
    let _guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let acc = make_account(
        "acc-hydrate",
        "hatch_session=hydrated_cookie_123",
        Some("http://127.0.0.1:8888"),
    );
    let pool = Arc::new(MuseAccountPool::new(vec![acc], 1, 120, 300));
    register_cleanup_account_pool(&pool);

    let empty_cfg = Config::default();
    let (base_url, hydrated) = resolve_thread_cleanup_config(
        "thread-xyz",
        Some("https://muse.ai"),
        Some(&empty_cfg),
        Some("acc-hydrate"),
        &empty_cfg,
        Some(pool.as_ref()),
    );
    assert_eq!(base_url, "https://muse.ai");
    assert_eq!(hydrated.museai_cookie, "hatch_session=hydrated_cookie_123");
    assert_eq!(hydrated.museai_proxy_url, "http://127.0.0.1:8888");
}

#[test]
fn cleanup_purges_expired_image_jobs_and_multiscene_artifacts() {
    let _guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = std::env::temp_dir().join(format!("muse_cleanup_reg_{}", uuid::Uuid::new_v4()));
    let _ = std::fs::create_dir_all(&tmp);
    std::env::set_var("GW_STATE_DIR", &tmp);
    std::env::set_var("GW_MUSEAI_MEDIA_DIR", tmp.join("media"));
    std::env::set_var("GW_MUSEAI_IMAGE_JOBS_DIR", tmp.join("image_jobs"));
    std::env::set_var("GW_MUSEAI_VIDEO_JOBS_DIR", tmp.join("video_jobs"));

    let old_ts = now_secs().saturating_sub(3600);
    let img_id = format!("img-expired-{}", uuid::Uuid::new_v4().simple());
    save_image_media(&img_id, b"\x89PNG\r\n\x1a\nfake", "png").expect("save image media");
    let img_rec = ImageJobRecord {
        job_id: img_id.clone(),
        prompt: "test".to_string(),
        requested_model: "nano-banana-pro".to_string(),
        model: "muse".to_string(),
        aspect_ratio: "1:1".to_string(),
        status: "completed".to_string(),
        created_at: old_ts,
        last_activity_at: old_ts,
        image_url: format!("/muse-ai/v1/images/{img_id}/content"),
        output_verified: true,
        media_validated: true,
        ..ImageJobRecord::default()
    };
    save_image_job(&img_rec).expect("save image job");

    let cleaned_imgs = cleanup_expired_image_jobs(60).expect("cleanup image jobs");
    assert!(cleaned_imgs >= 1);
    assert!(load_image_job(&img_id).is_err());

    // Multi-scene video cleanup
    let vid_id = format!("video-multi-{}", uuid::Uuid::new_v4().simple());
    let clip_id = format!("{vid_id}-s1");
    let cont_id = format!("img-cont-{clip_id}");
    save_video_media(&vid_id, b"mp4-final").expect("save final");
    save_video_media(&clip_id, b"mp4-s1").expect("save s1");
    save_image_media(&cont_id, b"\x89PNG\r\n\x1a\ncont", "png").expect("save cont");
    let manifest = MultiSceneManifest {
        parent_job_id: vid_id.clone(),
        total_scenes: 1,
        completed_scenes: 1,
        current_scene: 1,
        continuity: true,
        auto_expanded: false,
        stitched: true,
        actual_duration_secs: Some(10.0),
        scenes: vec![SceneProgressRecord {
            scene_index: 1,
            title: None,
            duration: 10,
            prompt: "s1".to_string(),
            status: "completed".to_string(),
            clip_job_id: clip_id.clone(),
            video_url: format!("/muse-ai/v1/videos/{clip_id}/content"),
            continuity_frame_id: Some(cont_id.clone()),
            error: None,
        }],
    };
    save_scene_manifest(&manifest).expect("save manifest");
    let vid_rec = VideoJobRecord {
        job_id: vid_id.clone(),
        prompt: "multi".to_string(),
        requested_model: "muse-video".to_string(),
        model: "muse".to_string(),
        aspect_ratio: "16:9".to_string(),
        duration: 10,
        status: "completed".to_string(),
        created_at: old_ts,
        last_activity_at: old_ts,
        video_url: format!("/muse-ai/v1/videos/{vid_id}/content"),
        output_verified: true,
        media_validated: true,
        ..VideoJobRecord::default()
    };
    save_video_job(&vid_rec).expect("save video job");

    let cleaned_vids = cleanup_expired_video_jobs(60).expect("cleanup video jobs");
    assert!(cleaned_vids >= 1);
    assert!(!checked_video_media_path(&clip_id).unwrap().exists());
    assert!(toolcase_gateway::providers::museai::image::find_image_media(&cont_id).is_none());

    std::env::remove_var("GW_STATE_DIR");
    std::env::remove_var("GW_MUSEAI_MEDIA_DIR");
    std::env::remove_var("GW_MUSEAI_IMAGE_JOBS_DIR");
    std::env::remove_var("GW_MUSEAI_VIDEO_JOBS_DIR");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn omniroute_matches_v1_routes_and_sub_providers_match_live_v1_endpoints() {
    let mut reg = ModuleRegistry::new();
    toolcase_gateway::modules::builtins::defaults::register_default_builtins(&mut reg);

    // OmniRoute must match canonical /omniroute and legacy /ominroute prefixes
    for path in [
        "/omniroute/v1/chat/completions",
        "/omniroute/v1/models",
        "/ominroute/v1/chat/completions",
    ] {
        let (desc, _, _) = reg
            .match_path_with_provider(path)
            .unwrap_or_else(|| panic!("expected omniroute match for {path}"));
        assert_eq!(desc.id, "omniroute");
    }

    // Muse sub-providers must match live /muse-ai/v1/* endpoints
    let (m_img, _, sub_img) = reg
        .match_path_with_provider("/muse-ai/v1/create-image")
        .expect("match muse image");
    assert_eq!(m_img.id, "muse");
    assert_eq!(sub_img.expect("image sub-provider").id, "image");

    let (m_vid, _, sub_vid) = reg
        .match_path_with_provider("/muse-ai/v1/create-video")
        .expect("match muse video");
    assert_eq!(m_vid.id, "muse");
    assert_eq!(sub_vid.expect("video sub-provider").id, "video");

    // Jev sub-providers must match live /jev/v1/* endpoints
    let (j_dec, _, sub_dec) = reg
        .match_path_with_provider("/jev/v1/systemone")
        .expect("match jev decisions");
    assert_eq!(j_dec.id, "jev");
    assert_eq!(sub_dec.expect("decisions sub-provider").id, "decisions");

    let (j_mod, _, sub_mod) = reg
        .match_path_with_provider("/jev/v1/models")
        .expect("match jev models");
    assert_eq!(j_mod.id, "jev");
    assert_eq!(sub_mod.expect("models sub-provider").id, "models");

    // Verify toggling sub-provider status propagates to matched descriptor
    reg.set_sub_provider_status("muse", "video", ModuleStatus::Disabled)
        .expect("disable muse video");
    let (_, _, sub_vid_after) = reg
        .match_path_with_provider("/muse-ai/v1/create-video")
        .expect("still matches route");
    assert_eq!(sub_vid_after.unwrap().status, ModuleStatus::Disabled);
}

#[test]
fn jev_auto_label_handles_multibyte_utf8_without_panicking() {
    let pool = JevAccountPool::new(&[]);
    let added = pool.add_keys(&["khóa-tiếng-việt-🚀🔥".to_string()]);
    assert_eq!(added, 1);
    let accs = pool.accounts();
    assert_eq!(accs.len(), 1);
    assert!(accs[0].label.contains("account-1"));
}

#[test]
fn config_store_registers_muse_pool_for_cleanup() {
    let _guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp_env = std::env::temp_dir().join(format!("muse_store_{}.env", uuid::Uuid::new_v4()));
    let _store = ConfigStore::new(Config::default(), tmp_env.clone());
    assert!(
        toolcase_gateway::providers::museai::threads::active_cleanup_account_pool().is_some(),
        "ConfigStore must register its MuseAccountPool for thread cleanup hydration"
    );
    let _ = std::fs::remove_file(tmp_env);
}
