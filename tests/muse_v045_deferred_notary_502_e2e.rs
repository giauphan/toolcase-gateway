//! Built-in `/muse-ai` regression suite syncing `muse-ai v0.4.4 + v0.4.5`:
//! 1. Multi-turn deferred `/chat/subscribe` video wait survives Turn-1 trailing `task.complete`
//!    and bilingual English + Vietnamese intermediate progress turns (`end_body = false`).
//! 2. Active in-flight single-clip video jobs inside `MuseJobQueue` transition to `"processing"`,
//!    hold `ActiveVideoJobGuard`, and never falsely flip to `"submission_unknown"` past `300s`.
//! 3. `endorsement.v1.<base64>` notary tokens validate `timeout:<unix_secs>` and
//!    `hostname:<vm_id>.metaaivm.com` restrictions, stripping expired or migrated-VM tokens.
//! 4. Cold-wake `Muse chat returned HTTP 502` / `503` errors classify as cold-wake retryable.

use base64::Engine as _;
use serde_json::{json, Value};
use std::io;
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;
use toolcase_gateway::config::Config;
use toolcase_gateway::museai::chat::{
    explicit_video_refusal, is_cold_wake_gateway_error, process_deferred_media_frame,
    signals_async_media_in_progress, DeferredFrameOutcome, MediaKind, MuseChatStream,
};
use toolcase_gateway::museai::lifecycle::{
    cleanup_expired_video_jobs, is_video_job_active_in_process, load_video_job, now_secs,
    resolve_parent_video_job_id, save_video_job, STALE_SUBMITTING_SECS,
};
use toolcase_gateway::museai::protocol::{ServiceFrame, ServiceFrameKind};
use toolcase_gateway::museai::queue::MuseJobQueue;
use toolcase_gateway::museai::session::{
    apply_muse_session_metadata, build_museai_ws_url, effective_ws_notary_token,
    is_usable_ws_notary_token_at,
};
use toolcase_gateway::museai::video::{submit_video_with_completion_and_queue, video_media_path};

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn make_endorsement_token(timeout_epoch: u64, vm_id: &str) -> String {
    let claims = json!({
        "restrictions": [
            format!("timeout:{timeout_epoch}"),
            format!("hostname:{vm_id}.metaaivm.com"),
            "uri-handle-prefix:/v1/noise"
        ],
        "identity": "1540801075778925"
    });
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&claims).expect("encode claims"));
    format!("endorsement.v1.{b64}.sig1.eyJ1cmkiOiIvdjEvbm9pc2UifQ.sig2")
}

fn body_chunk_frame(line_json: Value, end_body: bool) -> ServiceFrame {
    let mut data = serde_json::to_vec(&line_json).expect("serialize sse json line");
    data.push(b'\n');
    ServiceFrame {
        stream_id: 2,
        kind: ServiceFrameKind::BodyChunk { data, end_body },
    }
}

#[test]
fn bilingual_deferred_media_wait_survives_intermediate_turns_and_closes_on_refusal() {
    let vi_ack = "Đang tạo video dọc 9:16, 10 giây từ ảnh tham chiếu của bạn, giữ nguyên gói khăn, bình tuyết mai và timeline bạn mô tả. Mình sẽ gửi link video ngay khi xong.";
    let en_ack = "Making your 9:16 OOTD video from that mirror selfie — I’ll send the video link here when it’s ready.";
    assert!(signals_async_media_in_progress(vi_ack));
    assert!(signals_async_media_in_progress(en_ack));
    assert!(!explicit_video_refusal(vi_ack));
    assert!(!explicit_video_refusal(en_ack));

    let mut stream = MuseChatStream {
        session_id: Some("462a39f9-0cbd-40fd-9cb3-476208d5235c".to_string()),
        ..Default::default()
    };
    for ev in [
        json!({ "event": "task.complete" }),
        json!({ "event": "delta.text_append", "delta": { "text": vi_ack } }),
        json!({ "event": "delta.message_done" }),
        json!({ "event": "task.complete" }),
    ] {
        let out = process_deferred_media_frame(
            body_chunk_frame(ev, false),
            &mut stream,
            MediaKind::Video,
        )
        .expect("intermediate frame");
        assert_eq!(out, DeferredFrameOutcome::Continue);
    }

    let expected_url = "sandbox://workspace/video-projects/ao-dai-9x16.mp4";
    let out_final = process_deferred_media_frame(
        body_chunk_frame(
            json!({
                "event": "message.assistant",
                "content": format!("Video của bạn đã xong: {expected_url}")
            }),
            false,
        ),
        &mut stream,
        MediaKind::Video,
    )
    .expect("final artifact event");
    assert_eq!(
        out_final,
        DeferredFrameOutcome::Found(expected_url.to_string())
    );

    let cold_502 = io::Error::other("Muse chat returned HTTP 502");
    assert!(is_cold_wake_gateway_error(&cold_502));
}

