//! Video generation request parsing, validation, and initialization.

use super::attachment::{
    parse_and_validate_attachments, redact_sensitive_attachment_url, VideoAttachment,
};
use super::url::{
    build_video_prompt_with_attachments, normalize_video_model, SUPPORTED_ASPECT_RATIOS,
    SUPPORTED_MODELS,
};
use crate::providers::museai::webhook::{extract_webhook_config, WebhookConfig};
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[derive(Debug)]
pub struct ValidatedVideoRequest {
    pub allocated_job_id: String,
    pub prompt: String,
    pub upstream_model: String,
    pub requested_model: String,
    pub aspect_ratio: String,
    pub duration: u64,
    pub existing_job: Option<super::super::lifecycle::VideoJobRecord>,
    pub submission_key: Option<String>,
    pub attachment: Option<VideoAttachment>,
    pub attachment_url: Option<String>,
    pub attachments: Vec<VideoAttachment>,
    pub attachment_urls: Vec<String>,
    pub negative_prompt: Option<String>,
    pub multi_scene: Option<super::scenes::MultiScenePlan>,
    pub webhook: Option<WebhookConfig>,
    pub memory_key: Option<String>,
    pub use_memory: bool,
    pub explicit_memory_requested: bool,
    pub character_bible: Option<String>,
    pub style_grade: Option<String>,
    pub camera_lens_anchor: Option<String>,
    pub voice_profile: Option<String>,
    pub request_json: Vec<u8>,
    pub now: u64,
}

fn parse_request_json(request_body: &[u8]) -> io::Result<serde_json::Value> {
    if request_body.is_empty() {
        return Ok(serde_json::json!({}));
    }

    let non_ws = request_body
        .iter()
        .copied()
        .skip_while(u8::is_ascii_whitespace)
        .take(2)
        .collect::<Vec<_>>();

    if non_ws == b"--" {
        return super::multipart::parse_multipart_form(request_body);
    }

    let val: serde_json::Value = serde_json::from_slice(request_body)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("Invalid JSON: {e}")))?;
    if !val.is_object() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "request body must be a JSON object",
        ));
    }
    Ok(val)
}

fn extract_prompt(body: &serde_json::Value) -> io::Result<String> {
    super::scenes::extract_primary_prompt(body)
}

fn load_parent_job(
    body: &serde_json::Value,
) -> io::Result<Option<super::super::lifecycle::VideoJobRecord>> {
    let parent_job_id = body
        .get("job_id")
        .or_else(|| body.get("parent_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match parent_job_id {
        Some(id) => Ok(Some(super::super::lifecycle::load_video_job(id)?)),
        None => Ok(None),
    }
}

fn extract_submission_key(body: &serde_json::Value) -> Option<String> {
    body.get("idempotency_key")
        .or_else(|| body.get("submission_key"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_optional_field(body: &serde_json::Value, key: &str) -> Option<String> {
    body.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn resolve_model(
    body: &serde_json::Value,
    existing_job: Option<&super::super::lifecycle::VideoJobRecord>,
) -> io::Result<(String, String)> {
    let requested_model = body
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| existing_job.map(|j| j.requested_model.clone()))
        .unwrap_or_else(|| "muse-video".to_string());

    if !SUPPORTED_MODELS.contains(&requested_model.as_str()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "unsupported model '{requested_model}'; supported: {}",
                SUPPORTED_MODELS.join(", ")
            ),
        ));
    }
    let upstream_model = normalize_video_model(&requested_model).to_string();
    Ok((requested_model, upstream_model))
}

fn resolve_aspect_ratio(
    body: &serde_json::Value,
    existing_job: Option<&super::super::lifecycle::VideoJobRecord>,
) -> io::Result<String> {
    let aspect_ratio = body
        .get("aspect_ratio")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| existing_job.map(|j| j.aspect_ratio.clone()))
        .unwrap_or_else(|| "16:9".to_string());

    if !SUPPORTED_ASPECT_RATIOS.contains(&aspect_ratio.as_str()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "unsupported aspect_ratio '{aspect_ratio}'; supported: {}",
                SUPPORTED_ASPECT_RATIOS.join(", ")
            ),
        ));
    }
    Ok(aspect_ratio)
}

