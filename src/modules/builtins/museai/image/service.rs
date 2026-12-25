//! Muse image generation application service.

use crate::config::Config;
use crate::providers::museai::accounts::MuseAccountPool;
use crate::providers::museai::chat::{
    request_museai_chat_completion, request_museai_chat_completion_with_pool, ArtifactWait,
};
use crate::providers::museai::queue::{global_muse_job_queue, MuseJobQueue};
use std::io;
use std::sync::Arc;

use super::lifecycle::{
    is_image_reservation_abandoned, load_image_job, mark_image_reservation_abandoned,
    register_active_image_job, reserve_image_job, start_image_job_activity_heartbeat,
    try_claim_retryable_image_job, update_image_job, update_image_job_with_thread, ImageJobRecord,
};
pub use super::request::{parse_and_validate_image_request, ValidatedImageRequest};
use super::url::extract_image_url_from_text;

fn create_init_job_record(req: &ValidatedImageRequest) -> ImageJobRecord {
    ImageJobRecord {
        job_id: req.allocated_job_id.clone(),
        owner_id: "default-owner".to_string(),
        model: req.upstream_model.clone(),
        requested_model: req.requested_model.clone(),
        prompt: req.prompt.clone(),
        aspect_ratio: req.aspect_ratio.clone(),
        thread_id: None,
        requested_thread_id: req.requested_thread_id.clone(),
        created_at: req.now,
        last_activity_at: req.now,
        status: "submitting".to_string(),
        media_validated: false,
        output_verified: false,
        image_url: String::new(),
        submission_key: req.submission_key.clone(),
        error: None,
    }
}

const MAX_REMOTE_IMAGE_BYTES: u64 = 25 * 1024 * 1024;

pub fn download_remote_image_bytes_capped(
    raw_url: &str,
    proxy: Option<&str>,
    max_bytes: u64,
) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let agent = crate::providers::museai::transport::ureq_agent_no_redirect_with_timeout(
        raw_url,
        proxy,
        std::time::Duration::from_secs(45),
    )
    .ok()?;
    let resp = agent.get(raw_url).call().ok()?;
    let mut reader = resp
        .into_body()
        .into_reader()
        .take(max_bytes.saturating_add(1));
    let mut buf = Vec::new();
    if reader.read_to_end(&mut buf).is_err() || buf.is_empty() || (buf.len() as u64) > max_bytes {
        return None;
    }
    crate::providers::museai::video::sniff_image_magic_mime(&buf)?;
    Some(buf)
}

fn download_remote_image_bytes(raw_url: &str, proxy: Option<&str>) -> Option<Vec<u8>> {
    download_remote_image_bytes_capped(raw_url, proxy, MAX_REMOTE_IMAGE_BYTES)
}

fn try_cache_remote_image(raw_url: &str, job_id: &str, config: &Config) -> bool {
    if !raw_url.starts_with("https://") || !super::url::is_supported_image_url(raw_url) {
        return false;
    }
    let direct_first = !std::env::var("GW_MUSEAI_MEDIA_BYPASS_PROXY")
        .ok()
        .is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        });
    let mut media_cfg = config.clone();
    let static_ok = crate::providers::museai::chat::apply_static_media_proxy(
        &mut media_cfg,
        ArtifactWait::Image,
    )
    .is_ok();
    let proxy = (static_ok && !media_cfg.museai_proxy_url.trim().is_empty())
        .then_some(media_cfg.museai_proxy_url.as_str());
    let bytes = if proxy.is_some() && direct_first {
        download_remote_image_bytes(raw_url, None)
            .or_else(|| download_remote_image_bytes(raw_url, proxy))
    } else {
        download_remote_image_bytes(raw_url, proxy)
    };
    let Some(bytes) = bytes else {
        return false;
    };
    let ext = crate::providers::museai::video::sniff_image_magic_ext(&bytes).unwrap_or("png");
    super::media::save_image_media(job_id, &bytes, ext).is_ok()
}

