use crate::providers::museai::noise::MuseNoiseSession;
use crate::providers::museai::protocol::{Header, ServiceFrameKind, SERVICE_DAEMON};
use crate::providers::museai::transport::MuseWebSocket;
use std::fs;
use std::io;
use std::path::PathBuf;

pub const DEFAULT_MEDIA_DIR: &str = ".gw_state/media";

pub fn media_dir() -> PathBuf {
    std::env::var("GW_STATE_DIR")
        .map(|s| PathBuf::from(s).join("media"))
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_MEDIA_DIR))
}

pub fn checked_video_media_path(job_id: &str) -> io::Result<PathBuf> {
    if !crate::providers::museai::lifecycle::is_valid_job_id(job_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid job id",
        ));
    }
    Ok(media_dir().join(format!("{job_id}.mp4")))
}

pub fn video_media_path(job_id: &str) -> PathBuf {
    let safe_id: String = if crate::providers::museai::lifecycle::is_valid_job_id(job_id) {
        job_id.to_string()
    } else {
        job_id
            .chars()
            .take(128)
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let final_id = if safe_id.is_empty() {
        "_invalid"
    } else {
        &safe_id
    };
    media_dir().join(format!("{final_id}.mp4"))
}

pub fn has_video_media(job_id: &str) -> bool {
    let Ok(p) = checked_video_media_path(job_id) else {
        return false;
    };
    p.is_file()
}

pub fn save_video_media(job_id: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    let final_path = checked_video_media_path(job_id)?;
    let dir = media_dir();
    fs::create_dir_all(&dir)?;
    let tmp_path = dir.join(format!(".tmp-{}-{}", job_id, uuid::Uuid::new_v4()));
    fs::write(&tmp_path, bytes)?;
    if let Err(e) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(final_path)
}

pub fn load_video_media(job_id: &str) -> io::Result<Vec<u8>> {
    fs::read(checked_video_media_path(job_id)?)
}

pub fn stream_vm_media_over_noise(
    socket: &mut MuseWebSocket,
    noise: &mut MuseNoiseSession,
    stream_id: u64,
    workspace_path: &str,
    writer: &mut dyn std::io::Write,
) -> io::Result<u64> {
    let clean_path = workspace_path.trim_start_matches('/');
    let encoded_path = clean_path
        .split('/')
        .map(|segment| {
            let mut s = String::new();
            for b in segment.bytes() {
                if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~' {
                    s.push(b as char);
                } else if b == b' ' {
                    s.push_str("%20");
                } else {
                    use std::fmt::Write;
                    let _ = write!(s, "%{:02X}", b);
                }
            }
            s
        })
        .collect::<Vec<_>>()
        .join("/");
    let raw_request_path = format!("/fs/raw/{encoded_path}");
    let headers = vec![
        Header {
            key: "x-app-id".into(),
            value: "hatch-web".into(),
        },
        Header {
            key: "x-request-id".into(),
            value: uuid::Uuid::new_v4().to_string(),
        },
        Header {
            key: "Accept".into(),
            value: "*/*".into(),
        },
    ];
    socket.send_encrypted_service_request(
        noise,
        SERVICE_DAEMON,
        stream_id,
        "GET",
        &raw_request_path,
        &headers,
        &[],
    )?;

    let mut total_bytes: u64 = 0;
    loop {
        let frame = socket.read_encrypted_service_frame(noise)?;
        if frame.stream_id != stream_id {
            continue;
        }
        match frame.kind {
            ServiceFrameKind::Response {
                status,
                body: initial_body,
                end_body,
                ..
            } => {
                if status != 200 {
                    return Err(io::Error::other(format!(
                        "fs.raw returned HTTP status {status}"
                    )));
                }
                if !initial_body.is_empty() {
                    writer.write_all(&initial_body)?;
                    total_bytes += initial_body.len() as u64;
                }
                if end_body {
                    break;
                }
            }
            ServiceFrameKind::BodyChunk { data, end_body } => {
                if !data.is_empty() {
                    writer.write_all(&data)?;
                    total_bytes += data.len() as u64;
                }
                if end_body {
                    break;
                }
            }
            ServiceFrameKind::Reset { code, reason } => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    format!("fs.raw reset stream with code {code}: {reason}"),
                ));
            }
        }
    }
    writer.flush()?;
    Ok(total_bytes)
}