fn resolve_duration(
    body: &serde_json::Value,
    existing_job: Option<&super::super::lifecycle::VideoJobRecord>,
) -> io::Result<u64> {
    match body.get("duration") {
        None => Ok(existing_job.map(|j| j.duration).unwrap_or(5)),
        Some(value) => {
            let parsed = value.as_u64().or_else(|| {
                value
                    .as_str()
                    .and_then(|text| text.strip_suffix('s').unwrap_or(text).parse::<u64>().ok())
            });
            let seconds = parsed.filter(|seconds| *seconds > 0).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "duration must be a positive integer",
                )
            })?;
            if seconds > crate::providers::museai::media::MAX_VIDEO_DURATION_SECS {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "duration exceeds maximum of {} seconds",
                        crate::providers::museai::media::MAX_VIDEO_DURATION_SECS
                    ),
                ));
            }
            Ok(seconds)
        }
    }
}

fn resolve_attachment_urls(
    attachments: &[VideoAttachment],
    existing_job: Option<&super::super::lifecycle::VideoJobRecord>,
) -> Vec<String> {
    let mut urls: Vec<String> = attachments
        .iter()
        .map(|a| redact_sensitive_attachment_url(a.as_reference()))
        .collect();

    if urls.is_empty() {
        if let Some(parent) = existing_job {
            if !parent.attachment_urls.is_empty() {
                urls = parent.attachment_urls.clone();
            } else if let Some(ref single) = parent.attachment_url {
                urls = vec![single.clone()];
            }
        }
    }
    urls
}

pub(crate) fn build_full_prompt(
    prompt: &str,
    upstream_model: &str,
    aspect_ratio: &str,
    duration: u64,
    attachments: &[VideoAttachment],
    existing_job: Option<&super::super::lifecycle::VideoJobRecord>,
) -> String {
    let display_refs: Vec<String> = attachments
        .iter()
        .enumerate()
        .map(|(i, a)| match a {
            VideoAttachment::DataUri { .. } => format!("<attached image {}>", i + 1),
            _ => redact_sensitive_attachment_url(a.as_reference()),
        })
        .collect();

    if let Some(parent) = existing_job {
        if !display_refs.is_empty() {
            let refs = display_refs.join(", ");
            format!(
                "Edit this existing video (source: {}) with reference images ({refs}): \"{prompt}\". Return a public Google Drive link when ready.",
                parent.video_url
            )
        } else {
            format!(
                "Edit this existing video (source: {}): \"{prompt}\". Return a public Google Drive link when ready.",
                parent.video_url
            )
        }
    } else {
        build_video_prompt_with_attachments(
            upstream_model,
            prompt,
            aspect_ratio,
            duration,
            &display_refs,
        )
    }
}