fn validate_existing_image_params_match(
    req: &ValidatedImageRequest,
    existing: &ImageJobRecord,
) -> io::Result<()> {
    if (!existing.prompt.is_empty() && existing.prompt != req.prompt)
        || existing.requested_model != req.requested_model
        || existing.aspect_ratio != req.aspect_ratio
        || existing.requested_thread_id != req.requested_thread_id
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "submission_key or id already belongs to job '{}' with different prompt, model, aspect_ratio, or thread_id",
                existing.job_id
            ),
        ));
    }
    Ok(())
}

fn resume_existing_retryable_job(
    req: &mut ValidatedImageRequest,
    existing: &ImageJobRecord,
    allow_existing_in_flight: bool,
) -> io::Result<Option<serde_json::Value>> {
    validate_existing_image_params_match(req, existing)?;
    if let Some(current) = try_claim_retryable_image_job(&existing.job_id)? {
        validate_existing_image_params_match(req, &current)?;
        if (current.status == "completed" && !current.image_url.is_empty())
            || (allow_existing_in_flight
                && matches!(current.status.as_str(), "submitting" | "processing"))
        {
            return Ok(Some(image_job_response(&current)));
        }
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "image generation already in progress (status={})",
                current.status
            ),
        ));
    }
    req.allocated_job_id = existing.job_id.clone();
    req.now = existing.created_at;
    if let Ok(mut val) = serde_json::from_slice::<serde_json::Value>(&req.request_json) {
        val["job_id"] = serde_json::Value::String(existing.job_id.clone());
        if let Ok(updated_json) = serde_json::to_vec(&val) {
            req.request_json = updated_json;
        }
    }
    Ok(None)
}

fn resolve_existing_image_job(
    req: &mut ValidatedImageRequest,
    existing: &ImageJobRecord,
    allow_existing_in_flight: bool,
) -> io::Result<Option<serde_json::Value>> {
    validate_existing_image_params_match(req, existing)?;
    if existing.status == "completed" && !existing.image_url.is_empty() {
        return Ok(Some(image_job_response(existing)));
    }
    if matches!(
        existing.status.as_str(),
        "approval_required" | "failed" | "submission_unknown"
    ) || (matches!(existing.status.as_str(), "submitting" | "processing")
        && is_image_reservation_abandoned(&existing.job_id))
    {
        return resume_existing_retryable_job(req, existing, allow_existing_in_flight);
    }
    if allow_existing_in_flight && matches!(existing.status.as_str(), "submitting" | "processing") {
        return Ok(Some(image_job_response(existing)));
    }
    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        format!(
            "image generation already in progress (status={})",
            existing.status
        ),
    ))
}

fn check_or_reserve_image_job(
    req: &mut ValidatedImageRequest,
    allow_existing_in_flight: bool,
) -> io::Result<Option<serde_json::Value>> {
    if let Some(existing) = req.existing_job.clone() {
        return resolve_existing_image_job(req, &existing, allow_existing_in_flight);
    }

    let init_record = create_init_job_record(req);
    if let Some(existing) = reserve_image_job(&init_record)? {
        return resolve_existing_image_job(req, &existing, allow_existing_in_flight);
    }
    Ok(None)
}

pub fn create_image(request_body: &[u8], config: &Config) -> io::Result<serde_json::Value> {
    create_image_with_completion(request_body, config, request_museai_chat_completion)
}

pub fn create_image_with_pool(
    request_body: &[u8],
    config: &Config,
    pool: Option<Arc<MuseAccountPool>>,
) -> io::Result<serde_json::Value> {
    create_image_with_completion(request_body, config, move |body, cfg, wait| {
        request_museai_chat_completion_with_pool(body, cfg, wait, pool.as_deref())
    })
}