pub fn fetch_vm_media_to_file_over_noise(
    socket: &mut MuseWebSocket,
    noise: &mut MuseNoiseSession,
    stream_id: u64,
    workspace_path: &str,
    dest_path: &std::path::Path,
) -> io::Result<u64> {
    let parent = dest_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp_path = parent.join(format!(".tmp-stream-{}", uuid::Uuid::new_v4()));
    let file = fs::File::create(&tmp_path)?;
    let mut writer = io::BufWriter::with_capacity(64 * 1024, file);
    match stream_vm_media_over_noise(socket, noise, stream_id, workspace_path, &mut writer) {
        Ok(total) => {
            drop(writer);
            if let Err(e) = fs::rename(&tmp_path, dest_path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(e);
            }
            Ok(total)
        }
        Err(e) => {
            drop(writer);
            let _ = fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}

pub fn fetch_vm_media_over_noise(
    socket: &mut MuseWebSocket,
    noise: &mut MuseNoiseSession,
    stream_id: u64,
    workspace_path: &str,
) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    stream_vm_media_over_noise(socket, noise, stream_id, workspace_path, &mut body)?;
    Ok(body)
}

pub fn write_vm_file_over_noise(
    socket: &mut MuseWebSocket,
    noise: &mut MuseNoiseSession,
    stream_id_counter: &mut u64,
    workspace_path: &str,
    data_bytes: &[u8],
) -> io::Result<()> {
    const CHUNK_SIZE: usize = 512 * 1024; // 524,288 bytes (Hatch standard 512 KB chunk)
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine;

    let clean_path = workspace_path.trim_start_matches('/');
    let total_chunks = if data_bytes.is_empty() {
        1
    } else {
        data_bytes.len().div_ceil(CHUNK_SIZE)
    };

    for chunk_idx in 0..total_chunks {
        let start = chunk_idx * CHUNK_SIZE;
        let end = (start + CHUNK_SIZE).min(data_bytes.len());
        let slice = if data_bytes.is_empty() {
            &[][..]
        } else {
            &data_bytes[start..end]
        };
        let b64 = BASE64.encode(slice);
        let is_first = chunk_idx == 0;
        let payload = serde_json::json!({
            "path": clean_path,
            "data_base64": b64,
            "overwrite": is_first,
            "append": !is_first,
            "create_parent": is_first,
        });
        let payload_bytes = serde_json::to_vec(&payload)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

        let stream_id = *stream_id_counter;
        *stream_id_counter += 1;

        let headers = vec![
            Header {
                key: "Host".into(),
                value: "hatch.metaaivm.com".into(),
            },
            Header {
                key: "Content-Type".into(),
                value: "application/json".into(),
            },
            Header {
                key: "Accept".into(),
                value: "application/json".into(),
            },
            Header {
                key: "x-app-id".into(),
                value: "hatch-web".into(),
            },
            Header {
                key: "x-request-id".into(),
                value: uuid::Uuid::new_v4().to_string(),
            },
            Header {
                key: "Accept-Language".into(),
                value: "en-US".into(),
            },
        ];

        socket.send_encrypted_service_request(
            noise,
            SERVICE_DAEMON,
            stream_id,
            "POST",
            "/fs/write",
            &headers,
            &payload_bytes,
        )?;

        loop {
            let frame = socket.read_encrypted_service_frame(noise)?;
            if frame.stream_id != stream_id {
                continue;
            }
            match frame.kind {
                ServiceFrameKind::Response {
                    status, end_body, ..
                } => {
                    if status != 200 {
                        return Err(io::Error::other(format!(
                            "fs.write returned HTTP status {status}"
                        )));
                    }
                    if end_body {
                        break;
                    }
                }
                ServiceFrameKind::BodyChunk { end_body, .. } => {
                    if end_body {
                        break;
                    }
                }
                ServiceFrameKind::Reset { code, reason } => {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        format!("fs.write reset stream with code {code}: {reason}"),
                    ));
                }
            }
        }
    }
    Ok(())
}

