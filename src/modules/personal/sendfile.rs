//! Zero-copy `x-gateway-sendfile` delegation and canonical media-root validation
//! for `stdio-stream` personal modules serving large MP4/image assets without base64 IPC bloat.

use crate::gateway::modules::PersonalManifest;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};

const ALLOWED_MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "webm", "mov", "mkv", "m4v", "jpg", "jpeg", "png", "webp", "gif", "mp3", "wav", "aac",
    "ogg", "m4a",
];

/// Strips any untrusted client `x-gateway-sendfile*` headers and advertises zero-copy
/// sendfile capability to trusted local `stdio-stream` modules.
pub(crate) fn prepare_stdio_request_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = headers
        .iter()
        .filter(|(k, _)| !k.to_ascii_lowercase().starts_with("x-gateway-sendfile"))
        .cloned()
        .collect();
    out.push(("X-Gateway-Sendfile-Capable".to_string(), "1".to_string()));
    out
}

fn parse_sendfile_range(raw: &str) -> Option<(u64, u64)> {
    let (s, e) = raw.trim().split_once('-')?;
    let start: u64 = s.trim().parse().ok()?;
    let end: u64 = e.trim().parse().ok()?;
    (start <= end).then_some((start, end))
}

/// Extracts optional `(raw_path, optional_byte_range)` from module response headers.
pub(crate) fn extract_sendfile_directive(
    resp_val: &serde_json::Value,
) -> Option<(String, Option<(u64, u64)>)> {
    let h_map = resp_val.get("headers")?.as_object()?;
    let mut path_val: Option<String> = None;
    let mut range_val: Option<(u64, u64)> = None;
    for (k, v) in h_map {
        if k.eq_ignore_ascii_case("x-gateway-sendfile") {
            path_val = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        } else if k.eq_ignore_ascii_case("x-gateway-sendfile-range") {
            if let Some(rs) = v.as_str() {
                range_val = parse_sendfile_range(rs);
            }
        }
    }
    path_val.map(|p| (p, range_val))
}

fn candidate_media_roots(manifest: &PersonalManifest) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let state_dir = crate::gateway::installer::get_state_dir();
    roots.push(state_dir.join("media"));
    roots.push(state_dir.join("modules").join(&manifest.id).join("media"));

    if let Some(ep_parent) = Path::new(&manifest.entrypoint).parent() {
        roots.push(ep_parent.join("media"));
        if let Some(mods_dir) = ep_parent.parent() {
            if mods_dir.file_name().is_some_and(|n| n == "modules") {
                if let Some(inferred_state) = mods_dir.parent() {
                    roots.push(inferred_state.join("media"));
                }
            }
        }
    }
    roots
}

/// Validates that `raw_path` resolves canonically to a regular media file strictly inside
/// an allowed `media/` directory (preventing symlink or `..` traversal to configs/secrets).
pub(crate) fn validate_allowed_sendfile_path(
    raw_path: &str,
    manifest: &PersonalManifest,
) -> Result<PathBuf, String> {
    if raw_path.is_empty() || raw_path.contains(['\r', '\n', '\0']) {
        return Err("Invalid x-gateway-sendfile path".to_string());
    }
    let canon = fs::canonicalize(raw_path)
        .map_err(|_| "Personal module sendfile target does not exist".to_string())?;
    let meta = fs::metadata(&canon)
        .map_err(|_| "Personal module sendfile metadata unreadable".to_string())?;
    if !meta.is_file() {
        return Err("Personal module sendfile target is not a regular file".to_string());
    }

    let ext_ok = canon
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ALLOWED_MEDIA_EXTENSIONS
                .iter()
                .any(|allowed| ext.eq_ignore_ascii_case(allowed))
        });
    if !ext_ok {
        return Err("Personal module sendfile rejected non-media file extension".to_string());
    }

    let inside_allowed_root = candidate_media_roots(manifest)
        .into_iter()
        .filter_map(|r| fs::canonicalize(r).ok())
        .any(|canon_root| canon.starts_with(&canon_root));
    if !inside_allowed_root {
        return Err(
            "Personal module sendfile rejected path outside allowed media directory".to_string(),
        );
    }
    Ok(canon)
}

pub(crate) fn extract_declared_content_length(resp_val: &serde_json::Value) -> Option<u64> {
    resp_val
        .get("headers")
        .and_then(|h| h.as_object())
        .and_then(|h| {
            h.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
                })
        })
}

/// Streams a validated local media file (full or byte range) directly to `client` in 64 KiB chunks.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stream_sendfile_to_client(
    client: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    extra_headers: &str,
    declared_cl: Option<u64>,
    path: &Path,
    range: Option<(u64, u64)>,
) -> io::Result<u16> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let (start, mut remaining) = match (status, range) {
        (206, Some((s, e))) if s <= e && e < file_len => (s, e - s + 1),
        _ => (0, declared_cl.unwrap_or(file_len).min(file_len)),
    };

    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {remaining}\r\nConnection: close\r\n\r\n"
    );
    client.write_all(header.as_bytes())?;

    if start > 0 {
        file.seek(SeekFrom::Start(start))?;
    }
    let mut buf = [0u8; 65536];
    while remaining > 0 {
        let to_read = usize::try_from(remaining)
            .unwrap_or(buf.len())
            .min(buf.len());
        let n = match file.read(&mut buf[..to_read]) {
            Ok(n) => n,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF during sendfile streaming",
            ));
        }
        client.write_all(&buf[..n])?;
        remaining -= n as u64;
    }
    client.flush()?;
    Ok(status)
}
