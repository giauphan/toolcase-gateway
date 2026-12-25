//! Video generation execution pipeline, asynchronous submission, and error recovery.

use super::media::has_video_media;
use super::request::{
    build_full_prompt, create_init_job_record, parse_and_validate_video_request,
    ValidatedVideoRequest,
};
use super::response::{build_video_result_with_job_id, video_job_response};
use super::url::{extract_url_from_text, is_vm_media_url};
use crate::config::Config;
use crate::providers::museai::accounts::MuseAccountPool;
use crate::providers::museai::chat::{
    request_museai_chat_completion, request_museai_chat_completion_with_pool,
};
use crate::providers::museai::media::ArtifactWait;
use crate::providers::museai::memory::{
    build_monotonic_prop_snapshot, compile_scene_prompt_with_memory,
    infer_bible_and_style_from_prompt, recall_video_memory, save_video_memory,
    take_thread_last_leased_account, VideoMemoryRecord,
};
use crate::providers::museai::queue::{global_muse_job_queue, MuseJobQueue};
use std::io;
use std::sync::Arc;

pub fn create_video(request_body: &[u8], config: &Config) -> io::Result<serde_json::Value> {
    create_video_with_completion(request_body, config, request_museai_chat_completion)
}

pub fn create_video_with_pool(
    request_body: &[u8],
    config: &Config,
    pool: Option<Arc<MuseAccountPool>>,
) -> io::Result<serde_json::Value> {
    create_video_with_completion(request_body, config, move |body, cfg, wait| {
        request_museai_chat_completion_with_pool(body, cfg, wait, pool.as_deref())
    })
}

pub fn create_video_with_completion<F>(
    request_body: &[u8],
    config: &Config,
    request_completion: F,
) -> io::Result<serde_json::Value>
where
    F: Fn(&[u8], &Config, ArtifactWait) -> io::Result<String>,
{
    let req = parse_and_validate_video_request(request_body)?;

    let _active_guard = if req.existing_job.is_none() {
        let init_record = create_init_job_record(&req);
        if let Some(existing) = super::super::lifecycle::reserve_video_job(&init_record)? {
            return video_job_response(existing);
        }
        Some(super::super::lifecycle::register_active_video_job(
            &req.allocated_job_id,
        ))
    } else {
        None
    };

    finish_video_request(req, config, request_completion)
}

pub fn submit_video(request_body: &[u8], config: &Config) -> io::Result<serde_json::Value> {
    submit_video_with_completion(request_body, config, request_museai_chat_completion)
}

pub fn submit_video_with_pool(
    request_body: &[u8],
    config: &Config,
    pool: Option<Arc<MuseAccountPool>>,
    queue: Option<&MuseJobQueue>,
) -> io::Result<serde_json::Value> {
    submit_video_with_completion_and_queue(request_body, config, queue, move |body, cfg, wait| {
        request_museai_chat_completion_with_pool(body, cfg, wait, pool.as_deref())
    })
}

pub fn submit_video_with_completion<F>(
    request_body: &[u8],
    config: &Config,
    request_completion: F,
) -> io::Result<serde_json::Value>
where
    F: Fn(&[u8], &Config, ArtifactWait) -> io::Result<String> + Send + Sync + 'static,
{
    submit_video_with_completion_and_queue(request_body, config, None, request_completion)
}