pub fn create_image_with_completion<F>(
    request_body: &[u8],
    config: &Config,
    request_completion: F,
) -> io::Result<serde_json::Value>
where
    F: Fn(&[u8], &Config, ArtifactWait) -> io::Result<String>,
{
    let mut req = parse_and_validate_image_request(request_body)?;
    if let Some(cached) = check_or_reserve_image_job(&mut req, false)? {
        return Ok(cached);
    }

    let _active_guard = register_active_image_job(&req.allocated_job_id);
    finish_image_request(req, config, request_completion)
}

pub fn submit_image(request_body: &[u8], config: &Config) -> io::Result<serde_json::Value> {
    submit_image_with_completion(request_body, config, request_museai_chat_completion)
}

pub fn submit_image_with_pool(
    request_body: &[u8],
    config: &Config,
    pool: Option<Arc<MuseAccountPool>>,
    queue: Option<&MuseJobQueue>,
) -> io::Result<serde_json::Value> {
    submit_image_with_completion_and_queue(request_body, config, queue, move |body, cfg, wait| {
        request_museai_chat_completion_with_pool(body, cfg, wait, pool.as_deref())
    })
}

pub fn submit_image_with_completion<F>(
    request_body: &[u8],
    config: &Config,
    request_completion: F,
) -> io::Result<serde_json::Value>
where
    F: Fn(&[u8], &Config, ArtifactWait) -> io::Result<String> + Send + Sync + 'static,
{
    submit_image_with_completion_and_queue(request_body, config, None, request_completion)
}

pub fn submit_image_with_completion_and_queue<F>(
    request_body: &[u8],
    config: &Config,
    queue: Option<&MuseJobQueue>,
    request_completion: F,
) -> io::Result<serde_json::Value>
where
    F: Fn(&[u8], &Config, ArtifactWait) -> io::Result<String> + Send + Sync + 'static,
{
    let mut req = parse_and_validate_image_request(request_body)?;
    if let Some(cached) = check_or_reserve_image_job(&mut req, true)? {
        return Ok(cached);
    }

    let active_guard = register_active_image_job(&req.allocated_job_id);

    crate::runtime::logger::log_message(
        "INFO",
        "museai_image",
        &format!(
            "Reserved and queued image job {} for prompt '{}' (ratio={})",
            req.allocated_job_id, req.prompt, req.aspect_ratio
        ),
    );

    let response = serde_json::json!({
        "id": req.allocated_job_id,
        "object": "image.generation",
        "created": req.now,
        "provider": "muse_chat",
        "resolved_provider": "muse_chat",
        "requested_model": req.requested_model,
        "resolved_model": req.upstream_model,
        "model": req.upstream_model,
        "prompt": req.prompt,
        "aspect_ratio": req.aspect_ratio,
        "requested_aspect_ratio": req.aspect_ratio,
        "status": "submitting",
        "image_url": "",
        "data": []
    });

    let job_id_for_err = req.allocated_job_id.clone();
    let config_clone = config.clone();
    let enqueue_task = move || {
        let _active_guard = active_guard;
        if let Err(exec_err) = finish_image_request(req, &config_clone, request_completion) {
            crate::runtime::logger::log_message(
                "ERROR",
                "museai_image",
                &format!("Queued image job failed: {exec_err}"),
            );
        }
    };
    let enqueue_res = match queue {
        Some(q) => q.enqueue(enqueue_task),
        None => global_muse_job_queue().enqueue(enqueue_task),
    };
    if let Err(err) = enqueue_res {
        if let Err(update_err) =
            update_image_job(&job_id_for_err, "failed", None, Some(&err.to_string()))
        {
            crate::runtime::logger::log_message(
                "WARN",
                "museai_image",
                &format!(
                    "Failed to mark unqueued image job {job_id_for_err} as failed ({update_err}); reclaiming reservation"
                ),
            );
            mark_image_reservation_abandoned(&job_id_for_err);
        }
        return Err(err);
    }

    Ok(response)
}

