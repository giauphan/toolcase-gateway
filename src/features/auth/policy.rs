//! UI route classification and open-redirect-safe path sanitization for auth middleware.

use crate::config::ConfigStore;
use crate::gateway::modules::ModuleKind;
use crate::http::{header_value, Request};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiRouteKind {
    /// Login, logout, auth status/session endpoints, and static login/UI stylesheets & scripts.
    PublicAuth,
    /// HTML UI pages and UI redirect routes (redirect unauthenticated browsers to `/login`).
    ProtectedPage,
    /// UI-backing JSON/AJAX endpoints (return `401 Unauthorized` JSON when unauthenticated).
    ProtectedApi,
    /// Non-UI API, proxy, provider, MCP, or unowned routes (bypass UI auth middleware).
    NonUi,
}

/// Classifies an inbound request path into UI-protected vs public vs non-UI API.
pub fn classify_ui_route(request: &Request, store: &ConfigStore, clean_path: &str) -> UiRouteKind {
    if is_public_auth_path(clean_path) {
        return UiRouteKind::PublicAuth;
    }

    if is_protected_ui_api_path(request, clean_path) {
        return UiRouteKind::ProtectedApi;
    }

    if is_core_ui_page_path(clean_path) {
        return UiRouteKind::ProtectedPage;
    }

    if let Some(kind) = classify_omniroute_ui(request, clean_path) {
        return kind;
    }

    if let Some(kind) = classify_personal_module_ui(request, store, clean_path) {
        return kind;
    }

    UiRouteKind::NonUi
}

fn is_public_auth_path(clean_path: &str) -> bool {
    matches!(
        clean_path,
        "/login"
            | "/logout"
            | "/api/v1/auth/status"
            | "/api/v1/auth/login"
            | "/api/v1/auth/setup"
            | "/api/v1/auth/logout"
    ) || clean_path.starts_with("/gateway-ui/")
}

fn is_protected_ui_api_path(request: &Request, clean_path: &str) -> bool {
    if matches!(
        clean_path,
        "/api/v1/auth/change-password"
            | "/api/v1/auth/settings"
            | "/api/v1/dashboard"
            | "/api/v1/modules/toggle"
            | "/api/v1/modules/state"
            | "/muse-ai/v1/config"
            | "/muse-ai/v1/config/har"
    ) || clean_path.starts_with("/api/v1/dashboard/")
        || clean_path.starts_with("/api/v1/muse-config/")
    {
        return true;
    }

    if is_module_doc_path(clean_path) && accept_prefers_json(&request.headers) {
        return true;
    }

    false
}

fn is_core_ui_page_path(clean_path: &str) -> bool {
    matches!(
        clean_path,
        "" | "/" | "/gateway-config/dashboard" | "/dashboard" | "/muse-config" | "/tiktok-config"
    ) || clean_path.starts_with("/dashboard/")
        || clean_path == "/video-template"
        || clean_path.starts_with("/video-template/")
        || clean_path == "/image-template"
        || clean_path.starts_with("/image-template/")
        || is_module_config_path(clean_path)
        || is_module_doc_path(clean_path)
        || is_module_ui_redirect_path(clean_path)
}

fn is_module_config_path(clean_path: &str) -> bool {
    clean_path.starts_with("/modules/")
        && (clean_path.ends_with("/config")
            || clean_path.ends_with("/settings")
            || clean_path.ends_with("/config-page"))
}

fn is_module_doc_path(clean_path: &str) -> bool {
    clean_path.starts_with("/modules/")
        && (clean_path.ends_with("/doc")
            || clean_path.ends_with("/docs")
            || clean_path.ends_with("/documentation")
            || clean_path.ends_with("/doc.html"))
}