pub fn submit_video_with_completion_and_queue<F>(
    request_body: &[u8],
    config: &Config,
    queue: Option<&MuseJobQueue>,
    request_completion: F,
) -> io::Result<serde_json::Value>
where
    F: Fn(&[u8], &Config, ArtifactWait) -> io::Result<String> + Send + Sync + 'static,
{
    let req = parse_and_validate_video_request(request_body)?;

    if req.existing_job.is_some() {
        return finish_video_request(req, config, request_completion);
    }

    let init_record = create_init_job_record(&req);
    if let Some(existing) = super::super::lifecycle::reserve_video_job(&init_record)? {
        return video_job_response(existing);
    }

    let active_guard = super::super::lifecycle::register_active_video_job(&req.allocated_job_id);

    crate::runtime::logger::log_message(
        "INFO",
        "museai_video",
        &format!(
            "Reserved and queued video job {} for prompt '{}' (model={}, ratio={}, duration={}s)",
            req.allocated_job_id, req.prompt, req.requested_model, req.aspect_ratio, req.duration
        ),
    );

    let mut response = serde_json::json!({
        "id": req.allocated_job_id,
        "object": "video.generation",
        "created": req.now,
        "provider": "muse_chat",
        "resolved_provider": "muse_chat",
        "requested_model": req.requested_model,
        "resolved_model": req.upstream_model,
        "model": req.upstream_model,
        "prompt": req.prompt,
        "requested_aspect_ratio": req.aspect_ratio,
        "requested_duration": req.duration,
        "status": "submitting",
        "approval_status": serde_json::Value::Null,
        "approval_id": serde_json::Value::Null,
        "video_url": "",
        "attachment_url": req.attachment_url,
        "attachment_urls": req.attachment_urls,
        "memory_key": req.memory_key,
        "revisions": []
    });
    if let Some(ref plan) = req.multi_scene {
        if let Some(obj) = response.as_object_mut() {
            obj.insert(
                "total_scenes".to_string(),
                serde_json::Value::from(plan.scenes.len()),
            );
            obj.insert("completed_scenes".to_string(), serde_json::Value::from(0));
            obj.insert("current_scene".to_string(), serde_json::Value::from(1));
            obj.insert(
                "continuity".to_string(),
                serde_json::Value::from(plan.continuity),
            );
            obj.insert(
                "auto_expanded".to_string(),
                serde_json::Value::from(plan.auto_expanded),
            );
            obj.insert("stitched".to_string(), serde_json::Value::from(false));
        }
    }

    let job_id_for_err = req.allocated_job_id.clone();
    let config_clone = config.clone();
    let enqueue_task = move || {
        let _active_guard = active_guard;
        if let Err(exec_err) = finish_video_request(req, &config_clone, request_completion) {
            crate::runtime::logger::log_message(
                "ERROR",
                "museai_video",
                &format!("Queued video job failed: {exec_err}"),
            );
        }
    };
    let enqueue_res = match queue {
        Some(q) => q.enqueue(enqueue_task),
        None => global_muse_job_queue().enqueue(enqueue_task),
    };
    if let Err(err) = enqueue_res {
        if let Err(update_err) = super::super::lifecycle::update_video_job_with_error(
            &job_id_for_err,
            "failed",
            None,
            None,
            Some(&err.to_string()),
        ) {
            crate::runtime::logger::log_message(
                "WARN",
                "museai_video",
                &format!(
                    "Failed to mark unqueued video job {job_id_for_err} as failed: {update_err}"
                ),
            );
        }
        return Err(err);
    }

    Ok(response)
}

fn handle_video_request_error(e: &io::Error, req: &ValidatedVideoRequest) -> io::Result<()> {
    crate::runtime::logger::log_message(
        "ERROR",
        "museai_video",
        &format!(
            "Video generation request failed for job {}: {e}",
            req.allocated_job_id
        ),
    );
    if req.existing_job.is_none() {
        let (status, approval_status) = if e
            .get_ref()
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
        };
        let err_msg = e.to_string();
        if let Err(update_err) = super::super::lifecycle::update_video_job_with_error(
            &req.allocated_job_id,
            status,
            approval_status,
            None,
            Some(&err_msg),
        ) {
            super::super::lifecycle::debug_log_lifecycle(&format!(
                "Failed to update job status after completion error: {update_err}"
            ));
            return Err(io::Error::new(
                update_err.kind(),
                format!(
                    "failed to update video job status to '{status}': {update_err} (completion error: {e})"
                ),
            ));
        }
    }
    Ok(())
}

fn apply_single_clip_memory_to_request(
    req: &mut ValidatedVideoRequest,
) -> Option<VideoMemoryRecord> {
    if !req.use_memory || req.existing_job.is_some() {
        return None;
    }
    let mk = req.memory_key.as_deref()?;
    let recalled = recall_video_memory(mk).ok().flatten();
    let should_inject = recalled.is_some() || req.explicit_memory_requested;
    let (inferred_bible, inferred_style) = infer_bible_and_style_from_prompt(&req.prompt);

    let has_recalled = recalled.is_some();
    let mut mem = recalled.unwrap_or_else(|| VideoMemoryRecord {
        memory_key: mk.to_string(),
        scope: "series".to_string(),
        character_bible: inferred_bible,
        style_grade: inferred_style,
        ..VideoMemoryRecord::default()
    });
    if let Some(ref b) = req.character_bible {
        mem.character_bible = b.clone();
    }
    if let Some(ref s) = req.style_grade {
        mem.style_grade = s.clone();
    }
    if let Some(ref c) = req.camera_lens_anchor {
        mem.camera_lens_anchor = c.clone();
    }
    if let Some(ref v) = req.voice_profile {
        mem.voice_profile = v.clone();
    }

    if should_inject {
        let next_idx = if has_recalled {
            mem.last_scene_index.saturating_add(1).max(2)
        } else {
            1
        };
        let compiled = compile_scene_prompt_with_memory(
            &req.prompt,
            next_idx,
            next_idx,
            has_recalled && !req.attachments.is_empty(),
            Some(&mem),
        );
        let mut full = build_full_prompt(
            &compiled,
            &req.upstream_model,
            &req.aspect_ratio,
            req.duration,
            &req.attachments,
            None,
        );
        if let Some(ref neg) = req.negative_prompt {
            full.push_str(&format!(" Avoid: {neg}."));
        }
        if let Ok(mut parsed) = serde_json::from_slice::<serde_json::Value>(&req.request_json) {
            if let Some(msg) = parsed
                .get_mut("messages")
                .and_then(|m| m.as_array_mut())
                .and_then(|arr| arr.first_mut())
            {
                msg["content"] = serde_json::Value::String(full);
                if let Ok(encoded) = serde_json::to_vec(&parsed) {
                    req.request_json = encoded;
                }
            }
        }
    }
    Some(mem)
}