fn external_url_short_digest(url: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(url.as_bytes());
    let mut out = String::with_capacity(12);
    for b in digest.iter().take(6) {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub(crate) fn build_attachment_item(i: usize, att: &VideoAttachment) -> serde_json::Value {
    match att {
        VideoAttachment::InternalImage { job_id, path } => {
            let (ext, mime_type) = crate::providers::museai::image::find_image_media(job_id)
                .map(|(disk_path, mime)| {
                    let ext = disk_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .filter(|e| !e.is_empty())
                        .unwrap_or_else(|| crate::providers::museai::image::guess_extension(mime))
                        .to_string();
                    (ext, mime)
                })
                .unwrap_or_else(|| ("png".to_string(), "image/png"));
            let filename = format!("{job_id}.{ext}");
            let vm_path = format!("workspace/your_files/{filename}");
            serde_json::json!({
                "type": "file_ref",
                "mime_type": mime_type,
                "filename": filename,
                "path": vm_path,
                "internal_job_id": job_id,
                "internal_ref": path
            })
        }
        VideoAttachment::DataUri {
            mime_type,
            payload_base64,
            ..
        } => {
            use base64::engine::general_purpose::STANDARD as BASE64;
            use base64::Engine;

            let ext = if mime_type.contains("jpeg") || mime_type.contains("jpg") {
                "jpg"
            } else if mime_type.contains("webp") {
                "webp"
            } else {
                "png"
            };
            let staged_id = format!("img-datauri-{}", Uuid::new_v4());
            let filename = format!("{staged_id}_ref{}.{ext}", i + 1);
            let vm_path = format!("workspace/your_files/{filename}");
            if !payload_base64.is_empty() {
                if let Ok(decoded) = BASE64.decode(payload_base64.as_bytes()) {
                    if crate::providers::museai::image::save_image_media(&staged_id, &decoded, ext)
                        .is_ok()
                    {
                        return serde_json::json!({
                            "type": "file_ref",
                            "mime_type": mime_type,
                            "filename": filename,
                            "path": vm_path,
                            "internal_job_id": staged_id
                        });
                    }
                }
            }
            let data_uri = att
                .raw_data_uri()
                .unwrap_or_else(|| att.as_reference().to_string());
            serde_json::json!({
                "type": "file_ref",
                "mime_type": mime_type,
                "filename": filename,
                "path": vm_path,
                "data_uri": data_uri
            })
        }
        VideoAttachment::ExternalUrl { url } => {
            let clean_url = url.split(['?', '#']).next().unwrap_or(url);
            let raw_name = clean_url.rsplit('/').next().unwrap_or("");
            let raw_clean: String = raw_name
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
                .collect();
            let leaf = if let Some((stem, ext)) = raw_clean.rsplit_once('.') {
                let clean_ext: String = ext.chars().take(12).collect();
                if stem.is_empty()
                    || clean_ext.is_empty()
                    || raw_clean.starts_with('.')
                    || raw_clean.contains("..")
                {
                    format!("input_image_{}.png", i + 1)
                } else {
                    let max_stem = 72usize.saturating_sub(clean_ext.len() + 1).max(1);
                    let short_stem: String = stem.chars().take(max_stem).collect();
                    format!("{short_stem}.{clean_ext}")
                }
            } else {
                format!("input_image_{}.png", i + 1)
            };
            let url_digest = external_url_short_digest(url);
            let base_name = format!("ext-{url_digest}_ref{}_{leaf}", i + 1);
            let mime_type = crate::providers::museai::image::media::guess_mime_type(&base_name);
            let vm_path = format!("workspace/your_files/{base_name}");
            serde_json::json!({
                "type": "file_ref",
                "mime_type": mime_type,
                "filename": base_name,
                "path": vm_path,
                "external_url": url
            })
        }
    }
}

fn build_request_payload(
    body: &serde_json::Value,
    full_prompt: &str,
    attachments: &[VideoAttachment],
    existing_job: Option<&super::super::lifecycle::VideoJobRecord>,
    request_body: &[u8],
) -> io::Result<(String, serde_json::Value)> {
    let allocated_job_id = if let Some(id_val) = body.get("id").and_then(|v| v.as_str()) {
        let trimmed = id_val.trim();
        if !super::super::lifecycle::is_valid_job_id(trimmed) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid 'id' parameter; must contain only alphanumeric characters, '-', or '_', max 128 chars",
            ));
        }
        trimmed.to_string()
    } else {
        format!("video-{}", Uuid::new_v4())
    };

    let mut request_val = serde_json::json!({
        "model": "muse",
        "job_id": allocated_job_id,
        "messages": [
            {"role": "user", "content": full_prompt}
        ]
    });

    if !attachments.is_empty() {
        let items: Vec<serde_json::Value> = attachments
            .iter()
            .enumerate()
            .map(|(i, att)| build_attachment_item(i, att))
            .collect();
        request_val["attachment_items"] = serde_json::Value::Array(items);
    }

    if let Some(parent) = existing_job {
        if let Some(ref tid) = parent.thread_id {
            if !tid.is_empty() {
                request_val["thread_id"] = serde_json::Value::String(tid.clone());
            }
        }
    } else if let Ok(Some(tid)) = crate::providers::museai::chat::extract_thread_id(request_body) {
        request_val["thread_id"] = serde_json::Value::String(tid);
    }

    Ok((allocated_job_id, request_val))
}

