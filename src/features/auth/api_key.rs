//! Optional constant-time API key / Bearer token authentication guard for API and MCP routes.

use super::policy::{classify_ui_route, UiRouteKind};
use crate::config::ConfigStore;
use crate::gateway::modules::ModuleKind;
use crate::http::{header_value, Request};
use std::io::{self, Write};
use std::net::TcpStream;

/// Constant-time API key verifier configured via `GW_API_KEY` and/or comma-separated `GW_API_KEYS`.
#[derive(Clone, Debug, Default)]
pub struct ApiKeyGuard {
    keys: Vec<String>,
}

impl ApiKeyGuard {
    pub fn from_env() -> Self {
        let mut keys = Vec::new();
        if let Ok(single) = std::env::var("GW_API_KEY") {
            let trimmed = single.trim();
            if !trimmed.is_empty() {
                keys.push(trimmed.to_string());
            }
        }
        if let Ok(multi) = std::env::var("GW_API_KEYS") {
            for part in multi.split(',') {
                let trimmed = part.trim();
                if !trimmed.is_empty() && !keys.iter().any(|k| k == trimmed) {
                    keys.push(trimmed.to_string());
                }
            }
        }
        Self { keys }
    }

    pub fn from_keys(keys: Vec<String>) -> Self {
        let cleaned = keys
            .into_iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        Self { keys: cleaned }
    }

    pub fn is_enabled(&self) -> bool {
        !self.keys.is_empty()
    }

    /// Returns `true` when `GW_API_KEY` / `GW_API_KEYS` is enabled and `headers` present a valid key.
    pub fn has_valid_api_key_header(&self, headers: &[(String, String)]) -> bool {
        if !self.is_enabled() {
            return false;
        }
        extract_api_key_candidate(headers).is_some_and(|cand| self.verify_candidate(cand))
    }

    pub fn verify_candidate(&self, candidate: &str) -> bool {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            return false;
        }
        let mut matched = false;
        for expected in &self.keys {
            if constant_time_eq(trimmed.as_bytes(), expected.as_bytes()) {
                matched = true;
            }
        }
        matched
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn has_prefix_segment(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Returns true if `clean_path` is a built-in API or MCP route covered by `ApiKeyGuard`.
pub fn is_protected_api_route(clean_path: &str) -> bool {
    has_prefix_segment(clean_path, "/mcp")
        || clean_path == "/sse"
        || has_prefix_segment(clean_path, "/muse-ai")
        || has_prefix_segment(clean_path, "/v1")
        || has_prefix_segment(clean_path, "/omniroute/v1")
        || has_prefix_segment(clean_path, "/ominroute/v1")
        || has_prefix_segment(clean_path, "/jev")
        || has_prefix_segment(clean_path, "/jev-ai")
        || has_prefix_segment(clean_path, "/api/v1/videos")
        || has_prefix_segment(clean_path, "/video/v1")
        || has_prefix_segment(clean_path, "/custom")
}

fn is_personal_module_api_route(request: &Request, store: &ConfigStore, clean_path: &str) -> bool {
    let is_personal = store
        .module_registry()
        .read()
        .ok()
        .and_then(|guard| {
            guard
                .match_path_with_provider(clean_path)
                .map(|(desc, _, _)| desc.kind == ModuleKind::Personal)
        })
        .unwrap_or(false);
    is_personal && classify_ui_route(request, store, clean_path) == UiRouteKind::NonUi
}

fn extract_api_key_candidate(headers: &[(String, String)]) -> Option<&str> {
    if let Some(auth) = header_value(headers, "authorization") {
        let trimmed = auth.trim();
        if let Some((scheme, rest)) = trimmed.split_once(char::is_whitespace) {
            if scheme.eq_ignore_ascii_case("Bearer") {
                return Some(rest.trim());
            }
        }
    }
    header_value(headers, "x-api-key").map(str::trim)
}

/// Enforces `GW_API_KEY` / `GW_API_KEYS` on API and MCP routes when configured.
/// Also allows authenticated Admin UI sessions so built-in template pages work seamlessly.
pub fn enforce_api_key(
    client: &mut TcpStream,
    request: &Request,
    store: &ConfigStore,
    clean_path: &str,
) -> io::Result<Option<u16>> {
    let guard = store.api_key_guard();
    if !guard.is_enabled() {
        return Ok(None);
    }
    if !is_protected_api_route(clean_path)
        && !is_personal_module_api_route(request, store, clean_path)
    {
        return Ok(None);
    }

    if let Some(candidate) = extract_api_key_candidate(&request.headers) {
        if guard.verify_candidate(candidate) {
            return Ok(None);
        }
    }

    // Permit authenticated Admin UI sessions (e.g. /image-template, /video-template, /dashboard).
    if super::middleware::find_valid_session(&store.ui_auth(), &request.headers).is_some() {
        return Ok(None);
    }

    let body = r#"{"error":{"message":"API authentication required: provide a valid Authorization: Bearer token or X-API-Key header","code":"UNAUTHORIZED"},"message":"API authentication required: provide a valid Authorization: Bearer token or X-API-Key header"}"#;
    write!(
        client,
        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nWWW-Authenticate: Bearer\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    client.flush()?;
    Ok(Some(401))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_key_guard_verifies_configured_keys_and_route_matching() {
        let guard = ApiKeyGuard::from_keys(vec!["k1-test-val".into(), "k2-test-val".into()]);
        assert!(guard.is_enabled());
        assert!(guard.verify_candidate("k1-test-val"));
        assert!(guard.verify_candidate("k2-test-val"));
        assert!(!guard.verify_candidate("wrong-key"));
        assert!(!guard.verify_candidate(""));

        assert!(is_protected_api_route("/muse-ai/v1/create-video"));
        assert!(is_protected_api_route("/v1/chat/completions"));
        assert!(is_protected_api_route("/omniroute/v1/chat/completions"));
        assert!(is_protected_api_route("/ominroute/v1/models"));
        assert!(is_protected_api_route("/jev/v1/systemone"));
        assert!(is_protected_api_route("/jev-ai/v1/models"));
        assert!(is_protected_api_route("/video/v1/providers"));
        assert!(is_protected_api_route("/video/v1/providers/kling/tasks"));
        assert!(is_protected_api_route("/mcp"));
        assert!(is_protected_api_route("/mcp/sse"));
        assert!(is_protected_api_route("/sse"));
        assert!(is_protected_api_route("/custom"));
        assert!(is_protected_api_route("/custom/my-mod/v1/chat"));
        assert!(!is_protected_api_route("/dashboard"));
        assert!(!is_protected_api_route("/omniroute/dashboard"));
        assert!(!is_protected_api_route("/login"));
    }
}