pub fn download_attachment_bytes_capped(
    url: &str,
    proxy_url: Option<&str>,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    use std::io::Read;
    let agent = crate::providers::museai::transport::ureq_agent_no_redirect_with_timeout(
        url,
        proxy_url,
        std::time::Duration::from_secs(30),
    )
    .ok()?;
    let response = agent.get(url).call().ok()?;
    let mut reader = response
        .into_body()
        .into_reader()
        .take((max_bytes as u64).saturating_add(1));
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf).ok()?;
    if buf.is_empty()
        || buf.len() > max_bytes
        || super::attachment::sniff_image_magic_mime(&buf).is_none()
    {
        return None;
    }
    Some(buf)
}

fn download_attachment_with_proxy(url: &str, proxy_url: Option<&str>) -> Option<Vec<u8>> {
    download_attachment_bytes_capped(url, proxy_url, super::attachment::MAX_ATTACHMENT_BYTES)
}

fn fetch_external_attachment_bytes(url: &str, proxy_url: Option<&str>) -> Option<Vec<u8>> {
    if super::attachment::validate_attachment_string(url).is_err() {
        return None;
    }
    let direct_first = !std::env::var("GW_MUSEAI_MEDIA_BYPASS_PROXY")
        .ok()
        .is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        });
    if proxy_url.is_some() && direct_first {
        download_attachment_with_proxy(url, None)
            .or_else(|| download_attachment_with_proxy(url, proxy_url))
    } else {
        download_attachment_with_proxy(url, proxy_url)
    }
}

pub(crate) fn resolve_attachment_bytes(
    item: &serde_json::Value,
    proxy_url: Option<&str>,
) -> Option<Vec<u8>> {
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine;

    if let Some(job_id) = item.get("internal_job_id").and_then(|v| v.as_str()) {
        if let Ok((bytes, _)) = crate::providers::museai::image::load_image_media(job_id) {
            return Some(bytes);
        }
    }

    if let Some(r) = item.get("internal_ref").and_then(|v| v.as_str()) {
        let marker = "/muse-ai/v1/images/";
        if let Some(idx) = r.find(marker) {
            let after = &r[idx + marker.len()..];
            let job_id = after.split('/').next().unwrap_or(after);
            if let Ok((bytes, _)) = crate::providers::museai::image::load_image_media(job_id) {
                return Some(bytes);
            }
        }
    }

    if let Some(data_uri) = item.get("data_uri").and_then(|v| v.as_str()) {
        if let Some(idx) = data_uri.find(";base64,") {
            let b64 = &data_uri[idx + 8..];
            if let Ok(bytes) = BASE64.decode(b64.trim()) {
                return Some(bytes);
            }
        }
    }

    if let Some(external_url) = item.get("external_url").and_then(|v| v.as_str()) {
        return fetch_external_attachment_bytes(external_url, proxy_url);
    }

    None
}

fn sanitize_vm_scope_segment(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(64)
        .collect()
}

fn sanitize_vm_leaf_filename(raw: &str, fallback: &str) -> String {
    let leaf = raw.rsplit('/').next().unwrap_or(raw);
    let cleaned: String = leaf
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(128)
        .collect();
    if cleaned.is_empty() || cleaned.starts_with('.') || cleaned.contains("..") {
        fallback.to_string()
    } else {
        cleaned
    }
}

