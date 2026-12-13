//! HTTP route handlers for Muse AI Video generation, status polling, and content streaming.

use crate::config::Config;
use crate::providers::museai::accounts::MuseAccountPool;
use crate::providers::museai::queue::MuseJobQueue;
use crate::providers::museai::video::{
    create_video_with_pool, submit_video, submit_video_with_pool,
};
use crate::providers::museai::MuseApprovalRequired;
use std::io::{self, Write};
use std::net::TcpStream;
use std::sync::Arc;

fn is_truthy_flag(val: &str) -> bool {
    val.is_empty()
        || val.eq_ignore_ascii_case("true")
        || val == "1"
        || val.eq_ignore_ascii_case("yes")
}

fn is_falsy_flag(val: &str) -> bool {
    val.eq_ignore_ascii_case("false") || val == "0" || val.eq_ignore_ascii_case("no")
}

fn query_signals_explicit_async(query: &str) -> bool {
    for param in query.split('&') {
        let mut parts = param.split('=');
        let key = parts.next().unwrap_or("").trim();
        let val = parts.next().unwrap_or("").trim();
        if key.eq_ignore_ascii_case("async") && is_truthy_flag(val) {
            return true;
        }
        if (key.eq_ignore_ascii_case("wait") || key.eq_ignore_ascii_case("sync"))
            && is_falsy_flag(val)
        {
            return true;
        }
    }
    false
}