fn finish_image_request<F>(
    req: ValidatedImageRequest,
    config: &Config,
    request_completion: F,
) -> io::Result<serde_json::Value>
where
    F: Fn(&[u8], &Config, ArtifactWait) -> io::Result<String>,
{
    let _activity_hb = start_image_job_activity_heartbeat(&req.allocated_job_id);
    let _ = update_image_job(&req.allocated_job_id, "processing", None, None);

    let completion = match request_completion(&req.request_json, config, ArtifactWait::Image) {
        Ok(c) => c,
        Err(e) => {
            crate::runtime::logger::log_message(
                "ERROR",
                "museai_image",
                &format!(
                    "Image generation request failed for job {}: {e}",
                    req.allocated_job_id
                ),
            );
            let status = if e
                .get_ref()
                .and_then(|err| {
                    err.downcast_ref::<crate::providers::museai::MuseApprovalRequired>()
                })
                .is_some()
            {
                "approval_required"
            } else {
                "failed"
            };
            let err_msg = e.to_string();
            let _ = update_image_job(&req.allocated_job_id, status, None, Some(&err_msg));
            crate::providers::museai::webhook::dispatch_webhook_async(
                req.webhook.as_ref(),
                "image.failed",
                &req.allocated_job_id,
                serde_json::json!({
                    "id": req.allocated_job_id,
                    "object": "image.generation",
                    "status": status,
                    "error": err_msg
                }),
            );
            return Err(e);
        }
    };

    let (content, thread_id) =
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&completion) {
            let content = json
                .get("choices")
                .and_then(|c| c.as_array())
                .and_then(|a| a.first())
                .and_then(|c| c.get("message"))
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_str())
                .unwrap_or("")
                .to_string();
            let thread_id = json
                .get("thread_id")
                .or_else(|| json.get("session_id"))
                .and_then(|t| t.as_str())
                .map(str::to_string);
            (content, thread_id)
        } else {
            (completion.clone(), None)
        };

    let raw_image_url = extract_image_url_from_text(&content);
    if raw_image_url.is_empty() {
        let is_quota = crate::providers::museai::chat::is_muse_quota_or_rate_limit_text(&content);
        let failure_string = if is_quota {
            let reason = crate::providers::museai::chat::summarize_muse_assistant_reason(&content);
            if reason.is_empty() {
                "Muse account quota or rate limit reached during image generation".to_string()
            } else {
                format!(
                    "Muse account quota or rate limit reached during image generation: {reason}"
                )
            }
        } else if crate::providers::museai::image::explicit_image_refusal(&content) {
            "Muse image generation was declined by Muse".to_string()
        } else {
            "Muse image generation completed without a supported public HTTPS artifact".to_string()
        };
        let failure_message = failure_string.as_str();
        let safe_snippet = content
            .char_indices()
            .nth(500)
            .map_or(content.as_str(), |(idx, _)| &content[..idx]);
        crate::runtime::logger::log_message(
            "WARN",
            "museai_image",
            &format!(
                "Image generation returned no URL for job {}. Raw response snippet: {}",
                req.allocated_job_id, safe_snippet
            ),
        );
        let _ = update_image_job_with_thread(
            &req.allocated_job_id,
            "failed",
            None,
            thread_id.as_deref(),
            Some(failure_message),
        );
        crate::providers::museai::webhook::dispatch_webhook_async(
            req.webhook.as_ref(),
            "image.failed",
            &req.allocated_job_id,
            serde_json::json!({
                "id": req.allocated_job_id,
                "object": "image.generation",
                "status": "failed",
                "error": failure_message
            }),
        );
        return Err(io::Error::new(
            if is_quota {
                io::ErrorKind::WouldBlock
            } else {
                io::ErrorKind::Unsupported
            },
            failure_string,
        ));
    }

    let is_vm = crate::providers::museai::media::is_vm_media_url(&raw_image_url);
    let cached_remote = !is_vm
        && (super::media::has_image_media(&req.allocated_job_id)
            || try_cache_remote_image(&raw_image_url, &req.allocated_job_id, config));
    let (image_url, media_validated) = if is_vm || cached_remote {
        let content_url = format!("/muse-ai/v1/images/{}/content", req.allocated_job_id);
        let validated = super::media::has_image_media(&req.allocated_job_id);
        (content_url, validated)
    } else {
        (raw_image_url.clone(), true)
    };

    let _ = super::lifecycle::update_image_job_full(
        &req.allocated_job_id,
        "completed",
        Some(&image_url),
        Some(media_validated),
        thread_id.as_deref(),
        None,
    );

    let record = load_image_job(&req.allocated_job_id).unwrap_or_else(|_| ImageJobRecord {
        job_id: req.allocated_job_id.clone(),
        owner_id: "default-owner".to_string(),
        model: req.upstream_model.clone(),
        requested_model: req.requested_model.clone(),
        prompt: req.prompt.clone(),
        aspect_ratio: req.aspect_ratio.clone(),
        thread_id,
        requested_thread_id: req.requested_thread_id.clone(),
        created_at: req.now,
        last_activity_at: req.now,
        status: "completed".to_string(),
        media_validated,
        output_verified: true,
        image_url: image_url.clone(),
        submission_key: req.submission_key.clone(),
        error: None,
    });

    let out = image_job_response(&record);
    crate::providers::museai::webhook::dispatch_webhook_async(
        req.webhook.as_ref(),
        "image.completed",
        &req.allocated_job_id,
        out.clone(),
    );
    Ok(out)
}