/// Computes the target CVM workspace path, isolating files under `workspace/your_files/<scope>/`
/// when `scope_id` is supplied so concurrent turns on a shared CVM cannot overwrite attachments.
pub fn resolve_scoped_vm_workspace_path(
    raw_vm_path: Option<&str>,
    fallback_filename: &str,
    scope_id: Option<&str>,
) -> String {
    let safe_fallback = sanitize_vm_leaf_filename(fallback_filename, "input_image.png");
    if let Some(clean_scope) = scope_id
        .map(sanitize_vm_scope_segment)
        .filter(|s| !s.is_empty())
    {
        let leaf = raw_vm_path
            .map(|p| sanitize_vm_leaf_filename(p, &safe_fallback))
            .unwrap_or(safe_fallback);
        return format!("workspace/your_files/{clean_scope}/{leaf}");
    }
    raw_vm_path
        .map(str::to_string)
        .unwrap_or_else(|| format!("workspace/your_files/{safe_fallback}"))
}

pub fn upload_attachments_to_vm_workspace(
    socket: &mut MuseWebSocket,
    noise: &mut MuseNoiseSession,
    attachment_items: &[serde_json::Value],
    next_stream_id: &mut u64,
    proxy_url: Option<&str>,
) -> Vec<serde_json::Value> {
    upload_attachments_to_vm_workspace_scoped(
        socket,
        noise,
        attachment_items,
        next_stream_id,
        proxy_url,
        None,
    )
}

pub fn upload_attachments_to_vm_workspace_scoped(
    socket: &mut MuseWebSocket,
    noise: &mut MuseNoiseSession,
    attachment_items: &[serde_json::Value],
    next_stream_id: &mut u64,
    proxy_url: Option<&str>,
    scope_id: Option<&str>,
) -> Vec<serde_json::Value> {
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine;

    let mut result = Vec::new();
    let mut used_paths = std::collections::HashSet::new();
    for (idx, item) in attachment_items.iter().enumerate() {
        let default_name = format!("input_image_{}.png", idx + 1);
        let filename = item
            .get("filename")
            .and_then(|v| v.as_str())
            .unwrap_or(&default_name);
        let mime_type = item
            .get("mime_type")
            .and_then(|v| v.as_str())
            .unwrap_or("image/png");
        let mut vm_path = resolve_scoped_vm_workspace_path(
            item.get("path").and_then(|v| v.as_str()),
            filename,
            scope_id,
        );
        if !used_paths.insert(vm_path.clone()) {
            let disambiguated_leaf = format!(
                "att{}_{}",
                idx + 1,
                sanitize_vm_leaf_filename(&vm_path, &default_name)
            );
            vm_path = resolve_scoped_vm_workspace_path(None, &disambiguated_leaf, scope_id);
            used_paths.insert(vm_path.clone());
        }

        let bytes_opt = resolve_attachment_bytes(item, proxy_url);
        if let Some(ref bytes) = bytes_opt {
            match write_vm_file_over_noise(socket, noise, next_stream_id, &vm_path, bytes) {
                Ok(_) => {
                    crate::runtime::logger::log_message(
                        "INFO",
                        "museai_chat",
                        &format!(
                            "Uploaded reference image to CVM workspace: {vm_path} ({} bytes)",
                            bytes.len()
                        ),
                    );
                    result.push(serde_json::json!({
                        "type": "file_ref",
                        "mime_type": mime_type,
                        "filename": filename,
                        "path": vm_path
                    }));
                }
                Err(e) => {
                    crate::runtime::logger::log_message(
                        "WARN",
                        "museai_chat",
                        &format!(
                            "Failed to write image to CVM workspace at {vm_path}: {e}; falling back to file payload"
                        ),
                    );
                    result.push(serde_json::json!({
                        "type": "file",
                        "mime_type": mime_type,
                        "filename": filename,
                        "data_base64": BASE64.encode(bytes)
                    }));
                }
            }
        } else {
            crate::runtime::logger::log_message(
                "WARN",
                "museai_chat",
                &format!(
                    "Skipping unresolved attachment '{filename}' (could not load/decode bytes for CVM upload)"
                ),
            );
        }
    }
    result
}
