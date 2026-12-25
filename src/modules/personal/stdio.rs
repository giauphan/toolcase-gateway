//! Stdio-stream process communication, request forwarding, and response decoding.

use super::cmd::{build_command, build_fallback_interpreter_command};
use super::sendfile::{
    extract_declared_content_length, extract_sendfile_directive, prepare_stdio_request_headers,
    stream_sendfile_to_client, validate_allowed_sendfile_path,
};
use super::worker_pool::{read_bounded_line, spawn_draining_stderr_reader, MAX_STDOUT_LINE_BYTES};
use super::write_personal_error;
use crate::gateway::modules::PersonalManifest;
use crate::http::Request;
use std::io::{self, BufReader, Write};
use std::net::TcpStream;
use std::time::Duration;

pub const DEFAULT_MODULE_TIMEOUT: Duration = Duration::from_secs(30);
const MIN_MODULE_TIMEOUT_SECS: u64 = 30;
const MAX_MODULE_TIMEOUT_SECS: u64 = 1_800;

/// Resolves the personal module stdio timeout from `GW_PERSONAL_MODULE_TIMEOUT_SECS`
/// (clamped to `30..=1800` seconds; defaults to `30s`).
pub fn resolve_personal_module_timeout_with(
    get_env: impl FnOnce(&str) -> Option<String>,
) -> Duration {
    get_env("GW_PERSONAL_MODULE_TIMEOUT_SECS")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(DEFAULT_MODULE_TIMEOUT, |secs| {
            Duration::from_secs(secs.clamp(MIN_MODULE_TIMEOUT_SECS, MAX_MODULE_TIMEOUT_SECS))
        })
}

pub fn resolve_personal_module_timeout() -> Duration {
    resolve_personal_module_timeout_with(|k| std::env::var(k).ok())
}

pub(crate) fn format_crash_message(rx_err: std::sync::mpsc::Receiver<String>) -> String {
    let err_detail = rx_err
        .recv_timeout(Duration::from_millis(150))
        .unwrap_or_default();
    if !err_detail.trim().is_empty() {
        format!(
            "Personal module returned empty response or crashed: {}",
            err_detail.trim()
        )
    } else {
        "Personal module returned empty response or crashed".to_string()
    }
}

pub(crate) fn spawn_stderr_reader(
    stderr: Option<std::process::ChildStderr>,
) -> (
    std::sync::mpsc::Receiver<String>,
    std::thread::JoinHandle<()>,
) {
    spawn_draining_stderr_reader(stderr)
}

const INLINE_STDIN_THRESHOLD_BYTES: usize = 32 * 1024;

pub(crate) fn wait_for_module_response(
    mut child: std::process::Child,
    rx: std::sync::mpsc::Receiver<std::io::Result<String>>,
    writer_handle: Option<std::thread::JoinHandle<()>>,
    reader_handle: std::thread::JoinHandle<()>,
    err_reader_handle: std::thread::JoinHandle<()>,
) -> Result<String, (u16, String)> {
    let timeout = resolve_personal_module_timeout();
    match rx.recv_timeout(timeout) {
        Ok(Ok(line)) => {
            let mut exited = matches!(child.try_wait(), Ok(Some(_)));
            if !exited {
                std::thread::yield_now();
                for delay_us in [250_u64, 500, 1_000, 2_000] {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        exited = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_micros(delay_us));
                }
            }
            if !exited {
                let _ = child.kill();
                let _ = child.wait();
            }
            if let Some(handle) = writer_handle {
                let _ = handle.join();
            }
            let _ = reader_handle.join();
            let _ = err_reader_handle.join();
            Ok(line)
        }
        Ok(Err(e)) => {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(handle) = writer_handle {
                let _ = handle.join();
            }
            let _ = reader_handle.join();
            let _ = err_reader_handle.join();
            Err((
                502,
                format!("Failed to read response from personal module: {e}"),
            ))
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            drop(writer_handle);
            drop(reader_handle);
            drop(err_reader_handle);
            Err((
                504,
                format!(
                    "Personal module execution timed out ({}s limit)",
                    timeout.as_secs()
                ),
            ))
        }
    }
}

