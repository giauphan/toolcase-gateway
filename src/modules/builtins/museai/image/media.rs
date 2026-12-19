//! Image media storage, inspection, and MIME type resolution.

use std::fs;
use std::io;
use std::path::PathBuf;

pub fn media_dir() -> PathBuf {
    super::lifecycle::state_dir().join("media")
}

pub fn guess_mime_type(path_or_url: &str) -> &'static str {
    let clean = path_or_url
        .split('?')
        .next()
        .unwrap_or("")
        .split('#')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    if clean.ends_with(".png") {
        "image/png"
    } else if clean.ends_with(".jpg") || clean.ends_with(".jpeg") {
        "image/jpeg"
    } else if clean.ends_with(".webp") {
        "image/webp"
    } else if clean.ends_with(".gif") {
        "image/gif"
    } else if clean.ends_with(".svg") {
        "image/svg+xml"
    } else if clean.ends_with(".bmp") {
        "image/bmp"
    } else if clean.ends_with(".avif") {
        "image/avif"
    } else {
        "image/png"
    }
}

pub fn guess_extension(mime_or_url: &str) -> &'static str {
    let lower = mime_or_url.to_ascii_lowercase();
    if lower.contains("jpeg") || lower.contains("jpg") {
        "jpg"
    } else if lower.contains("webp") {
        "webp"
    } else if lower.contains("gif") {
        "gif"
    } else if lower.contains("svg") {
        "svg"
    } else if lower.contains("bmp") {
        "bmp"
    } else if lower.contains("avif") {
        "avif"
    } else {
        "png"
    }
}

pub fn find_image_media(job_id: &str) -> Option<(PathBuf, &'static str)> {
    if !super::lifecycle::is_valid_job_id(job_id) {
        return None;
    }
    let dir = media_dir();
    const EXTENSIONS: [(&str, &str); 7] = [
        ("png", "image/png"),
        ("jpg", "image/jpeg"),
        ("jpeg", "image/jpeg"),
        ("webp", "image/webp"),
        ("gif", "image/gif"),
        ("svg", "image/svg+xml"),
        ("avif", "image/avif"),
    ];
    for (ext, mime) in EXTENSIONS {
        let p = dir.join(format!("{job_id}.{ext}"));
        if p.is_file() {
            return Some((p, mime));
        }
    }
    None
}

pub fn has_image_media(job_id: &str) -> bool {
    find_image_media(job_id).is_some()
}

pub fn image_media_path(job_id: &str, ext: &str) -> io::Result<PathBuf> {
    if !super::lifecycle::is_valid_job_id(job_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid job id",
        ));
    }
    let clean_ext = ext.trim_start_matches('.');
    if clean_ext.is_empty()
        || !clean_ext.chars().all(|c| c.is_ascii_alphanumeric())
        || clean_ext.len() > 10
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid file extension",
        ));
    }
    Ok(media_dir().join(format!("{job_id}.{clean_ext}")))
}

pub fn save_image_media(job_id: &str, bytes: &[u8], ext: &str) -> io::Result<PathBuf> {
    let final_path = image_media_path(job_id, ext)?;
    let dir = media_dir();
    fs::create_dir_all(&dir)?;
    let tmp_path = dir.join(format!(".tmp-img-{}-{}", job_id, uuid::Uuid::new_v4()));
    fs::write(&tmp_path, bytes)?;
    if let Err(e) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(final_path)
}

pub fn load_image_media(job_id: &str) -> io::Result<(Vec<u8>, &'static str)> {
    if !super::lifecycle::is_valid_job_id(job_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid job id",
        ));
    }
    if let Some((path, mime)) = find_image_media(job_id) {
        let bytes = fs::read(path)?;
        Ok((bytes, mime))
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("image media not found for job: {job_id}"),
        ))
    }
}

fn non_zero_dims(w: u32, h: u32) -> Option<(u32, u32)> {
    (w > 0 && h > 0).then_some((w, h))
}

fn probe_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    non_zero_dims(w, h)
}

fn probe_gif_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 10 || (&bytes[..6] != b"GIF87a" && &bytes[..6] != b"GIF89a") {
        return None;
    }
    let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
    let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
    non_zero_dims(w, h)
}

fn probe_webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 25 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    match &bytes[12..16] {
        b"VP8X" if bytes.len() >= 30 => {
            let w = 1 + u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]);
            let h = 1 + u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]);
            non_zero_dims(w, h)
        }
        b"VP8 " if bytes.len() >= 30 && bytes[23..26] == [0x9d, 0x01, 0x2a] => {
            let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff);
            let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff);
            non_zero_dims(w, h)
        }
        b"VP8L" if bytes[20] == 0x2f => {
            let (b0, b1, b2, b3) = (
                u32::from(bytes[21]),
                u32::from(bytes[22]),
                u32::from(bytes[23]),
                u32::from(bytes[24]),
            );
            let w = 1 + (b0 | ((b1 & 0x3f) << 8));
            let h = 1 + ((b1 >> 6) | (b2 << 2) | ((b3 & 0x0f) << 10));
            non_zero_dims(w, h)
        }
        _ => None,
    }
}

fn next_jpeg_marker(bytes: &[u8], start: usize) -> Option<(u8, usize)> {
    let rel = bytes.get(start..)?.iter().position(|&b| b == 0xFF)?;
    let mut idx = start + rel;
    while bytes.get(idx) == Some(&0xFF) {
        idx += 1;
    }
    let &marker = bytes.get(idx)?;
    Some((marker, idx + 1))
}