pub fn parse_and_validate_video_request(request_body: &[u8]) -> io::Result<ValidatedVideoRequest> {
    let body = parse_request_json(request_body)?;
    if let Some(raw_id) = body
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !crate::providers::museai::lifecycle::is_valid_job_id(raw_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid job 'id': must be 1..=128 ASCII alphanumeric, '-', or '_' characters",
            ));
        }
    }
    let prompt = extract_prompt(&body)?;
    let existing_job = load_parent_job(&body)?;
    let submission_key = extract_submission_key(&body);
    let (requested_model, upstream_model) = resolve_model(&body, existing_job.as_ref())?;
    let aspect_ratio = resolve_aspect_ratio(&body, existing_job.as_ref())?;
    let mut duration = resolve_duration(&body, existing_job.as_ref())?;

    let attachments = parse_and_validate_attachments(&body)?;
    let attachment_urls = resolve_attachment_urls(&attachments, existing_job.as_ref());
    let attachment_url = attachment_urls.first().cloned();
    let attachment = attachments.first().cloned();
    let negative_prompt = super::url::extract_negative_prompt(&body)?;
    let webhook = extract_webhook_config(&body)?;

    let use_memory = body
        .get("use_memory")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let raw_memory_key = body
        .get("memory_key")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(raw_mk) = raw_memory_key {
        if crate::providers::museai::memory::sanitize_memory_key(raw_mk).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid 'memory_key': must be 1..=128 ASCII identifier characters",
            ));
        }
    }
    let character_bible = extract_optional_field(&body, "character_bible");
    let style_grade = extract_optional_field(&body, "style_grade");
    let camera_lens_anchor = extract_optional_field(&body, "camera_lens_anchor");
    let voice_profile = extract_optional_field(&body, "voice_profile");
    let explicit_memory_requested = raw_memory_key.is_some()
        || character_bible.is_some()
        || style_grade.is_some()
        || camera_lens_anchor.is_some()
        || voice_profile.is_some();

    let thread_hint = existing_job
        .as_ref()
        .and_then(|p| p.thread_id.as_deref())
        .or_else(|| {
            body.get("reply_thread_id")
                .or_else(|| body.get("thread_id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    let memory_key = use_memory.then(|| {
        crate::providers::museai::memory::derive_video_memory_key(
            raw_memory_key,
            thread_hint,
            &prompt,
        )
    });

    let multi_scene = if existing_job.is_none() {
        super::scenes::parse_multi_scene_plan(&body, &prompt, duration, &attachments)?
    } else {
        None
    };
    if let Some(ref plan) = multi_scene {
        duration = plan.total_duration;
    }

    let mut full_prompt = build_full_prompt(
        &prompt,
        &upstream_model,
        &aspect_ratio,
        duration,
        &attachments,
        existing_job.as_ref(),
    );
    if let Some(ref neg) = negative_prompt {
        full_prompt.push_str(&format!(" Avoid: {neg}."));
    }

    let (allocated_job_id, mut request_val) = build_request_payload(
        &body,
        &full_prompt,
        &attachments,
        existing_job.as_ref(),
        request_body,
    )?;
    request_val["duration"] = serde_json::Value::from(duration);

    let request_json = serde_json::to_vec(&request_val)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    Ok(ValidatedVideoRequest {
        allocated_job_id,
        prompt,
        upstream_model,
        requested_model,
        aspect_ratio,
        duration,
        existing_job,
        submission_key,
        attachment,
        attachment_url,
        attachments,
        attachment_urls,
        negative_prompt,
        multi_scene,
        webhook,
        memory_key,
        use_memory,
        explicit_memory_requested,
        character_bible,
        style_grade,
        camera_lens_anchor,
        voice_profile,
        request_json,
        now,
    })
}

pub fn create_init_job_record(
    req: &ValidatedVideoRequest,
) -> super::super::lifecycle::VideoJobRecord {
    super::super::lifecycle::VideoJobRecord {
        job_id: req.allocated_job_id.clone(),
        owner_id: "default-owner".to_string(),
        model: req.upstream_model.to_string(),
        requested_model: req.requested_model.clone(),
        prompt: req.prompt.clone(),
        aspect_ratio: req.aspect_ratio.clone(),
        duration: req.duration,
        thread_id: None,
        created_at: req.now,
        last_activity_at: req.now,
        pinned: false,
        status: "submitting".to_string(),
        media_validated: false,
        output_verified: false,
        video_url: String::new(),
        revisions: Vec::new(),
        approval_status: None,
        approval_id: None,
        submission_key: req.submission_key.clone(),
        last_checked_at: Some(req.now),
        attachment_url: req.attachment_url.clone(),
        attachment_urls: req.attachment_urls.clone(),
        error: None,
    }
}