pub(crate) fn spawn_module_child(
    manifest: &PersonalManifest,
    sub_provider_id: Option<&str>,
) -> Result<std::process::Child, (u16, String)> {
    let mut cmd = build_command(manifest, sub_provider_id);

    match cmd.spawn() {
        Ok(child) => Ok(child),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            if let Some(mut fallback_cmd) =
                build_fallback_interpreter_command(manifest, sub_provider_id)
            {
                fallback_cmd.spawn().map_err(|fallback_err| {
                    (
                        502,
                        format!(
                            "Failed to spawn personal module '{}': {e} (interpreter fallback error: {fallback_err})",
                            manifest.id
                        ),
                    )
                })
            } else {
                Err((
                    502,
                    format!("Failed to spawn personal module '{}': {e}", manifest.id),
                ))
            }
        }
        Err(e) => Err((
            502,
            format!("Failed to spawn personal module '{}': {e}", manifest.id),
        )),
    }
}

/// Executes an arbitrary JSON payload against an out-of-process personal module over stdio.
pub fn execute_stdio_payload(
    manifest: &PersonalManifest,
    sub_provider_id: Option<&str>,
    payload: &serde_json::Value,
) -> Result<String, (u16, String)> {
    if manifest
        .capabilities
        .iter()
        .any(|c| c.eq_ignore_ascii_case("persistent_stdio"))
    {
        return super::worker_pool::execute_persistent_stdio(manifest, sub_provider_id, payload);
    }

    let mut child = spawn_module_child(manifest, sub_provider_id)?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| (500, "Failed to open child stdin".to_string()))?;

    let mut payload_bytes = serde_json::to_vec(payload).unwrap_or_default();
    payload_bytes.push(b'\n');

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| (500, "Failed to capture child stdout".to_string()))?;

    let (tx, rx) = std::sync::mpsc::channel();
    let reader_handle = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let res = read_bounded_line(&mut reader, MAX_STDOUT_LINE_BYTES)
            .map(|opt| opt.unwrap_or_default());
        let _ = tx.send(res);
    });

    let (rx_err, err_reader_handle) = spawn_stderr_reader(child.stderr.take());

    let writer_handle = if payload_bytes.len() <= INLINE_STDIN_THRESHOLD_BYTES {
        let _ = stdin.write_all(&payload_bytes);
        drop(stdin);
        None
    } else {
        Some(std::thread::spawn(move || {
            let _ = stdin.write_all(&payload_bytes);
            drop(stdin);
        }))
    };

    let response_line = match wait_for_module_response(
        child,
        rx,
        writer_handle,
        reader_handle,
        err_reader_handle,
    ) {
        Ok(line) => line,
        Err((code, msg)) => return Err((code, msg)),
    };

    if response_line.trim().is_empty() {
        let error_msg = format_crash_message(rx_err);
        crate::runtime::logger::log_message(
            "ERROR",
            "personal_module",
            &format!("[{}] {error_msg}", manifest.id),
        );
        return Err((502, error_msg));
    }

    Ok(response_line)
}

fn status_reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        206 => "Partial Content",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        416 => "Range Not Satisfiable",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Response",
    }
}

fn decode_stdio_response_body(resp_val: &serde_json::Value) -> Result<Vec<u8>, String> {
    if let Some(b64) = resp_val
        .get("body_b64")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        use base64::Engine as _;
        return base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| format!("Personal module returned invalid body_b64: {e}"));
    }
    Ok(match resp_val.get("body") {
        Some(serde_json::Value::String(s)) => s.as_bytes().to_vec(),
        Some(v @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) => {
            v.to_string().into_bytes()
        }
        _ => Vec::new(),
    })
}

fn is_forwarded_response_header(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "location"
            | "content-disposition"
            | "accept-ranges"
            | "content-range"
            | "cache-control"
            | "allow"
    )
}