fn is_module_ui_redirect_path(clean_path: &str) -> bool {
    clean_path
        .strip_prefix("/modules/")
        .and_then(|rest| rest.strip_suffix("/ui"))
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

fn classify_omniroute_ui(request: &Request, clean_path: &str) -> Option<UiRouteKind> {
    let sub = clean_path
        .strip_prefix("/omniroute")
        .or_else(|| clean_path.strip_prefix("/ominroute"));

    if let Some(subpath) = sub {
        if !(subpath.is_empty() || subpath.starts_with('/')) {
            return None;
        }
        let sub_clean = subpath.trim_matches('/');
        if sub_clean == "v1" || sub_clean.starts_with("v1/") {
            return Some(UiRouteKind::NonUi);
        }
        if sub_clean == "api" || sub_clean.starts_with("api/") {
            return Some(UiRouteKind::ProtectedApi);
        }
        if sub_clean.is_empty()
            || sub_clean == "dashboard"
            || sub_clean.starts_with("dashboard/")
            || sub_clean == "dashbard"
            || sub_clean == "home"
            || sub_clean == "login"
            || sub_clean.starts_with("login/")
            || sub_clean.starts_with("_next/")
        {
            return Some(UiRouteKind::ProtectedPage);
        }
        if request.method.eq_ignore_ascii_case("get") && accept_prefers_html(&request.headers) {
            return Some(UiRouteKind::ProtectedPage);
        }
        return Some(UiRouteKind::NonUi);
    }

    if clean_path == "/sw.js" {
        let has_omni_context = request.path.contains('?')
            || header_value(&request.headers, "referer")
                .is_some_and(|r| r.contains("/omniroute") || r.contains("/ominroute"))
            || header_value(&request.headers, "cookie")
                .is_some_and(|c| c.contains("omniroute") || c.contains("ominroute"));
        if has_omni_context {
            return Some(UiRouteKind::ProtectedPage);
        }
    }

    None
}

fn classify_personal_module_ui(
    request: &Request,
    store: &ConfigStore,
    clean_path: &str,
) -> Option<UiRouteKind> {
    let reg = store.module_registry();
    let matched = {
        let guard = reg.read().ok()?;
        guard
            .match_path_with_provider(clean_path)
            .map(|(desc, subpath, _)| (desc.kind, subpath.to_string()))
    };
    let (kind, subpath) = match matched {
        Some(pair) => pair,
        None => {
            if store.rescan_addons().is_empty() {
                return None;
            }
            let guard = reg.read().ok()?;
            guard
                .match_path_with_provider(clean_path)
                .map(|(desc, subpath, _)| (desc.kind, subpath.to_string()))?
        }
    };
    if kind != ModuleKind::Personal {
        return None;
    }

    let sub_clean = subpath.trim_matches('/');
    if sub_clean.starts_with("api/ui/") {
        return Some(UiRouteKind::ProtectedApi);
    }

    let is_get_or_head =
        request.method.eq_ignore_ascii_case("get") || request.method.eq_ignore_ascii_case("head");

    if (sub_clean.is_empty() && is_get_or_head)
        || sub_clean == "ui"
        || sub_clean.ends_with("/ui")
        || sub_clean.starts_with("ui/")
        || sub_clean == "dashboard"
        || sub_clean.starts_with("dashboard/")
        || sub_clean == "settings"
        || sub_clean == "config-page"
        || sub_clean == "v1/config-page"
        || sub_clean == "doc"
        || sub_clean == "docs"
        || sub_clean == "documentation"
        || sub_clean == "doc.html"
    {
        return Some(UiRouteKind::ProtectedPage);
    }

    if is_get_or_head && accept_prefers_html(&request.headers) && !sub_clean.starts_with("v1/") {
        return Some(UiRouteKind::ProtectedPage);
    }

    Some(UiRouteKind::NonUi)
}

fn split_outside_quotes(raw: &str, delim: u8) -> Vec<&str> {
    let mut parts = Vec::new();
    let bytes = raw.as_bytes();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes && b == b'\\' {
            escaped = true;
            continue;
        }
        if b == b'"' {
            in_quotes = !in_quotes;
            continue;
        }
        if !in_quotes && b == delim {
            parts.push(&raw[start..idx]);
            start = idx + 1;
        }
    }
    parts.push(&raw[start..]);
    parts
}

fn accept_media_weight(headers: &[(String, String)], target_media: &str) -> f32 {
    let Some(raw) = header_value(headers, "accept") else {
        return 0.0;
    };
    let Some((target_type, target_subtype)) = target_media.split_once('/') else {
        return 0.0;
    };
    let mut best_spec = 0u8;
    let mut best_q = 0.0f32;
    for item in split_outside_quotes(raw, b',') {
        let segments = split_outside_quotes(item, b';');
        let mut parts = segments.into_iter();
        let media = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let Some((m_type, m_subtype)) = media.split_once('/') else {
            continue;
        };
        let specificity = if m_type == target_type && m_subtype == target_subtype {
            3
        } else if m_type == target_type && m_subtype == "*" {
            2
        } else if m_type == "*" && m_subtype == "*" {
            1
        } else {
            continue;
        };
        let mut weight = 1.0f32;
        let mut has_media_param = false;
        for param in parts {
            let trimmed = param.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((key, val)) = trimmed.split_once('=') {
                if key.trim().eq_ignore_ascii_case("q") {
                    weight = val
                        .trim()
                        .parse::<f32>()
                        .ok()
                        .filter(|q| q.is_finite() && (0.0..=1.0).contains(q))
                        .unwrap_or(0.0);
                    break;
                }
            }
            // Parameterized media ranges (e.g. text/html;level=1) do not match unparameterized types.
            has_media_param = true;
            break;
        }
        if has_media_param {
            continue;
        }
        if specificity > best_spec || (specificity == best_spec && weight > best_q) {
            best_spec = specificity;
            best_q = weight;
        }
    }
    best_q
}

pub fn accept_prefers_json(headers: &[(String, String)]) -> bool {
    let json_q = accept_media_weight(headers, "application/json");
    if json_q <= 0.0 {
        return false;
    }
    let html_q = accept_media_weight(headers, "text/html");
    json_q >= html_q
}

pub fn accept_prefers_html(headers: &[(String, String)]) -> bool {
    accept_media_weight(headers, "text/html") > 0.0
}

