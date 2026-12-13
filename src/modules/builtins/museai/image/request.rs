//! Request parsing and boundary validation for Muse image generation.

use std::io;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

use super::lifecycle::{is_valid_job_id, load_image_job, ImageJobRecord};
use super::url::{
    build_image_prompt, map_size_to_aspect_ratio, normalize_image_model,
    DEFAULT_IMAGE_ASPECT_RATIO, SUPPORTED_IMAGE_ASPECT_RATIOS,
};

#[derive(Debug)]
pub struct ValidatedImageRequest {
    pub allocated_job_id: String,
    pub prompt: String,
    pub upstream_model: String,
    pub requested_model: String,
    pub aspect_ratio: String,
    pub requested_thread_id: Option<String>,
    pub existing_job: Option<ImageJobRecord>,
    pub submission_key: Option<String>,
    pub webhook: Option<crate::providers::museai::webhook::WebhookConfig>,
    pub request_json: Vec<u8>,
    pub now: u64,
}

pub fn parse_and_validate_image_request(request_body: &[u8]) -> io::Result<ValidatedImageRequest> {
    let body: serde_json::Value = if request_body.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "request body cannot be empty",
        ));
    } else {
        let non_ws: Vec<u8> = request_body
            .iter()
            .copied()
            .skip_while(u8::is_ascii_whitespace)
            .take(2)
            .collect();
        if non_ws == b"--" {
            crate::providers::museai::video::multipart::parse_multipart_form(request_body)?
        } else {
            serde_json::from_slice(request_body)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
        }
    };

    if !body.is_object() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "request body must be a JSON object",
        ));
    }

    let raw_prompt = body.get("prompt").and_then(|v| v.as_str()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "prompt is required and must be a string",
        )
    })?;
    let prompt = crate::providers::museai::media::validate_prompt_text(raw_prompt)?;

    let raw_ratio = if let Some(ratio_val) = body.get("aspect_ratio") {
        let trimmed = ratio_val
            .as_str()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "aspect_ratio must be a string")
            })?
            .trim();
        if !SUPPORTED_IMAGE_ASPECT_RATIOS.contains(&trimmed) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "unsupported aspect_ratio '{trimmed}'; supported: {}",
                    SUPPORTED_IMAGE_ASPECT_RATIOS.join(", ")
                ),
            ));
        }
        trimmed
    } else if let Some(size_val) = body.get("size") {
        let trimmed = size_val
            .as_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "size must be a string"))?
            .trim();
        map_size_to_aspect_ratio(trimmed).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported size '{trimmed}' for image aspect ratio"),
            )
        })?
    } else {
        DEFAULT_IMAGE_ASPECT_RATIO
    };

    let aspect_ratio = raw_ratio.to_string();

    let requested_model = body
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("muse-image")
        .to_string();
    let upstream_model = normalize_image_model(&requested_model).to_string();

    let submission_key = body
        .get("submission_key")
        .or_else(|| body.get("idempotency_key"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.len() > 256 {
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "submission_key exceeds maximum length of 256",
                ))
            } else {
                Ok(s.to_string())
            }
        })
        .transpose()?;

    let allocated_job_id = if let Some(id_val) = body.get("id").and_then(|v| v.as_str()) {
        let trimmed = id_val.trim();
        if !is_valid_job_id(trimmed) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid 'id' parameter; must contain only alphanumeric characters, '-', or '_', max 128 chars",
            ));
        }
        trimmed.to_string()
    } else {
        format!("image-{}", Uuid::new_v4())
    };

    let attachments = crate::providers::museai::video::parse_and_validate_attachments(&body)?;
    let negative_prompt = crate::providers::museai::video::extract_negative_prompt(&body)?;
    let webhook = crate::providers::museai::webhook::extract_webhook_config(&body)?;
    let mut full_prompt = build_image_prompt(&upstream_model, &prompt, &aspect_ratio);
    if !attachments.is_empty() {
        full_prompt.push_str(
            " Use the attached reference image(s) from workspace/your_files/ to guide the generation.",
        );
    }
    if let Some(ref neg) = negative_prompt {
        full_prompt.push_str(&format!(" Avoid: {neg}."));
    }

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
            .map(|(i, att)| crate::providers::museai::video::build_attachment_item(i, att))
            .collect();
        request_val["attachment_items"] = serde_json::Value::Array(items);
    }

    let requested_thread_id = crate::providers::museai::chat::extract_thread_id(request_body)?;
    if let Some(ref tid) = requested_thread_id {
        request_val["thread_id"] = serde_json::Value::String(tid.clone());
    }

    let request_json = serde_json::to_vec(&request_val)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let existing_job = load_image_job(&allocated_job_id).ok();

    Ok(ValidatedImageRequest {
        allocated_job_id,
        prompt,
        upstream_model,
        requested_model,
        aspect_ratio,
        requested_thread_id,
        existing_job,
        submission_key,
        webhook,
        request_json,
        now,
    })
}
