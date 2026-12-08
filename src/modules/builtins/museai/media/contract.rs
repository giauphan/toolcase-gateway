//! Strict input/output media contract validation and error sanitization for Muse APIs.

use std::io;

pub const MAX_PROMPT_CHARS: usize = 8_000;
pub const MAX_VIDEO_DURATION_SECS: u64 = 60;

const VIDEO_ONLY_EXTENSIONS: [&str; 7] = [".mp4", ".webm", ".mov", ".m4v", ".avi", ".mkv", ".m3u8"];
const IMAGE_ONLY_EXTENSIONS: [&str; 8] = [
    ".png", ".jpg", ".jpeg", ".webp", ".gif", ".bmp", ".svg", ".avif",
];

/// Validates a prompt string: non-empty after trimming, no NUL bytes, bounded length.
pub fn validate_prompt_text(raw: &str) -> io::Result<String> {
    if raw.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "prompt must not contain NUL bytes",
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "prompt is required; prompt must not be empty",
        ));
    }
    if trimmed.chars().count() > MAX_PROMPT_CHARS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("prompt exceeds maximum length of {MAX_PROMPT_CHARS} characters"),
        ));
    }
    Ok(trimmed.to_string())
}

fn parse_allowed_media_url_path(url: &str, allowed_relative_prefix: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }

    if trimmed.starts_with('/') {
        let path_only = trimmed
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if path_only.starts_with(allowed_relative_prefix) {
            return Some(path_only);
        }
        return None;
    }

    let (scheme, rest) = trimmed.split_once("://")?;
    let is_https = scheme.eq_ignore_ascii_case("https");
    let is_http = scheme.eq_ignore_ascii_case("http");
    if !is_https && !is_http {
        return None;
    }

    let (authority, path_and_query) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = if let Some(after_bracket) = authority.strip_prefix('[') {
        let (h, trailing) = after_bracket.split_once(']')?;
        if !trailing.is_empty() && !trailing.starts_with(':') {
            return None;
        }
        h
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return None;
    }
    let is_exact_loopback =
        host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1";
    if is_http && !is_exact_loopback {
        return None;
    }

    let path_only = path_and_query
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    Some(path_only)
}

/// Validates that a completed image job exposes a valid image link (never a video link or empty).
pub fn is_valid_image_output_url(url: &str) -> bool {
    let Some(path_only) = parse_allowed_media_url_path(url, "/muse-ai/v1/images/") else {
        return false;
    };
    !path_only.starts_with("/muse-ai/v1/videos/")
        && !VIDEO_ONLY_EXTENSIONS
            .iter()
            .any(|ext| path_only.ends_with(ext))
}

/// Validates that a completed video job exposes a valid video link (never an image-only link or empty).
pub fn is_valid_video_output_url(url: &str) -> bool {
    let Some(path_only) = parse_allowed_media_url_path(url, "/muse-ai/v1/videos/") else {
        return false;
    };
    !path_only.starts_with("/muse-ai/v1/images/")
        && !IMAGE_ONLY_EXTENSIONS
            .iter()
            .any(|ext| path_only.ends_with(ext))
}

/// Redacts embedded URL credentials (`://user:pass@`), `Bearer` tokens, and `Cookie:` values
/// before surfacing error strings in API responses.
pub fn sanitize_api_error(raw: &str) -> String {
    let mut out = redact_url_credentials(raw);
    out = redact_header_token(&out, "Bearer ", false);
    out = redact_header_token(&out, "Cookie:", true);
    out
}

fn redact_url_credentials(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(scheme_pos) = rest.find("://") {
        let after_scheme = &rest[scheme_pos + 3..];
        let end_authority = after_scheme
            .find(['/', ' ', '\t', '\r', '\n', '"', '\''])
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..end_authority];
        if let Some(at_pos) = authority.rfind('@') {
            result.push_str(&rest[..scheme_pos + 3]);
            result.push_str("[REDACTED]@");
            result.push_str(&authority[at_pos + 1..]);
            rest = &after_scheme[end_authority..];
        } else {
            result.push_str(&rest[..scheme_pos + 3]);
            rest = after_scheme;
        }
    }
    result.push_str(rest);
    result
}

fn redact_header_token(input: &str, prefix: &str, redact_to_line_end: bool) -> String {
    let lower_prefix = prefix.to_ascii_lowercase();
    let mut result = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.to_ascii_lowercase().find(&lower_prefix) {
        result.push_str(&rest[..pos + prefix.len()]);
        if redact_to_line_end {
            result.push_str(" [REDACTED]");
            let after = &rest[pos + prefix.len()..];
            let line_end = after.find(['\r', '\n']).unwrap_or(after.len());
            rest = &after[line_end..];
        } else {
            result.push_str("[REDACTED]");
            let after = &rest[pos + prefix.len()..];
            let trimmed_lead = after.trim_start_matches(' ');
            let token_end = trimmed_lead
                .find([' ', '\t', '\r', '\n', '"', '\'', ',', ';'])
                .unwrap_or(trimmed_lead.len());
            rest = &trimmed_lead[token_end..];
        }
    }
    result.push_str(rest);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_validation_rejects_empty_nul_and_oversized() {
        assert!(validate_prompt_text("   ").is_err());
        assert!(validate_prompt_text("hello\0world").is_err());
        let huge = "a".repeat(MAX_PROMPT_CHARS + 1);
        assert!(validate_prompt_text(&huge).is_err());
        assert_eq!(
            validate_prompt_text("  sunset over ocean  ").expect("valid"),
            "sunset over ocean"
        );
    }

    #[test]
    fn media_output_urls_strictly_enforce_image_vs_video_contracts() {
        assert!(is_valid_image_output_url(
            "/muse-ai/v1/images/image-123/content"
        ));
        assert!(is_valid_image_output_url(
            "https://cdn.muse.ai/out/pic.webp"
        ));
        assert!(!is_valid_image_output_url(""));
        assert!(!is_valid_image_output_url(
            "/muse-ai/v1/videos/video-123/content"
        ));
        assert!(!is_valid_image_output_url(
            "https://cdn.muse.ai/out/clip.mp4"
        ));

        assert!(is_valid_video_output_url(
            "/muse-ai/v1/videos/video-123/content"
        ));
        assert!(is_valid_video_output_url(
            "https://cdn.muse.ai/out/clip.mp4"
        ));
        assert!(!is_valid_video_output_url(""));
        assert!(!is_valid_video_output_url(
            "/muse-ai/v1/images/image-123/content"
        ));
        assert!(!is_valid_video_output_url(
            "https://cdn.muse.ai/out/pic.png"
        ));
    }

    #[test]
    fn sanitize_api_error_redacts_proxy_credentials_and_tokens() {
        let leaked =
            "connect failed via https://alice:s3cr3t@proxy.example.com:443 with Bearer tok_abc123";
        let clean = sanitize_api_error(leaked);
        assert!(!clean.contains("alice"));
        assert!(!clean.contains("s3cr3t"));
        assert!(!clean.contains("tok_abc123"));
        assert!(clean.contains("https://[REDACTED]@proxy.example.com:443"));
        assert!(clean.contains("Bearer [REDACTED]"));
    }
}
