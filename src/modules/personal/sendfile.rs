//! Zero-copy `x-gateway-sendfile` delegation and canonical media-root validation
//! for `stdio-stream` personal modules serving large MP4/image assets without base64 IPC bloat.

use crate::gateway::modules::PersonalManifest;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};

const ALLOWED_MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "webm", "mov", "mkv", "m4v", "jpg", "jpeg", "png", "webp", "gif", "mp3", "wav", "aac",
    "ogg", "m4a",
];

#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
const UNIX_O_NOFOLLOW: i32 = 0o100000;
#[cfg(all(
    target_os = "linux",
    not(any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64",
        target_arch = "sparc64"
    ))
))]
const UNIX_O_NOFOLLOW: i32 = 0o400000;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
const UNIX_O_NOFOLLOW: i32 = 0x0100;
#[cfg(all(
    unix,
    not(any(
        all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")),
        all(
            target_os = "linux",
            not(any(
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "powerpc",
                target_arch = "powerpc64",
                target_arch = "sparc64"
            ))
        ),
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))
))]
const UNIX_O_NOFOLLOW: i32 = 0;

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

fn open_regular_file_nofollow(path: &Path) -> io::Result<File> {
    let lmeta = fs::symlink_metadata(path)?;
    if lmeta.file_type().is_symlink() || !lmeta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sendfile target must be a regular non-symlink file",
        ));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    if UNIX_O_NOFOLLOW != 0 {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(UNIX_O_NOFOLLOW);
    }
    let file = opts.open(path)?;
    let fmeta = file.metadata()?;
    if !fmeta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sendfile target is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (lmeta.dev(), lmeta.ino()) != (fmeta.dev(), fmeta.ino()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "sendfile target inode changed concurrently during open",
            ));
        }
    }
    Ok(file)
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
    let mut file = open_regular_file_nofollow(path)?;
    let file_len = file.metadata()?.len();
    let (effective_status, effective_reason, start, mut remaining) = match (status, range) {
        (206, Some((s, e))) if s <= e && e < file_len => (206, reason, s, e - s + 1),
        (206, _) => (200, "OK", 0, declared_cl.unwrap_or(file_len).min(file_len)),
        _ => (
            status,
            reason,
            0,
            declared_cl.unwrap_or(file_len).min(file_len),
        ),
    };

    let header = format!(
        "HTTP/1.1 {effective_status} {effective_reason}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {remaining}\r\nConnection: close\r\n\r\n"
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
    Ok(effective_status)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn open_regular_file_nofollow_rejects_symlinks_and_opens_regular_files() {
        use super::open_regular_file_nofollow;
        use std::fs;
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!("gw_sendfile_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let real_file = dir.join("clip.mp4");
        fs::write(&real_file, b"ftypmp42").expect("write regular file");
        assert!(open_regular_file_nofollow(&real_file).is_ok());

        let link_file = dir.join("link.mp4");
        symlink(&real_file, &link_file).expect("create symlink");
        assert!(open_regular_file_nofollow(&link_file).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