pub fn image_job_response(record: &ImageJobRecord) -> serde_json::Value {
    let mut status = record.status.as_str();
    let mut image_url = record.image_url.as_str();
    let mut output_verified = record.output_verified;
    let mut media_validated = record.media_validated;
    let mut error_msg: Option<String> = record
        .error
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(crate::providers::museai::media::sanitize_api_error);

    if status == "completed"
        && !crate::providers::museai::media::is_valid_image_output_url(image_url)
    {
        status = "failed";
        image_url = "";
        output_verified = false;
        media_validated = false;
        if error_msg.is_none() {
            error_msg = Some(
                "Image output contract violation: completed job missing valid image URL"
                    .to_string(),
            );
        }
    } else if status == "failed" {
        image_url = "";
        output_verified = false;
        media_validated = false;
        if error_msg.is_none() {
            error_msg = Some("Image generation failed".to_string());
        }
    }

    let mut data = Vec::new();
    if !image_url.is_empty() {
        data.push(serde_json::json!({
            "url": image_url
        }));
    }

    let mut response = serde_json::json!({
        "id": record.job_id,
        "object": "image.generation",
        "created": record.created_at,
        "last_activity_at": record.last_activity_at,
        "provider": "muse_chat",
        "resolved_provider": "muse_chat",
        "requested_model": record.requested_model,
        "resolved_model": record.model,
        "model": record.model,
        "prompt": record.prompt,
        "aspect_ratio": record.aspect_ratio,
        "requested_aspect_ratio": record.aspect_ratio,
        "status": status,
        "output_verified": output_verified,
        "media_validated": media_validated,
        "image_url": image_url,
        "data": data
    });
    if status == "completed" {
        if let Some(info) = super::media::probe_local_image_info(&record.job_id) {
            response["mime_type"] = serde_json::Value::String(info.mime_type);
            if let Some((w, h)) = info.dimensions {
                response["width"] = serde_json::Value::from(w);
                response["height"] = serde_json::Value::from(h);
            }
            response["file_size_bytes"] = serde_json::Value::from(info.file_size_bytes);
            response["jpeg_url"] = serde_json::Value::String(format!(
                "/muse-ai/v1/images/{}/content?format=jpg",
                record.job_id
            ));
        }
    }
    if let Some(err) = error_msg {
        response["error"] = serde_json::Value::String(err);
    }
    response
}