fn body_signals_explicit_async(body: &[u8]) -> bool {
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    if let Some(async_val) = json.get("async") {
        if async_val.as_bool() == Some(true)
            || async_val
                .as_str()
                .map(|s| is_truthy_flag(s.trim()))
                .unwrap_or(false)
        {
            return true;
        }
    }
    if let Some(wait_val) = json.get("wait").or_else(|| json.get("sync")) {
        if wait_val.as_bool() == Some(false)
            || wait_val
                .as_str()
                .map(|s| is_falsy_flag(s.trim()))
                .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

fn query_signals_explicit_sync(query: &str) -> bool {
    for param in query.split('&') {
        let mut parts = param.split('=');
        let key = parts.next().unwrap_or("").trim();
        let val = parts.next().unwrap_or("").trim();
        if (key.eq_ignore_ascii_case("wait") || key.eq_ignore_ascii_case("sync"))
            && is_truthy_flag(val)
        {
            return true;
        }
    }
    false
}

fn headers_signal_sync(headers: &[(String, String)]) -> bool {
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("prefer") {
            let lower = v.to_ascii_lowercase();
            if lower.contains("respond-async=false") || lower.contains("wait") {
                return true;
            }
        }
        if k.eq_ignore_ascii_case("x-wait") || k.eq_ignore_ascii_case("x-sync") {
            let lower = v.trim().to_ascii_lowercase();
            if !lower.is_empty() && is_truthy_flag(&lower) {
                return true;
            }
        }
        if k.eq_ignore_ascii_case("user-agent") && v.to_ascii_lowercase().starts_with("curl/") {
            return true;
        }
    }
    false
}

fn body_signals_explicit_sync(body: &[u8]) -> bool {
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    if let Some(wait_val) = json.get("wait").or_else(|| json.get("sync")) {
        return wait_val.as_bool() == Some(true)
            || wait_val
                .as_str()
                .map(|s| is_truthy_flag(s.trim()))
                .unwrap_or(false);
    }
    false
}

pub fn is_sync_requested(path: &str, headers: &[(String, String)], body: &[u8]) -> bool {
    let query = path.split('?').nth(1).unwrap_or("");
    if query_signals_explicit_async(query) || body_signals_explicit_async(body) {
        return false;
    }
    if query_signals_explicit_sync(query)
        || headers_signal_sync(headers)
        || body_signals_explicit_sync(body)
    {
        return true;
    }
    false
}

pub fn handle_create_video(
    client: &mut TcpStream,
    request_body: &[u8],
    config: &Config,
) -> io::Result<()> {
    let wait = is_sync_requested("", &[], request_body);
    handle_create_video_internal(client, request_body, config, wait, "http", None, None, None)
}

pub fn handle_create_video_request(
    client: &mut TcpStream,
    request: &crate::http::Request,
    config: &Config,
) -> io::Result<()> {
    let host = crate::providers::museai::image::handlers::sanitize_host_header(
        crate::http::header_value(&request.headers, "host"),
    );
    let scheme =
        crate::providers::museai::image::handlers::detect_external_scheme(&request.headers);
    let wait = is_sync_requested(&request.path, &request.headers, &request.body);
    handle_create_video_internal(
        client,
        &request.body,
        config,
        wait,
        scheme,
        host,
        None,
        None,
    )
}

pub fn handle_create_video_request_with_pool(
    client: &mut TcpStream,
    request: &crate::http::Request,
    config: &Config,
    pool: Option<Arc<MuseAccountPool>>,
    queue: Option<&MuseJobQueue>,
) -> io::Result<()> {
    let host = crate::providers::museai::image::handlers::sanitize_host_header(
        crate::http::header_value(&request.headers, "host"),
    );
    let scheme =
        crate::providers::museai::image::handlers::detect_external_scheme(&request.headers);
    let wait = is_sync_requested(&request.path, &request.headers, &request.body);
    handle_create_video_internal(
        client,
        &request.body,
        config,
        wait,
        scheme,
        host,
        pool,
        queue,
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_create_video_internal(
    client: &mut TcpStream,
    request_body: &[u8],
    config: &Config,
    wait: bool,
    scheme: &str,
    host: Option<&str>,
    pool: Option<Arc<MuseAccountPool>>,
    queue: Option<&MuseJobQueue>,
) -> io::Result<()> {
    if wait {
        let _ = client.set_write_timeout(Some(std::time::Duration::from_secs(360)));
    }

    let result = if wait {
        if pool.is_some() {
            create_video_with_pool(request_body, config, pool)
        } else {
            crate::providers::museai::video::create_video(request_body, config)
        }
    } else if pool.is_some() || queue.is_some() {
        submit_video_with_pool(request_body, config, pool, queue)
    } else {
        submit_video(request_body, config)
    };

    match result {
        Ok(mut result_json) => {
            if let Some(host_str) = host {
                if let Some(v_url) = result_json.get("video_url").and_then(|u| u.as_str()) {
                    if v_url.starts_with('/') {
                        let full = format!("{scheme}://{host_str}{v_url}");
                        result_json["full_video_url"] = serde_json::Value::String(full);
                    } else if !v_url.is_empty() {
                        result_json["full_video_url"] =
                            serde_json::Value::String(v_url.to_string());
                    }
                }
                if let Some(t_url) = result_json
                    .get("thumbnail_url")
                    .and_then(|u| u.as_str())
                    .map(str::to_string)
                {
                    if t_url.starts_with('/') {
                        result_json["full_thumbnail_url"] =
                            serde_json::Value::String(format!("{scheme}://{host_str}{t_url}"));
                    }
                }
            }
            let response_str = serde_json::to_string(&result_json)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            crate::http::write_json_ok(client, &response_str)?;
            client.flush()
        }
        Err(e) => {
            if e.get_ref()
                .and_then(|e| e.downcast_ref::<MuseApprovalRequired>())
                .is_some()
            {
                return crate::http::write_error(
                    client,
                    409,
                    "Conflict",
                    &format!(
                        "Failed to create video: a scoped Muse permission approval is pending; grant it in the browser and retry. Details: {}",
                        e
                    ),
                );
            }
            let (status_code, error_type) = crate::http::io_error_to_http_status(e.kind());
            crate::http::write_error(
                client,
                status_code,
                error_type,
                &format!("Failed to create video: {}", e),
            )
        }
    }
}

pub fn handle_update_video_prompt(
    client: &mut TcpStream,
    job_id: &str,
    request_body: &[u8],
) -> io::Result<()> {
    let body: serde_json::Value = match serde_json::from_slice(request_body) {
        Ok(v) => v,
        Err(e) => {
            return crate::http::write_error(
                client,
                400,
                "Bad Request",
                &format!("Invalid JSON payload: {e}"),
            );
        }
    };

    let prompt = match body.get("prompt").and_then(|v| v.as_str()) {
        Some(p) if !p.trim().is_empty() => p.trim(),
        _ => {
            return crate::http::write_error(
                client,
                400,
                "Bad Request",
                "missing or empty 'prompt' field",
            );
        }
    };

    match crate::providers::museai::lifecycle::update_job_prompt(job_id, prompt) {
        Ok(record) => {
            let response = serde_json::json!({
                "id": record.job_id,
                "object": "video.generation",
                "updated_at": record.last_activity_at,
                "prompt": record.prompt,
                "status": "updated"
            });
            let response_str = serde_json::to_string(&response)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            crate::http::write_json_ok(client, &response_str)?;
            client.flush()
        }
        Err(e) => write_video_job_lookup_error(client, e),
    }
}

pub fn handle_get_video(client: &mut TcpStream, job_id: &str) -> io::Result<()> {
    handle_get_video_with_host(client, job_id, "http", None, false)
}

pub fn handle_get_video_request(
    client: &mut TcpStream,
    job_id: &str,
    request: &crate::http::Request,
) -> io::Result<()> {
    let host = crate::providers::museai::image::handlers::sanitize_host_header(
        crate::http::header_value(&request.headers, "host"),
    );
    let scheme =
        crate::providers::museai::image::handlers::detect_external_scheme(&request.headers);
    let is_head = request.method.eq_ignore_ascii_case("head");
    handle_get_video_with_host(client, job_id, scheme, host, is_head)
}

fn handle_get_video_with_host(
    client: &mut TcpStream,
    job_id: &str,
    scheme: &str,
    host: Option<&str>,
    is_head: bool,
) -> io::Result<()> {
    match crate::providers::museai::lifecycle::load_video_job(job_id) {
        Ok(record) => {
            let mut status = record.status.as_str();
            let mut video_url = record.video_url.as_str();
            let mut output_verified = record.output_verified;
            let mut media_validated = record.media_validated;
            let mut error_code = "VIDEO_GENERATION_FAILED";
            let mut error_msg: Option<String> = record
                .error
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(crate::providers::museai::media::sanitize_api_error);

            if status == "completed"
                && !crate::providers::museai::media::is_valid_video_output_url(video_url)
            {
                status = "failed";
                video_url = "";
                output_verified = false;
                media_validated = false;
                error_code = "VIDEO_OUTPUT_CONTRACT_VIOLATION";
                if error_msg.is_none() {
                    error_msg = Some(
                        "Video output contract violation: completed job missing valid video URL"
                            .to_string(),
                    );
                }
            } else if status == "failed" {
                video_url = "";
                output_verified = false;
                media_validated = false;
                if error_msg.is_none() {
                    error_msg = Some("Video generation failed".to_string());
                }
            }

            let mut response = serde_json::json!({
                "id": record.job_id,
                "object": "video.generation",
                "created": record.created_at,
                "provider": "muse_chat",
                "status": status,
                "approval_status": record.approval_status,
                "approval_id": record.approval_id,
                "output_verified": output_verified,
                "media_validated": media_validated,
                "video_url": video_url,
                "prompt": record.prompt,
                "model": record.model,
                "requested_model": record.requested_model,
                "aspect_ratio": record.aspect_ratio,
                "duration": record.duration,
                "thread_id": record.thread_id,
                "revisions": record.revisions,
                "last_activity_at": record.last_activity_at,
            });
            if status == "completed" || status == "artifact_reported" {
                super::response::enrich_video_json_with_telegram_metadata(&record, &mut response);
            }
            if let Some(host_str) = host {
                if video_url.starts_with('/') {
                    let full = format!("{scheme}://{host_str}{video_url}");
                    response["full_video_url"] = serde_json::Value::String(full);
                } else if !video_url.is_empty() {
                    response["full_video_url"] = serde_json::Value::String(video_url.to_string());
                }
                if let Some(t_url) = response
                    .get("thumbnail_url")
                    .and_then(|u| u.as_str())
                    .map(str::to_string)
                {
                    if t_url.starts_with('/') {
                        response["full_thumbnail_url"] =
                            serde_json::Value::String(format!("{scheme}://{host_str}{t_url}"));
                    }
                }
            }
            if let Some(ref err) = error_msg {
                response["error"] = serde_json::json!({
                    "message": err,
                    "code": error_code
                });
                response["error_message"] = serde_json::Value::String(err.clone());
            }
            super::scenes::enrich_video_response_with_scenes(&record.job_id, &mut response);
            let response_str = serde_json::to_string(&response)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response_str.len()
            );
            client.write_all(header.as_bytes())?;
            if !is_head {
                client.write_all(response_str.as_bytes())?;
            }
            client.flush()
        }
        Err(e) => write_video_job_lookup_error(client, e),
    }
}

pub fn handle_get_video_content(
    client: &mut TcpStream,
    job_id: &str,
    request: &crate::http::Request,
) -> io::Result<()> {
    if !crate::providers::museai::lifecycle::is_valid_job_id(job_id) {
        return crate::http::write_error(client, 400, "Bad Request", "Invalid job id");
    }
    let clean_req_path = request.path.split('?').next().unwrap_or(&request.path);
    let is_download = clean_req_path.ends_with("/download");
    let is_head = request.method.eq_ignore_ascii_case("head");

    let _ = client.set_write_timeout(Some(std::time::Duration::from_secs(300)));
    if let Ok(path) = crate::providers::museai::video::media::checked_video_media_path(job_id) {
        if path.is_file() {
            let range_header = crate::http::header_value(&request.headers, "range");
            let disposition = if is_download {
                format!("attachment; filename=\"{job_id}.mp4\"")
            } else {
                format!("inline; filename=\"{job_id}.mp4\"")
            };
            match crate::providers::museai::media::stream_media_file(
                client,
                &path,
                "video/mp4",
                &disposition,
                range_header,
                is_head,
            ) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }

    if let Ok(record) = crate::providers::museai::lifecycle::load_video_job(job_id) {
        if !record.video_url.is_empty()
            && (record.video_url.starts_with("https://") || record.video_url.starts_with("http://"))
            && !record.video_url.contains(['\r', '\n'])
        {
            let header = format!(
                "HTTP/1.1 302 Found\r\nLocation: {}\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                record.video_url
            );
            client.write_all(header.as_bytes())?;
            return client.flush();
        }
    }

    crate::http::write_error(
        client,
        404,
        "Not Found",
        &format!("video content not found for job: {job_id}"),
    )
}

fn write_video_job_lookup_error(client: &mut TcpStream, e: io::Error) -> io::Result<()> {
    match e.kind() {
        io::ErrorKind::NotFound => crate::http::write_error(
            client,
            404,
            "Not Found",
            &format!("video job not found: {e}"),
        ),
        io::ErrorKind::InvalidInput => {
            crate::http::write_error(client, 400, "Bad Request", &format!("invalid job id: {e}"))
        }
        _ => crate::http::write_error(client, 500, "Internal Server Error", &e.to_string()),
    }
}

/// Serves or lazily extracts a Telegram-ready JPEG thumbnail (`<= 320px`, `< 200 KB`) for `job_id`.
pub fn handle_get_video_thumbnail(
    client: &mut TcpStream,
    job_id: &str,
    request: &crate::http::Request,
) -> io::Result<()> {
    if !crate::providers::museai::lifecycle::is_valid_job_id(job_id) {
        return crate::http::write_error(client, 400, "Bad Request", "Invalid job id");
    }
    let _ = client.set_write_timeout(Some(std::time::Duration::from_secs(60)));
    let video_path = crate::providers::museai::video::media::checked_video_media_path(job_id)?;
    if !video_path.is_file() {
        return crate::http::write_error(
            client,
            404,
            "Not Found",
            "Local video file not available for thumbnail extraction",
        );
    }
    let thumb_path = video_path.with_extension("thumb.jpg");
    let ready_thumb = crate::providers::museai::video::ffmpeg::ensure_video_thumbnail_jpeg(
        &video_path,
        &thumb_path,
    )?;
    let is_head = request.method.eq_ignore_ascii_case("head");
    let range_header = crate::http::header_value(&request.headers, "range");
    let disposition = format!("inline; filename=\"{job_id}-thumb.jpg\"");
    crate::providers::museai::media::stream_media_file(
        client,
        &ready_thumb,
        "image/jpeg",
        &disposition,
        range_header,
        is_head,
    )
}