fn build_forwarded_extra_headers(resp_val: &serde_json::Value) -> String {
    let mut extra_headers = String::new();
    let Some(h_map) = resp_val.get("headers").and_then(|h| h.as_object()) else {
        return extra_headers;
    };
    for (k, v) in h_map {
        if !is_forwarded_response_header(&k.to_ascii_lowercase()) {
            continue;
        }
        if let Some(val) = v.as_str().filter(|s| !s.contains(['\r', '\n', '\0'])) {
            extra_headers.push_str(&format!("{k}: {val}\r\n"));
        }
    }
    extra_headers
}

fn resolve_response_content_length(
    resp_val: &serde_json::Value,
    body_len: usize,
    is_head: bool,
) -> u64 {
    if is_head && body_len == 0 {
        if let Some(declared) = extract_declared_content_length(resp_val) {
            return declared;
        }
    }
    body_len as u64
}

pub(crate) fn dispatch_stdio(
    client: &mut TcpStream,
    request: &Request,
    manifest: &PersonalManifest,
    subpath: &str,
    sub_provider_id: Option<&str>,
) -> io::Result<u16> {
    let full_subpath = match request.path.split_once('?') {
        Some((_, q)) if !q.is_empty() && !subpath.contains('?') => format!("{subpath}?{q}"),
        _ => subpath.to_string(),
    };

    let is_binary_req = std::str::from_utf8(&request.body).is_err()
        || crate::http::header_value(&request.headers, "content-type")
            .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("multipart/"));
    let safe_headers = prepare_stdio_request_headers(&request.headers);
    let mut payload = serde_json::json!({
        "method": request.method,
        "path": full_subpath,
        "headers": safe_headers,
        "body": String::from_utf8_lossy(&request.body),
    });
    if is_binary_req && !request.body.is_empty() {
        use base64::Engine as _;
        payload["body_b64"] = serde_json::Value::String(
            base64::engine::general_purpose::STANDARD.encode(&request.body),
        );
    }

    let response_line = match execute_stdio_payload(manifest, sub_provider_id, &payload) {
        Ok(line) => line,
        Err((code, msg)) => return write_personal_error(client, code, &msg),
    };

    let resp_val: serde_json::Value = match serde_json::from_str(&response_line) {
        Ok(v) => v,
        Err(e) => {
            return write_personal_error(
                client,
                502,
                &format!("Personal module returned invalid JSON: {e}"),
            );
        }
    };

    let status = resp_val
        .get("status")
        .and_then(|s| s.as_u64())
        .filter(|s| (100..=599).contains(s))
        .unwrap_or(200) as u16;

    let content_type = resp_val
        .get("headers")
        .and_then(|h| h.as_object())
        .and_then(|h| {
            h.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .and_then(|(_, v)| v.as_str())
        })
        .filter(|c| !c.contains(['\r', '\n', '\0']))
        .unwrap_or("application/json");

    let reason = status_reason_phrase(status);
    let extra_headers = build_forwarded_extra_headers(&resp_val);
    let is_head = request.method.eq_ignore_ascii_case("head");

    if !is_head && matches!(status, 200 | 206) {
        if let Some((raw_sf_path, sf_range)) = extract_sendfile_directive(&resp_val) {
            let valid_path = match validate_allowed_sendfile_path(&raw_sf_path, manifest) {
                Ok(p) => p,
                Err(msg) => return write_personal_error(client, 502, &msg),
            };
            let declared_cl = extract_declared_content_length(&resp_val);
            return stream_sendfile_to_client(
                client,
                status,
                reason,
                content_type,
                &extra_headers,
                declared_cl,
                &valid_path,
                sf_range,
            );
        }
    }

    let body_bytes = match decode_stdio_response_body(&resp_val) {
        Ok(bytes) => bytes,
        Err(msg) => return write_personal_error(client, 502, &msg),
    };
    let content_len = resolve_response_content_length(&resp_val, body_bytes.len(), is_head);

    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {content_len}\r\nConnection: close\r\n\r\n"
    );

    if is_head {
        client.write_all(header.as_bytes())?;
    } else {
        let mut response = Vec::with_capacity(header.len() + body_bytes.len());
        response.extend_from_slice(header.as_bytes());
        response.extend_from_slice(&body_bytes);
        client.write_all(&response)?;
    }
    client.flush()?;
    Ok(status)
}
