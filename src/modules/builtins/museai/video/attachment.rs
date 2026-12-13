//! Video image attachment domain value object, validation, and SSRF prevention.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use std::io;
use std::net::IpAddr;

pub const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024; // 10 MB

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum VideoAttachment {
    InternalImage {
        job_id: String,
        path: String,
    },
    ExternalUrl {
        url: String,
    },
    DataUri {
        mime_type: String,
        reference: String,
        #[serde(default, skip_serializing)]
        payload_base64: String,
    },
}

impl VideoAttachment {
    pub fn as_reference(&self) -> &str {
        match self {
            Self::InternalImage { path, .. } => path.as_str(),
            Self::ExternalUrl { url } => url.as_str(),
            Self::DataUri { reference, .. } => reference.as_str(),
        }
    }

    pub fn raw_data_uri(&self) -> Option<String> {
        match self {
            Self::DataUri {
                mime_type,
                payload_base64,
                ..
            } if !payload_base64.is_empty() => {
                Some(format!("data:{mime_type};base64,{payload_base64}"))
            }
            _ => None,
        }
    }
}

pub const MAX_ATTACHMENTS_PER_REQUEST: usize = 5;

pub fn parse_and_validate_attachment(
    val: &serde_json::Value,
) -> io::Result<Option<VideoAttachment>> {
    let list = parse_and_validate_attachments(val)?;
    Ok(list.into_iter().next())
}

fn extract_image_item(item: &serde_json::Value) -> Option<String> {
    if let Some(s) = item.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(u) = item.get("url").and_then(|v| v.as_str()) {
        let trimmed = u.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn extract_attachment_strings(val: &serde_json::Value) -> Vec<String> {
    const ARRAY_KEYS: [&str; 3] = ["images", "reference_images", "image_urls"];
    for key in ARRAY_KEYS {
        if let Some(arr) = val.get(key).and_then(|v| v.as_array()) {
            let extracted: Vec<String> = arr.iter().filter_map(extract_image_item).collect();
            if !extracted.is_empty() {
                return extracted;
            }
        }
    }

    const SINGLE_KEYS: [&str; 4] = ["image_url", "image", "attachment", "reference_image"];
    for key in SINGLE_KEYS {
        if let Some(s) = val
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return vec![s.to_string()];
        }
    }

    Vec::new()
}

pub fn parse_and_validate_attachments(val: &serde_json::Value) -> io::Result<Vec<VideoAttachment>> {
    let raw_strings = extract_attachment_strings(val);

    if raw_strings.len() > MAX_ATTACHMENTS_PER_REQUEST {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "too many image attachments: maximum is {MAX_ATTACHMENTS_PER_REQUEST}, got {}",
                raw_strings.len()
            ),
        ));
    }

    let mut result = Vec::with_capacity(raw_strings.len());
    for s in &raw_strings {
        result.push(validate_attachment_string(s)?);
    }

    Ok(result)
}

pub fn validate_attachment_string(raw: &str) -> io::Result<VideoAttachment> {
    if raw
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
    {
        return parse_data_uri(raw);
    }

    if let Some(internal) = parse_internal_gateway_image(raw) {
        return Ok(internal);
    }

    if raw
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        return validate_external_image_url(raw);
    }

    let display_sample = raw.char_indices().nth(60).map_or(raw, |(i, _)| &raw[..i]);
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "invalid image attachment: expected https:// URL, internal /muse-ai/v1/images/ path, or data:image/* data URI; got '{display_sample}'"
        ),
    ))
}

fn parse_data_uri(raw: &str) -> io::Result<VideoAttachment> {
    let header_end = raw.find(";base64,").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "data URI must specify base64 encoding (e.g. data:image/png;base64,...)",
        )
    })?;

    let raw_mime = raw[5..header_end].trim().to_ascii_lowercase();
    let mime_type = raw_mime.as_str();
    let allowed_mimes = ["image/png", "image/jpeg", "image/jpg", "image/webp"];
    if !allowed_mimes.contains(&mime_type) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "unsupported image MIME type '{mime_type}'; supported: {}",
                allowed_mimes.join(", ")
            ),
        ));
    }

    let b64_payload = &raw[header_end + 8..];
    if b64_payload.len() > MAX_ATTACHMENT_BYTES * 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "image payload exceeds maximum size ceiling of {} bytes",
                MAX_ATTACHMENT_BYTES
            ),
        ));
    }

    let decoded = BASE64.decode(b64_payload.trim()).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid base64 payload in data URI: {e}"),
        )
    })?;

    if decoded.len() > MAX_ATTACHMENT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "decoded image exceeds maximum size ceiling of {} bytes (got {} bytes)",
                MAX_ATTACHMENT_BYTES,
                decoded.len()
            ),
        ));
    }

    Ok(VideoAttachment::DataUri {
        mime_type: mime_type.to_string(),
        reference: format!("data:{mime_type};base64,<{} bytes>", decoded.len()),
        payload_base64: BASE64.encode(&decoded),
    })
}

fn parse_internal_gateway_image(raw: &str) -> Option<VideoAttachment> {
    let marker = "/muse-ai/v1/images/";
    let idx = raw.find(marker)?;
    let after = &raw[idx + marker.len()..];
    let job_id = after.split('/').next().unwrap_or(after);

    if job_id.is_empty()
        || job_id.len() > 128
        || !job_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }

    Some(VideoAttachment::InternalImage {
        job_id: job_id.to_string(),
        path: format!("/muse-ai/v1/images/{job_id}/content"),
    })
}