fn persist_single_clip_memory(
    req: &ValidatedVideoRequest,
    base_mem: Option<VideoMemoryRecord>,
    video_url: &str,
) {
    let Some(mut mem) = base_mem else {
        return;
    };
    mem.last_scene_index = mem.last_scene_index.saturating_add(1).max(1);
    mem.prop_state_json = build_monotonic_prop_snapshot(
        mem.last_scene_index,
        mem.last_scene_index,
        None,
        &req.prompt,
    );
    mem.last_frame_path = video_url.to_string();
    if let Some(acc) = take_thread_last_leased_account() {
        mem.last_account_id = acc;
    }
    let _ = save_video_memory(&mem);
}

fn finish_video_request<F>(
    mut req: ValidatedVideoRequest,
    config: &Config,
    request_completion: F,
) -> io::Result<serde_json::Value>
where
    F: Fn(&[u8], &Config, ArtifactWait) -> io::Result<String>,
{
    let _activity_hb =
        super::super::lifecycle::start_video_job_activity_heartbeat(&req.allocated_job_id);

    if let Some(plan) = req.multi_scene.take() {
        return super::multi_scene::execute_multi_scene_request(
            req,
            plan,
            config,
            request_completion,
        );
    }

    if req.existing_job.is_none() {
        let _ = super::super::lifecycle::update_video_job(
            &req.allocated_job_id,
            "processing",
            None,
            None,
        );
    }

    let prepared_memory = apply_single_clip_memory_to_request(&mut req);

    let completion = match request_completion(&req.request_json, config, ArtifactWait::Video) {
        Ok(c) => c,
        Err(e) => {
            handle_video_request_error(&e, &req)?;
            crate::providers::museai::webhook::dispatch_webhook_async(
                req.webhook.as_ref(),
                "video.failed",
                &req.allocated_job_id,
                serde_json::json!({
                    "id": req.allocated_job_id,
                    "object": "video.generation",
                    "status": "failed",
                    "error_message": e.to_string()
                }),
            );
            return Err(e);
        }
    };

    let completion_json: serde_json::Value = match serde_json::from_str(&completion) {
        Ok(json) => json,
        Err(e) => {
            if req.existing_job.is_none() {
                let err_msg = format!("Failed to parse completion JSON: {e}");
                if let Err(update_err) = super::super::lifecycle::update_video_job_with_error(
                    &req.allocated_job_id,
                    "failed",
                    None,
                    None,
                    Some(&err_msg),
                ) {
                    super::super::lifecycle::debug_log_lifecycle(&format!(
                        "Failed to update job status after JSON parse error: {update_err}"
                    ));
                    return Err(io::Error::new(
                        update_err.kind(),
                        format!(
                            "failed to update video job status to 'failed': {update_err} (parse error: {e})"
                        ),
                    ));
                }
            }
            return Err(io::Error::new(io::ErrorKind::InvalidData, e));
        }
    };

    let content = completion_json
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .unwrap_or("");

    let thread_id = completion_json
        .get("thread_id")
        .or_else(|| completion_json.get("session_id"))
        .and_then(|t| t.as_str())
        .map(str::to_string);

    let raw_video_url = extract_url_from_text(content);
    if raw_video_url.is_empty() {
        let is_quota = crate::providers::museai::chat::is_muse_quota_or_rate_limit_text(content);
        let err_msg = if is_quota {
            let reason = crate::providers::museai::chat::summarize_muse_assistant_reason(content);
            if reason.is_empty() {
                "Muse account quota or rate limit reached during video generation".to_string()
            } else {
                format!(
                    "Muse account quota or rate limit reached during video generation: {reason}"
                )
            }
        } else if crate::providers::museai::chat::explicit_video_refusal(content) {
            format!("Muse video generation was declined: {content}")
        } else {
            "Muse video generation completed without a supported public HTTPS artifact".to_string()
        };
        if req.existing_job.is_none() {
            if let Err(update_err) = super::super::lifecycle::update_video_job_with_error(
                &req.allocated_job_id,
                "failed",
                None,
                thread_id.as_deref(),
                Some(&err_msg),
            ) {
                super::super::lifecycle::debug_log_lifecycle(&format!(
                    "Failed to update job status after empty video url: {update_err}"
                ));
                return Err(io::Error::new(
                    update_err.kind(),
                    format!(
                        "failed to update video job status to 'failed': {update_err} (missing video url)"
                    ),
                ));
            }
        }
        return Err(io::Error::new(
            if is_quota {
                io::ErrorKind::WouldBlock
            } else {
                io::ErrorKind::Unsupported
            },
            err_msg,
        ));
    }

    let is_vm = is_vm_media_url(&raw_video_url);
    let cached_remote = !is_vm
        && (has_video_media(&req.allocated_job_id)
            || super::multi_scene::try_cache_remote_clip(
                &raw_video_url,
                &req.allocated_job_id,
                config,
            ));
    let (video_url, media_validated) = if is_vm || cached_remote {
        let content_url = format!("/muse-ai/v1/videos/{}/content", req.allocated_job_id);
        let validated = has_video_media(&req.allocated_job_id);
        if validated {
            super::super::lifecycle::touch_inflight_video_job_activity(&req.allocated_job_id);
            let local_path = super::media::video_media_path(&req.allocated_job_id);
            super::video2_fallback::maybe_extend_short_single_clip(
                &req,
                &local_path,
                prepared_memory.as_ref(),
                config,
                &request_completion,
            );
            if let Err(e) = super::ffmpeg::ensure_video_aspect_ratio(&local_path, &req.aspect_ratio)
            {
                crate::runtime::logger::log_message(
                    "WARN",
                    "museai_video",
                    &format!(
                        "Aspect ratio normalization skipped for job {}: {e}",
                        req.allocated_job_id
                    ),
                );
            }
        }
        (content_url, validated)
    } else {
        (raw_video_url.clone(), false)
    };
    let rev_status = if media_validated {
        "completed"
    } else {
        "artifact_reported"
    };

    persist_single_clip_memory(&req, prepared_memory, &video_url);

    crate::runtime::logger::log_message(
        "INFO",
        "museai_video",
        &format!(
            "Video generation pipeline completed for job {} with URL: {} (status={})",
            req.allocated_job_id, video_url, rev_status
        ),
    );

    if let Some(parent) = req.existing_job {
        let updated = super::super::lifecycle::append_job_revision(
            &parent.job_id,
            &req.prompt,
            &video_url,
            rev_status,
        )?;
        let rev_id = updated
            .revisions
            .last()
            .map(|r| r.revision_id.clone())
            .unwrap_or_else(|| "rev-1".to_string());
        return Ok(serde_json::json!({
            "id": updated.job_id,
            "object": "video.generation",
            "created": updated.last_activity_at,
            "provider": "muse_chat",
            "resolved_provider": "muse_chat",
            "requested_model": updated.requested_model,
            "resolved_model": updated.model,
            "model": updated.model,
            "prompt": req.prompt,
            "requested_aspect_ratio": updated.aspect_ratio,
            "requested_duration": updated.duration,
            "status": updated.status,
            "provider_status": "artifact_url_reported",
            "output_verified": updated.output_verified,
            "media_validated": updated.media_validated,
            "video_url": updated.video_url,
            "revision_id": rev_id,
            "revisions": updated.revisions
        }));
    }

    let webhook_cfg = req.webhook.clone();
    let job_id_for_hook = req.allocated_job_id.clone();
    let mem_key_out = req.memory_key.clone();
    let mut res = build_video_result_with_job_id(
        req.allocated_job_id,
        &req.upstream_model,
        &req.requested_model,
        &req.prompt,
        &req.aspect_ratio,
        req.duration,
        content,
        "default-owner",
        thread_id,
        req.submission_key,
    )?;
    if let (Some(mk), Some(obj)) = (mem_key_out, res.as_object_mut()) {
        obj.insert("memory_key".to_string(), serde_json::Value::String(mk));
    }
    crate::providers::museai::webhook::dispatch_webhook_async(
        webhook_cfg.as_ref(),
        "video.completed",
        &job_id_for_hook,
        res.clone(),
    );
    Ok(res)
}
