//! Persistence, error classification, and FFmpeg stitching helpers extracted from
//! `multi_scene.rs` to keep every video module well under the 800-line Clean Architecture cap.

use super::media::video_media_path;
use super::request::ValidatedVideoRequest;
use super::scenes::{save_scene_manifest, MultiSceneManifest, VideoStitcherPort};
use std::io;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) fn log_warn(msg: &str) {
    crate::runtime::logger::log_message("WARN", "museai_video", msg);
}

pub(super) fn save_manifest_best_effort(manifest: &MultiSceneManifest, context: &str) {
    if let Err(e) = save_scene_manifest(manifest) {
        log_warn(&format!(
            "Failed to persist scene manifest ({context}) for {}: {e}",
            manifest.parent_job_id
        ));
    }
}

pub(super) fn classify_scene_error(e: &io::Error) -> (&'static str, Option<&'static str>) {
    if e.get_ref()
        .and_then(
            <dyn std::error::Error + Send + Sync>::downcast_ref::<
                crate::providers::museai::MuseApprovalRequired,
            >,
        )
        .is_some()
    {
        ("approval_required", Some("manual_required"))
    } else if matches!(
        e.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::UnexpectedEof
    ) {
        ("submission_unknown", None)
    } else {
        ("failed", None)
    }
}

pub(super) fn record_scene_failure(
    manifest: &mut MultiSceneManifest,
    idx: usize,
    parent_status: &str,
    approval_status: Option<&str>,
    thread_id: Option<&str>,
    err_msg: &str,
) {
    manifest.scenes[idx].status = "failed".to_string();
    manifest.scenes[idx].error = Some(err_msg.to_string());
    save_manifest_best_effort(manifest, "scene failure");
    if let Err(e) = super::super::lifecycle::update_video_job_with_error(
        &manifest.parent_job_id,
        parent_status,
        approval_status,
        thread_id,
        Some(err_msg),
    ) {
        log_warn(&format!(
            "Failed to mark multi-scene job {} as {parent_status}: {e}",
            manifest.parent_job_id
        ));
    }
}

fn format_scene_failure_once(scene_index: usize, total_scenes: usize, raw_err: &str) -> String {
    let prefix = format!("Scene {scene_index}/{total_scenes} failed: ");
    let mut body = raw_err.trim();
    while let Some(rest) = body.strip_prefix(&prefix) {
        body = rest.trim();
    }
    format!("{prefix}{body}")
}

pub(super) fn fail_scene_and_notify_webhook(
    req: &ValidatedVideoRequest,
    manifest: &mut MultiSceneManifest,
    idx: usize,
    scene_index: usize,
    last_thread_id: Option<&str>,
    err: &io::Error,
) -> String {
    let err_msg = format_scene_failure_once(scene_index, manifest.total_scenes, &err.to_string());
    let (parent_status, approval_status) = classify_scene_error(err);
    record_scene_failure(
        manifest,
        idx,
        parent_status,
        approval_status,
        last_thread_id,
        &err_msg,
    );
    crate::providers::museai::webhook::dispatch_webhook_async(
        req.webhook.as_ref(),
        "video.failed",
        &req.allocated_job_id,
        serde_json::json!({
            "id": req.allocated_job_id,
            "object": "video.generation",
            "status": parent_status,
            "error_message": err_msg
        }),
    );
    err_msg
}

pub(super) fn finalize_stitched_or_fallback_video<S: VideoStitcherPort>(
    req: &ValidatedVideoRequest,
    stitcher: &S,
    manifest: &mut MultiSceneManifest,
    local_clip_paths: &[PathBuf],
    last_thread_id: Option<&str>,
) -> io::Result<(String, &'static str, bool)> {
    if local_clip_paths.len() != manifest.total_scenes {
        let fallback_url = manifest
            .scenes
            .first()
            .map(|s| s.video_url.clone())
            .unwrap_or_default();
        return Ok((fallback_url, "artifact_reported", false));
    }

    let output_path = video_media_path(&req.allocated_job_id);
    if let Err(stitch_err) =
        stitcher.stitch_clips(local_clip_paths, &output_path, Some(&req.aspect_ratio))
    {
        let err_msg = format!(
            "Failed to stitch {} scene clips: {stitch_err}",
            manifest.total_scenes
        );
        if let Err(e) = super::super::lifecycle::update_video_job_with_error(
            &req.allocated_job_id,
            "failed",
            None,
            last_thread_id,
            Some(&err_msg),
        ) {
            log_warn(&format!(
                "Failed to mark stitched failure for {}: {e}",
                req.allocated_job_id
            ));
        }
        return Err(io::Error::other(err_msg));
    }

    manifest.stitched = true;
    manifest.actual_duration_secs = stitcher.probe_duration_secs(&output_path);
    save_manifest_best_effort(manifest, "stitched");
    Ok((
        format!("/muse-ai/v1/videos/{}/content", req.allocated_job_id),
        "completed",
        true,
    ))
}

pub(super) fn persist_completed_parent_job(
    req: &ValidatedVideoRequest,
    video_url: &str,
    status: &str,
    media_validated: bool,
    thread_id: Option<String>,
) -> serde_json::Value {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    if media_validated {
        let _ = super::ffmpeg::cache_local_video_metadata(&video_media_path(&req.allocated_job_id));
    }

    let _guard = super::super::lifecycle::lock_video_job_stripe(&req.allocated_job_id);
    let existing = super::super::lifecycle::load_video_job_unlocked(&req.allocated_job_id).ok();
    let created_at = existing.as_ref().map(|e| e.created_at).unwrap_or(now);

    let mut record = super::super::lifecycle::VideoJobRecord {
        job_id: req.allocated_job_id.clone(),
        owner_id: "default-owner".to_string(),
        model: req.upstream_model.clone(),
        requested_model: req.requested_model.clone(),
        prompt: req.prompt.clone(),
        aspect_ratio: req.aspect_ratio.clone(),
        duration: req.duration,
        thread_id,
        created_at,
        last_activity_at: now,
        pinned: false,
        status: status.to_string(),
        media_validated,
        output_verified: media_validated,
        video_url: video_url.to_string(),
        revisions: Vec::new(),
        approval_status: None,
        approval_id: None,
        submission_key: req.submission_key.clone(),
        last_checked_at: Some(now),
        attachment_url: req.attachment_url.clone(),
        attachment_urls: req.attachment_urls.clone(),
        error: None,
    };

    if let Some(prev) = existing {
        record.pinned = prev.pinned;
        record.revisions = prev.revisions;
        record.approval_status = prev.approval_status;
        record.approval_id = prev.approval_id;
        record.submission_key = prev.submission_key;
    }

    if let Err(e) = super::super::lifecycle::save_video_job(&record) {
        log_warn(&format!(
            "Failed to persist multi-scene job {}: {e}",
            req.allocated_job_id
        ));
    }

    let mut out = serde_json::json!({
        "id": req.allocated_job_id,
        "object": "video.generation",
        "created": created_at,
        "provider": "muse_chat",
        "resolved_provider": "muse_chat",
        "requested_model": req.requested_model,
        "resolved_model": req.upstream_model,
        "model": req.upstream_model,
        "prompt": req.prompt,
        "requested_aspect_ratio": req.aspect_ratio,
        "requested_duration": req.duration,
        "status": status,
        "provider_status": "artifact_url_reported",
        "output_verified": media_validated,
        "media_validated": media_validated,
        "video_url": video_url,
        "memory_key": req.memory_key,
    });
    super::response::enrich_video_json_with_telegram_metadata(&record, &mut out);
    out
}