/// Ensures redirect targets stay strictly local to this origin (prevents open redirects and dot-segment bypasses).
pub fn sanitize_next_path(raw: Option<&str>) -> String {
    let Some(candidate) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "/dashboard".to_string();
    };
    if !candidate.starts_with('/')
        || candidate.starts_with("//")
        || candidate.starts_with("/\\")
        || candidate.contains('\\')
        || candidate
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || b == b'\r' || b == b'\n')
    {
        return "/dashboard".to_string();
    }
    let clean = candidate.split(['?', '#']).next().unwrap_or("");
    let mut segments: Vec<String> = Vec::new();
    for raw_seg in clean.split('/') {
        let decoded = url_decode_component(raw_seg);
        if raw_seg == "." || raw_seg == ".." || decoded == "." || decoded == ".." {
            return "/dashboard".to_string();
        }
        if !raw_seg.is_empty() {
            segments.push(decoded);
        }
    }
    let normalized = format!("/{}", segments.join("/"));
    if normalized == "/" || normalized == "/login" || normalized == "/logout" {
        return "/dashboard".to_string();
    }
    candidate.to_string()
}

/// Percent-encodes a local path+query string for safe inclusion in `/login?next=...`.
pub fn url_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Decodes a percent-encoded query parameter component (`+` or `%XX`).
pub fn url_decode_component(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_next_path_blocks_open_redirects() {
        assert_eq!(sanitize_next_path(None), "/dashboard");
        assert_eq!(sanitize_next_path(Some("")), "/dashboard");
        assert_eq!(sanitize_next_path(Some("https://evil.com")), "/dashboard");
        assert_eq!(sanitize_next_path(Some("//evil.com/phish")), "/dashboard");
        assert_eq!(sanitize_next_path(Some("/\\evil.com")), "/dashboard");
        assert_eq!(sanitize_next_path(Some("/dashboard\r\nX: y")), "/dashboard");
        assert_eq!(sanitize_next_path(Some("/login")), "/dashboard");
        assert_eq!(
            sanitize_next_path(Some("/dashboard/../logout")),
            "/dashboard"
        );
        assert_eq!(
            sanitize_next_path(Some("/dashboard/../login")),
            "/dashboard"
        );
        assert_eq!(sanitize_next_path(Some("/dashboard/..")), "/dashboard");
        assert_eq!(
            sanitize_next_path(Some("/dashboard/%2e%2e/logout")),
            "/dashboard"
        );
        assert_eq!(
            sanitize_next_path(Some("/dashboard/.%2E/login")),
            "/dashboard"
        );
        assert_eq!(sanitize_next_path(Some("/dashboard/%2e")), "/dashboard");
        assert_eq!(sanitize_next_path(Some("/muse-config")), "/muse-config");
        assert_eq!(
            sanitize_next_path(Some("/modules/tiktok-studio/config?tab=1")),
            "/modules/tiktok-studio/config?tab=1"
        );
    }

    #[test]
    fn url_encode_decode_roundtrip() {
        let raw = "/modules/my-mod/config?foo=bar&x=1";
        let encoded = url_encode_component(raw);
        assert_eq!(url_decode_component(&encoded), raw);
        // Must not treat leading `+`/`-` in `%+1`/`%-1` as a valid two-hex-digit escape.
        assert_eq!(url_decode_component("%+1"), "% 1");
        assert_eq!(url_decode_component("%-1"), "%-1");
        assert_eq!(url_decode_component("%2B"), "+");
        assert_eq!(url_decode_component("a+b"), "a b");
    }

    #[test]
    fn accept_header_respects_media_weights() {
        let h_zero = vec![(
            "Accept".to_string(),
            "text/html, application/json;q=0".to_string(),
        )];
        assert!(!accept_prefers_json(&h_zero));
        assert!(accept_prefers_html(&h_zero));

        let h_json = vec![("Accept".to_string(), "application/json".to_string())];
        assert!(accept_prefers_json(&h_json));
        assert!(!accept_prefers_html(&h_json));

        let h_text_range = vec![(
            "Accept".to_string(),
            "text/*;q=1, application/json;q=0.2".to_string(),
        )];
        assert!(accept_prefers_html(&h_text_range));
        assert!(!accept_prefers_json(&h_text_range));

        let h_explicit_zero = vec![(
            "Accept".to_string(),
            "text/html;q=0, text/*;q=1, */*;q=1".to_string(),
        )];
        assert!(!accept_prefers_html(&h_explicit_zero));
        assert!(accept_prefers_json(&h_explicit_zero));

        let h_param_range = vec![(
            "Accept".to_string(),
            "text/html;level=1;q=1, text/html;q=0.2, application/json;q=0.8".to_string(),
        )];
        assert!(accept_prefers_json(&h_param_range));

        let h_quoted_comma = vec![(
            "Accept".to_string(),
            "text/html;profile=\"a, application/json, b\", text/html;q=0.5".to_string(),
        )];
        assert!(accept_prefers_html(&h_quoted_comma));
        assert!(!accept_prefers_json(&h_quoted_comma));
    }
}
