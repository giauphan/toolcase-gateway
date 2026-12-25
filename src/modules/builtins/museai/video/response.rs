//! Video job response formatting, state serialization, and result builders.

use super::media::has_video_media;
use super::url::{extract_url_from_text, is_vm_media_url};
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub fn video_job_response(
    existing: super::super::lifecycle::VideoJobRecord,
) -> io::Result<serde_json::Value> {
    if existing.status == "approval_required" {
        return Err(io::Error::other(crate::providers::museai::MuseApprovalRequired(
            format!(
                "The current Muse thread '{}' is awaiting a user decision; do not resubmit the video prompt.",
                existing.thread_id.as_deref().unwrap_or("unknown")
            ),
        )));
    }

    if existing.status == "artifact_reported" || existing.status == "completed" {
        let rev_id = existing
            .revisions
            .last()
            .map(|r| r.revision_id.clone())
            .unwrap_or_else(|| "rev-1".to_string());
        if existing.status == "completed"
            && !crate::providers::museai::media::is_valid_video_output_url(&existing.video_url)
        {
            let msg = "Video output contract violation: completed job missing valid video URL";
            return Ok(serde_json::json!({
                "id": existing.job_id,
                "object": "video.generation",
                "created": existing.created_at,
                "provider": "muse_chat",
                "resolved_provider": "muse_chat",
                "requested_model": existing.requested_model,
                "resolved_model": existing.model,
                "model": existing.model,
                "prompt": existing.prompt,
                "requested_aspect_ratio": existing.aspect_ratio,
                "requested_duration": existing.duration,
                "status": "failed",
                "approval_status": existing.approval_status,
                "approval_id": existing.approval_id,
                "output_verified": false,
                "media_validated": false,
                "video_url": "",
                "error": {
                    "code": "VIDEO_OUTPUT_CONTRACT_VIOLATION",
                    "message": msg
                },
                "error_message": msg,
                "attachment_url": existing.attachment_url,
                "attachment_urls": existing.attachment_urls,
                "revision_id": rev_id,
                "revisions": existing.revisions
            }));
        }
        let mut resp = serde_json::json!({
            "id": existing.job_id,
            "object": "video.generation",
            "created": existing.created_at,
            "provider": "muse_chat",
            "resolved_provider": "muse_chat",
            "requested_model": existing.requested_model,
            "resolved_model": existing.model,
            "model": existing.model,
            "prompt": existing.prompt,
            "requested_aspect_ratio": existing.aspect_ratio,
            "requested_duration": existing.duration,
            "status": existing.status,
            "approval_status": existing.approval_status,
            "approval_id": existing.approval_id,
            "provider_status": "artifact_url_reported",
            "output_verified": existing.output_verified,
            "media_validated": existing.media_validated,
            "video_url": existing.video_url,
            "attachment_url": existing.attachment_url,
            "attachment_urls": existing.attachment_urls,
            "revision_id": rev_id,
            "revisions": existing.revisions
        });
        enrich_video_json_with_telegram_metadata(&existing, &mut resp);
        super::scenes::enrich_video_response_with_scenes(&existing.job_id, &mut resp);
        return Ok(resp);
    }

    if matches!(
        existing.status.as_str(),
        "submitting" | "processing" | "generating" | "queued"
    ) {
        let now = super::super::lifecycle::now_secs();
        if super::super::lifecycle::is_submitting_stale(&existing, now) {
            let reloaded = {
                let _guard = super::super::lifecycle::lock_video_job_stripe(&existing.job_id);
                match super::super::lifecycle::load_video_job_unlocked(&existing.job_id) {
                    Ok(mut latest)
                        if matches!(
                            latest.status.as_str(),
                            "submitting" | "processing" | "generating" | "queued"
                        ) =>
                    {
                        let locked_now = super::super::lifecycle::now_secs();
                        if super::super::lifecycle::recover_stale_submitting_job(
                            &mut latest,
                            locked_now,
                        ) {
                            let _ = super::super::lifecycle::save_video_job(&latest);
                            None
                        } else {
                            Some(latest)
                        }
                    }
                    Ok(latest) => Some(latest),
                    Err(_) => None,
                }
            };
            if let Some(non_submitting) = reloaded {
                return video_job_response(non_submitting);
            }
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "video generation submission timed out (status=submission_unknown, job={}); retryable",
                    existing.job_id
                ),
            ));
        }
        if existing.status == "submitting" {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("video generation in progress (status={})", existing.status),
            ));
        }
    }

    if existing.status == "submission_unknown" {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "video generation submission status is unknown (status=submission_unknown, job_id={}); previous submission timed out or interrupted, retryable",
                existing.job_id
            ),
        ));
    }

    if existing.status == "failed" {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "video job previously failed; retry should create a new job",
        ));
    }

    Ok(serde_json::json!({
        "id": existing.job_id,
        "object": "video.generation",
        "created": existing.created_at,
        "provider": "muse_chat",
        "resolved_provider": "muse_chat",
        "requested_model": existing.requested_model,
        "resolved_model": existing.model,
        "model": existing.model,
        "prompt": existing.prompt,
        "requested_aspect_ratio": existing.aspect_ratio,
        "requested_duration": existing.duration,
        "status": existing.status,
        "approval_status": existing.approval_status,
        "approval_id": existing.approval_id,
        "video_url": "",
        "attachment_url": existing.attachment_url,
        "attachment_urls": existing.attachment_urls,
        "revisions": existing.revisions
    }))
}