fn is_jpeg_standalone_marker(marker: u8) -> bool {
    marker == 0x00 || marker == 0xD8 || marker == 0xD9 || (0xD0..=0xD7).contains(&marker)
}

fn is_jpeg_sof_marker(marker: u8) -> bool {
    matches!(
        marker,
        0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
    )
}

fn probe_jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut idx = 2usize;
    while let Some((marker, after_marker)) = next_jpeg_marker(bytes, idx) {
        if is_jpeg_standalone_marker(marker) {
            idx = after_marker;
            continue;
        }
        let len_bytes = bytes.get(after_marker..after_marker + 2)?;
        let seg_len = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
        if seg_len < 2 || after_marker + seg_len > bytes.len() {
            return None;
        }
        if is_jpeg_sof_marker(marker) && seg_len >= 7 {
            let h = u32::from(u16::from_be_bytes([
                bytes[after_marker + 3],
                bytes[after_marker + 4],
            ]));
            let w = u32::from(u16::from_be_bytes([
                bytes[after_marker + 5],
                bytes[after_marker + 6],
            ]));
            return non_zero_dims(w, h);
        }
        idx = after_marker + seg_len;
    }
    None
}

/// Parses `(width, height)` directly from PNG, JPEG, WebP, or GIF binary headers without spawning a process.
pub fn probe_image_dimensions_from_bytes(bytes: &[u8]) -> Option<(u32, u32)> {
    probe_png_dimensions(bytes)
        .or_else(|| probe_gif_dimensions(bytes))
        .or_else(|| probe_webp_dimensions(bytes))
        .or_else(|| probe_jpeg_dimensions(bytes))
}

#[derive(Debug, Clone)]
pub struct LocalImageInfo {
    pub mime_type: String,
    pub dimensions: Option<(u32, u32)>,
    pub file_size_bytes: u64,
}

pub fn probe_local_image_info(job_id: &str) -> Option<LocalImageInfo> {
    use std::io::Read;
    let (path, fallback_mime) = find_image_media(job_id)?;
    let file = fs::File::open(&path).ok()?;
    let file_size_bytes = file.metadata().ok()?.len();
    if file_size_bytes == 0 {
        return None;
    }
    let mut header = Vec::with_capacity(65536);
    file.take(65536).read_to_end(&mut header).ok()?;
    let real_mime = crate::providers::museai::video::sniff_image_magic_mime(&header)
        .unwrap_or(fallback_mime)
        .to_string();
    let dims = probe_image_dimensions_from_bytes(&header);
    Some(LocalImageInfo {
        mime_type: real_mime,
        dimensions: dims,
        file_size_bytes,
    })
}

fn jpeg_transcode_lock(job_id: &str) -> &'static std::sync::Mutex<()> {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::sync::{Mutex, OnceLock};
    const STRIPES: usize = 64;
    static LOCKS: OnceLock<[Mutex<()>; STRIPES]> = OnceLock::new();
    let table = LOCKS.get_or_init(|| std::array::from_fn(|_| Mutex::new(())));
    let mut hasher = DefaultHasher::new();
    job_id.hash(&mut hasher);
    let idx = usize::try_from(hasher.finish() % (STRIPES as u64)).unwrap_or(0);
    &table[idx]
}

/// Converts a stored non-JPEG image (e.g. Muse `.webp`) to a cached JPEG for Telegram `sendPhoto`.
/// Uses a 64-stripe per-job singleflight lock so concurrent `tg-bot` `?format=jpg` requests
/// never spawn duplicate `ffmpeg` processes for the same image.
pub fn ensure_jpeg_image_variant(job_id: &str) -> io::Result<std::path::PathBuf> {
    if !super::lifecycle::is_valid_job_id(job_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid job id",
        ));
    }
    let (src_path, mime) = find_image_media(job_id).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("image media not found for job: {job_id}"),
        )
    })?;
    if mime == "image/jpeg" {
        return Ok(src_path);
    }
    let dir = media_dir();
    let jpg_path = dir.join(format!("{job_id}.converted.jpg"));
    if jpg_path.is_file() && fs::metadata(&jpg_path).is_ok_and(|m| m.len() > 0) {
        return Ok(jpg_path);
    }
    let _singleflight = jpeg_transcode_lock(job_id)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if jpg_path.is_file() && fs::metadata(&jpg_path).is_ok_and(|m| m.len() > 0) {
        return Ok(jpg_path);
    }
    let tmp_jpg = dir.join(format!(".tmp-img-{job_id}-{}.jpg", uuid::Uuid::new_v4()));
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args(["-y", "-loglevel", "error", "-i"])
        .arg(&src_path)
        .args(["-frames:v", "1", "-q:v", "2", "-f", "image2"])
        .arg(&tmp_jpg);
    let out = crate::providers::museai::video::ffmpeg::run_command_with_timeout(
        &mut cmd,
        std::time::Duration::from_secs(30),
    )?;
    if !out.status.success() || !fs::metadata(&tmp_jpg).is_ok_and(|m| m.len() > 0) {
        let _ = fs::remove_file(&tmp_jpg);
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(io::Error::other(format!(
            "ffmpeg failed to convert image to JPEG: {}",
            stderr.trim()
        )));
    }
    if let Err(e) = fs::rename(&tmp_jpg, &jpg_path) {
        let _ = fs::remove_file(&tmp_jpg);
        return Err(e);
    }
    Ok(jpg_path)
}