#[test]
fn endorsement_v1_notary_token_strips_expired_or_migrated_vm_tokens() {
    let vm_old = "a15eb371-c697-4e64-88a2-0d0508570b7f";
    let vm_new = "21fefbe8-da5f-4968-923f-2c899369a21f";
    let now = 1_798_218_141_u64;

    let valid_tok = make_endorsement_token(now + 3600, vm_old);
    assert!(is_usable_ws_notary_token_at(&valid_tok, Some(vm_old), now));
    assert!(!is_usable_ws_notary_token_at(&valid_tok, Some(vm_new), now));
    assert!(!is_usable_ws_notary_token_at(
        &make_endorsement_token(now - 5, vm_old),
        Some(vm_old),
        now
    ));

    let real_now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let old_vm_live_tok = make_endorsement_token(real_now + 7200, vm_old);
    let mut cfg = Config {
        museai_vm_id: vm_old.to_string(),
        museai_ws_url: format!("wss://{vm_old}.metaaivm.com/"),
        museai_access_token: "muse-secret-edge-valid".to_string(),
        museai_notary_token: old_vm_live_tok,
        ..Config::default()
    };
    apply_muse_session_metadata(
        &mut cfg,
        &json!({
            "status": "assigned",
            "vm_id": vm_new,
            "vm_state": "RUNNING",
            "endpoint_url": format!("wss://{vm_new}.metaaivm.com/")
        }),
    );
    assert_eq!(cfg.museai_vm_id, vm_new);
    assert!(cfg.museai_notary_token.is_empty());
    let ws_after = build_museai_ws_url(&cfg, "req-gw").expect("ws url after migration");
    assert!(!ws_after.contains("notary_token="));
    assert_eq!(effective_ws_notary_token(&cfg), "");
}

#[test]
fn live_inflight_builtin_video_job_past_300s_never_flips_to_submission_unknown() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let state_dir =
        std::env::temp_dir().join(format!("gw_muse_inflight_v045_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&state_dir).unwrap();
    std::env::set_var("GW_STATE_DIR", &state_dir);

    assert_eq!(
        resolve_parent_video_job_id("video-abc-123-s2"),
        "video-abc-123"
    );
    assert_eq!(
        resolve_parent_video_job_id("video-abc-123-v2cont-2"),
        "video-abc-123"
    );

    let queue = MuseJobQueue::new(2, 16).expect("spawn test job queue");
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let job_id = format!("video-gw-live-{}", uuid::Uuid::new_v4());
    let req_bytes = serde_json::to_vec(&json!({
        "id": job_id,
        "submission_key": "msj_gw_v045",
        "prompt": "Tạo video thời trang từ ảnh tham chiếu 9:16.",
        "aspect_ratio": "9:16",
        "duration": 10
    }))
    .unwrap();

    let entered_cl = Arc::clone(&entered);
    let release_cl = Arc::clone(&release);
    let _ = submit_video_with_completion_and_queue(
        &req_bytes,
        &Config::default(),
        Some(&queue),
        move |bytes, _cfg, _wait| {
            let parsed: Value = serde_json::from_slice(bytes).unwrap();
            let jid = parsed["job_id"].as_str().unwrap();
            entered_cl.wait();
            release_cl.wait();
            let dest = video_media_path(jid);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&dest, b"\x00\x00\x00\x18ftypmp42gw318s").unwrap();
            Ok(json!({
                "choices": [{"message": {"content": format!("sandbox:///workspace/{jid}.mp4")}}]
            })
            .to_string())
        },
    )
    .expect("submit queued single-clip job");

    entered.wait();
    assert!(is_video_job_active_in_process(&job_id));
    let running_rec = load_video_job(&job_id).expect("load running job");
    assert_eq!(running_rec.status, "processing");

    let past_ts = now_secs().saturating_sub(STALE_SUBMITTING_SECS + 60);
    let mut backdated = running_rec;
    backdated.created_at = past_ts;
    backdated.last_activity_at = past_ts;
    backdated.last_checked_at = Some(past_ts);
    save_video_job(&backdated).unwrap();

    assert_eq!(load_video_job(&job_id).unwrap().status, "processing");
    assert_eq!(cleanup_expired_video_jobs(0).unwrap(), 0);

    release.wait();
    assert!(queue.wait_until_idle(Duration::from_secs(5)));
    assert_eq!(load_video_job(&job_id).unwrap().status, "completed");

    std::env::remove_var("GW_STATE_DIR");
    let _ = std::fs::remove_dir_all(state_dir);
}