pub fn build_video_result(
    model: &str,
    requested_model: &str,
    prompt: &str,
    aspect_ratio: &str,
    duration: u64,
    content: &str,
) -> io::Result<serde_json::Value> {
    build_video_result_with_owner(
        model,
        requested_model,
        prompt,
        aspect_ratio,
        duration,
        content,
        "default-owner",
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_video_result_with_owner(
    model: &str,
    requested_model: &str,
    prompt: &str,
    aspect_ratio: &str,
    duration: u64,
    content: &str,
    owner_id: &str,
    thread_id: Option<String>,
) -> io::Result<serde_json::Value> {
    let job_id = format!("video-{}", Uuid::new_v4());
    build_video_result_with_job_id(
        job_id,
        model,
        requested_model,
        prompt,
        aspect_ratio,
        duration,
        content,
        owner_id,
        thread_id,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_video_result_with_job_id(
    job_id: String,
    model: &str,
    requested_model: &str,
    prompt: &str,
    aspect_ratio: &str,
    duration: u64,
    content: &str,
    owner_id: &str,
    thread_id: Option<String>,
    submission_key: Option<String>,
) -> io::Result<serde_json::Value> {
    let raw_video_url = extract_url_from_text(content);
    if raw_video_url.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Muse video generation completed without a supported public HTTPS artifact",
        ));
    }

    let is_vm = is_vm_media_url(&raw_video_url);
    let has_cached = has_video_media(&job_id);
    let (video_url, media_validated) = if is_vm || has_cached {
        let content_url = format!("/muse-ai/v1/videos/{job_id}/content");
        (content_url, has_cached)
    } else {
        (raw_video_url, false)
    };

    let output_verified = media_validated;
    let status = if media_validated {
        "completed"
    } else {
        "artifact_reported"
    };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    if media_validated {
        let _ = super::ffmpeg::cache_local_video_metadata(&super::media::video_media_path(&job_id));
    }

    let _guard = super::super::lifecycle::lock_video_job_stripe(&job_id);
    let prev_record = super::super::lifecycle::load_video_job_unlocked(&job_id).ok();
    let created_at = prev_record.as_ref().map(|e| e.created_at).unwrap_or(now);

    let mut record = super::super::lifecycle::VideoJobRecord {
        job_id: job_id.clone(),
        owner_id: owner_id.to_string(),
        model: model.to_string(),
        requested_model: requested_model.to_string(),
        prompt: prompt.to_string(),
        aspect_ratio: aspect_ratio.to_string(),
        duration,
        thread_id,
        created_at,
        last_activity_at: now,
        pinned: false,
        status: status.to_string(),
        media_validated,
        output_verified,
        video_url: video_url.clone(),
        revisions: Vec::new(),
        approval_status: None,
        approval_id: None,
        submission_key,
        last_checked_at: Some(now),
        attachment_url: None,
        attachment_urls: Vec::new(),
        error: None,
    };

    if let Some(existing) = prev_record {
        record.pinned = existing.pinned;
        record.revisions = existing.revisions;
        record.approval_status = existing.approval_status;
        record.approval_id = existing.approval_id;
        record.submission_key = existing.submission_key;
        record.attachment_url = existing.attachment_url;
        record.attachment_urls = existing.attachment_urls;
        record.prompt = prompt.to_string();
        record.status = status.to_string();
    }
    if let Err(e) = super::super::lifecycle::save_video_job(&record) {
        crate::runtime::logger::log_message(
            "ERROR",
            "museai_video",
            &format!("Failed to persist video job {job_id}: {e}"),
        );
    }

    let mut out = serde_json::json!({
        "id": job_id,
        "object": "video.generation",
        "created": created_at,
        "provider": "muse_chat",
        "resolved_provider": "muse_chat",
        "requested_model": requested_model,
        "resolved_model": model,
        "model": model,
        "prompt": prompt,
        "requested_aspect_ratio": aspect_ratio,
        "requested_duration": duration,
        "status": status,
        "provider_status": "artifact_url_reported",
        "output_verified": output_verified,
        "media_validated": media_validated,
        "video_url": video_url
    });
    enrich_video_json_with_telegram_metadata(&record, &mut out);
    Ok(out)
}

/// Attaches Telegram `sendVideo`-ready dimensions, duration, file size, streaming flag, and thumbnail URL.
pub fn enrich_video_json_with_telegram_metadata(
    record: &super::super::lifecycle::VideoJobRecord,
    resp: &mut serde_json::Value,
) {
    let local_path = super::media::video_media_path(&record.job_id);
    if !local_path.is_file() {
        return;
    }
    if let Some(meta) = super::ffmpeg::load_or_probe_local_video_metadata(&local_path) {
        resp["width"] = serde_json::Value::from(meta.width);
        resp["height"] = serde_json::Value::from(meta.height);
        resp["duration_secs"] =
            serde_json::Value::from((meta.duration_secs * 100.0).round() / 100.0);
        resp["file_size_bytes"] = serde_json::Value::from(meta.file_size_bytes);
        resp["has_audio"] = serde_json::Value::from(meta.has_audio);
    }
    resp["supports_streaming"] = serde_json::Value::Bool(true);
    resp["thumbnail_url"] =
        serde_json::Value::String(format!("/muse-ai/v1/videos/{}/thumbnail", record.job_id));
}