fn validate_external_image_url(url_str: &str) -> io::Result<VideoAttachment> {
    let host = secure_url_host(url_str).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "malformed external image URL")
    })?;

    if !is_secure_host(&host) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("image URL host '{host}' rejected: loopback, private, or local destinations are forbidden"),
        ));
    }

    if !has_image_extension_or_trusted_host(url_str, &host) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "external image URL must have a supported extension (.png, .jpg, .jpeg, .webp) or originate from a trusted CDN",
        ));
    }

    Ok(VideoAttachment::ExternalUrl {
        url: url_str.to_string(),
    })
}

fn secure_url_host(url_str: &str) -> Option<String> {
    if !url_str
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        return None;
    }
    let rest = &url_str[8..];
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or(rest);
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = if authority.starts_with('[') {
        authority.split(']').next()?.trim_start_matches('[')
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase().trim_end_matches('.').to_string())
}

fn is_public_ipv4(ipv4: std::net::Ipv4Addr) -> bool {
    let octets = ipv4.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0xc0) == 64;
    let is_benchmark = octets[0] == 198 && (octets[1] == 18 || octets[1] == 19);
    let is_reserved = octets[0] >= 240;
    !(ipv4.is_private()
        || ipv4.is_loopback()
        || ipv4.is_link_local()
        || ipv4.is_unspecified()
        || ipv4.is_broadcast()
        || ipv4.is_multicast()
        || ipv4.is_documentation()
        || octets[0] == 0
        || is_cgnat
        || is_benchmark
        || is_reserved)
}

fn is_secure_host(host: &str) -> bool {
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".internal")
        || host.ends_with(".local")
        || host.ends_with(".localdomain")
    {
        return false;
    }

    if let Ok(ip) = host.parse::<IpAddr>() {
        match ip {
            IpAddr::V4(ipv4) => is_public_ipv4(ipv4),
            IpAddr::V6(ipv6) => {
                if let Some(mapped) = ipv6.to_ipv4_mapped() {
                    return is_public_ipv4(mapped);
                }
                let first = ipv6.segments()[0];
                !(ipv6.is_loopback()
                    || ipv6.is_unspecified()
                    || ipv6.is_multicast()
                    || first & 0xfe00 == 0xfc00
                    || first & 0xffc0 == 0xfe80)
            }
        }
    } else {
        let Some((_, tld)) = host.rsplit_once('.') else {
            return false;
        };
        !tld.is_empty() && !tld.chars().all(|c| c.is_ascii_digit()) && !tld.starts_with("0x")
    }
}

pub(crate) fn is_secure_external_host(host: &str) -> bool {
    is_secure_host(host)
}

/// Sniffs common raster image magic bytes (`PNG`, `JPEG`, `WEBP`, `GIF`) so extensionless
/// CDN / Telegram file downloads are verified by actual binary headers rather than URL suffixes.
pub fn sniff_image_magic_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    None
}

pub fn sniff_image_magic_ext(bytes: &[u8]) -> Option<&'static str> {
    match sniff_image_magic_mime(bytes)? {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        _ => None,
    }
}

fn redact_telegram_bot_segment(path_part: &str) -> String {
    let mut out = String::with_capacity(path_part.len());
    for (idx, seg) in path_part.split('/').enumerate() {
        if idx > 0 {
            out.push('/');
        }
        let lower = seg.to_ascii_lowercase();
        if let Some(after_bot) = lower.strip_prefix("bot") {
            if let Some((digits, secret)) = after_bot.split_once(':') {
                if !digits.is_empty()
                    && digits.chars().all(|c| c.is_ascii_digit())
                    && !secret.is_empty()
                {
                    out.push_str("bot[REDACTED]");
                    continue;
                }
            }
        }
        out.push_str(seg);
    }
    out
}

fn redact_query_secrets(query: &str) -> String {
    const SECRET_KEYS: [&str; 8] = [
        "token",
        "api_key",
        "apikey",
        "access_token",
        "secret",
        "sig",
        "signature",
        "x-amz-signature",
    ];
    query
        .split('&')
        .map(|pair| {
            if let Some((k, _)) = pair.split_once('=') {
                if SECRET_KEYS.iter().any(|sk| k.eq_ignore_ascii_case(sk)) {
                    return format!("{k}=[REDACTED]");
                }
            }
            pair.to_string()
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Redacts embedded Telegram Bot API tokens (`/file/bot<id>:<secret>/...`) and presigned query
/// secrets before persisting attachment URLs to disk, logs, prompts, or status JSON responses.
pub fn redact_sensitive_attachment_url(raw: &str) -> String {
    let (before_frag, frag_opt) = match raw.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (raw, None),
    };
    let mut cleaned = match before_frag.split_once('?') {
        Some((base, q)) => format!(
            "{}?{}",
            redact_telegram_bot_segment(base),
            redact_query_secrets(q)
        ),
        None => redact_telegram_bot_segment(before_frag),
    };
    if let Some(frag) = frag_opt {
        cleaned.push('#');
        cleaned.push_str(frag);
    }
    cleaned
}

fn has_image_extension_or_trusted_host(url_str: &str, host: &str) -> bool {
    const TRUSTED_DOMAINS: [&str; 11] = [
        "api.telegram.org",
        "images.unsplash.com",
        "cdn.midjourney.com",
        "muse.ai",
        "oaidalleapiprodscus.blob.core.windows.net",
        "fbcdn.net",
        "xx.fbcdn.net",
        "fbsbx.com",
        "cdninstagram.com",
        "googleusercontent.com",
        "cdn.meta.com",
    ];

    if TRUSTED_DOMAINS
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
    {
        return true;
    }

    let path = url_str.split('?').next().unwrap_or(url_str);
    const EXTENSIONS: [&str; 4] = [".png", ".jpg", ".jpeg", ".webp"];
    EXTENSIONS
        .iter()
        .any(|ext| path.to_ascii_lowercase().ends_with(ext))
}
