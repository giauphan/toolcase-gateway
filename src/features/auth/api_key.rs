//! Constant-time API key / Bearer token / per-module scoped MCP token authentication guard.

use super::policy::{classify_ui_route, UiRouteKind};
use crate::api::mcp::protocol::McpScope;
use crate::api::mcp::routing::{is_direct_module_mcp_subpath, parse_mcp_http_route};
use crate::config::ConfigStore;
use crate::gateway::modules::ModuleKind;
use crate::http::{header_value, Request};
use std::collections::HashMap;
use std::io::{self, Write};
use std::net::TcpStream;

fn canonical_module_key_id(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c == '_' { '-' } else { c })
        .collect()
}

/// Constant-time byte comparison with folded length XOR and no early-exit branch.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len()).max(1);
    let mut diff = a.len() ^ b.len();
    for idx in 0..max_len {
        let xa = a.get(idx).copied().unwrap_or(0);
        let xb = b.get(idx).copied().unwrap_or(0);
        diff |= usize::from(xa ^ xb);
    }
    diff == 0
}

/// Constant-time API key & per-module MCP token verifier configured via `GW_API_KEY`,
/// `GW_API_KEYS`, `GW_MCP_MODULE_KEYS` (`module_id:token,...`), `GW_MCP_KEY_<MODULE>`,
/// and `GW_MCP_ALLOWED_ORIGINS`.
#[derive(Clone, Debug, Default)]
pub struct ApiKeyGuard {
    keys: Vec<String>,
    module_keys: HashMap<String, Vec<String>>,
    allowed_mcp_origins: Vec<String>,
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

        let mut module_keys: HashMap<String, Vec<String>> = HashMap::new();
        if let Ok(raw_pairs) = std::env::var("GW_MCP_MODULE_KEYS") {
            for entry in raw_pairs.split([',', ';']) {
                if let Some((mod_id, tok_val)) = entry.split_once(':') {
                    insert_module_key(&mut module_keys, mod_id, tok_val);
                }
            }
        }
        for (env_k, env_v) in std::env::vars() {
            if let Some(mod_suffix) = env_k.strip_prefix("GW_MCP_KEY_") {
                insert_module_key(&mut module_keys, mod_suffix, &env_v);
            }
        }

        let mut allowed_mcp_origins = Vec::new();
        if let Ok(raw_origins) = std::env::var("GW_MCP_ALLOWED_ORIGINS") {
            for item in raw_origins.split(',') {
                let trimmed = item.trim().trim_end_matches('/');
                if !trimmed.is_empty() {
                    allowed_mcp_origins.push(trimmed.to_ascii_lowercase());
                }
            }
        }

        Self {
            keys,
            module_keys,
            allowed_mcp_origins,
        }
    }

    pub fn from_keys(keys: Vec<String>) -> Self {
        let cleaned = keys
            .into_iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        Self {
            keys: cleaned,
            module_keys: HashMap::new(),
            allowed_mcp_origins: Vec::new(),
        }
    }

    pub fn with_module_keys(mut self, pairs: Vec<(String, String)>) -> Self {
        for (mod_id, tok_val) in pairs {
            insert_module_key(&mut self.module_keys, &mod_id, &tok_val);
        }
        self
    }

    pub fn with_allowed_mcp_origins(mut self, origins: Vec<String>) -> Self {
        for origin in origins {
            let trimmed = origin.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                self.allowed_mcp_origins.push(trimmed.to_ascii_lowercase());
            }
        }
        self
    }

    pub fn is_enabled(&self) -> bool {
        !self.keys.is_empty()
    }

    pub fn has_any_keys(&self) -> bool {
        !self.keys.is_empty() || !self.module_keys.is_empty()
    }

    pub fn has_scoped_key_for_module(&self, module_id: &str) -> bool {
        let canon = canonical_module_key_id(module_id);
        self.module_keys
            .get(&canon)
            .is_some_and(|list| !list.is_empty())
    }

    pub fn is_allowed_mcp_origin(&self, origin: &str) -> bool {
        let normalized = origin.trim().trim_end_matches('/').to_ascii_lowercase();
        !normalized.is_empty() && self.allowed_mcp_origins.iter().any(|o| o == &normalized)
    }

    /// Returns `true` when global `GW_API_KEY` / `GW_API_KEYS` is enabled and `headers` match.
    pub fn has_valid_api_key_header(&self, headers: &[(String, String)]) -> bool {
        if !self.is_enabled() {
            return false;
        }
        extract_api_key_candidate(headers).is_some_and(|cand| self.verify_candidate(cand))
    }

    /// Returns `true` when `request` presents a valid global key or a valid module-scoped MCP key for `clean_path`.
    pub fn has_valid_key_for_request(
        &self,
        request: &Request,
        store: &ConfigStore,
        clean_path: &str,
    ) -> bool {
        let parsed_mcp = parse_mcp_http_route(clean_path);
        let path_tok = parsed_mcp.as_ref().and_then(|r| r.path_token.as_deref());
        let Some(cand) = extract_api_key_candidate(&request.headers).or(path_tok) else {
            return false;
        };
        if self.is_enabled() && self.verify_candidate(cand) {
            return true;
        }
        if let Some(Some(mod_id)) =
            classify_mcp_route_module(store, clean_path, parsed_mcp.as_ref())
        {
            return self.verify_module_candidate(&mod_id, cand);
        }
        false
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

    pub fn verify_module_candidate(&self, module_id: &str, candidate: &str) -> bool {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            return false;
        }
        let canon = canonical_module_key_id(module_id);
        let Some(list) = self.module_keys.get(&canon) else {
            return false;
        };
        let mut matched = false;
        for expected in list {
            if constant_time_eq(trimmed.as_bytes(), expected.as_bytes()) {
                matched = true;
            }
        }
        matched
    }

    pub fn matches_any_module_key(&self, candidate: &str) -> bool {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            return false;
        }
        let mut matched = false;
        for list in self.module_keys.values() {
            for expected in list {
                if constant_time_eq(trimmed.as_bytes(), expected.as_bytes()) {
                    matched = true;
                }
            }
        }
        matched
    }
}

fn insert_module_key(map: &mut HashMap<String, Vec<String>>, raw_mod: &str, raw_token: &str) {
    let mod_id = canonical_module_key_id(raw_mod);
    let tok_val = raw_token.trim();
    if mod_id.is_empty() || tok_val.is_empty() {
        return;
    }
    let entry = map.entry(mod_id).or_default();
    if !entry.iter().any(|s| s == tok_val) {
        entry.push(tok_val.to_string());
    }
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
        || clean_path == "/omniroute/mcp"
        || clean_path == "/omniroute/mcp/sse"
        || clean_path == "/ominroute/mcp"
        || clean_path == "/ominroute/mcp/sse"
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

/// Classifies whether `clean_path` is an MCP route and, if so, whether it targets a specific module (`Some(Some(id))`) or global/core (`Some(None)`).
fn classify_mcp_route_module(
    store: &ConfigStore,
    clean_path: &str,
    parsed: Option<&crate::api::mcp::routing::ParsedMcpRoute>,
) -> Option<Option<String>> {
    if let Some(route) = parsed {
        return match &route.scope {
            McpScope::Module(id) => Some(Some(id.clone())),
            McpScope::Global | McpScope::Core => Some(None),
        };
    }
    if is_direct_module_mcp_subpath(clean_path) {
        let matched_id = store.module_registry().read().ok().and_then(|guard| {
            guard
                .match_path_with_provider(clean_path)
                .map(|(desc, _, _)| desc.id.clone())
        });
        return Some(matched_id);
    }
    None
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

/// Returns true only for inbound Muse upstream webhook POST callbacks, which perform
/// their own fail-closed constant-time `X-Webhook-Secret` verification inside `muse-ai`.
fn is_muse_upstream_webhook_passthrough(request: &Request, clean_path: &str) -> bool {
    request.method.eq_ignore_ascii_case("POST")
        && matches!(
            clean_path,
            "/custom/muse-ai/v1/webhooks/upstream"
                | "/custom/muse-ai/webhooks/upstream"
                | "/muse-ai/v1/webhooks/upstream"
                | "/muse-ai/webhooks/upstream"
        )
}

/// Enforces global `GW_API_KEY` / `GW_API_KEYS`, least-privilege per-module `GW_MCP_MODULE_KEYS`,
/// and external/reverse-proxied authentication on media & personal-module routes.
pub fn enforce_api_key(
    client: &mut TcpStream,
    request: &Request,
    store: &ConfigStore,
    clean_path: &str,
) -> io::Result<Option<u16>> {
    if is_muse_upstream_webhook_passthrough(request, clean_path) {
        return Ok(None);
    }
    let guard = store.api_key_guard();
    let parsed_mcp = parse_mcp_http_route(clean_path);
    let path_token = parsed_mcp.as_ref().and_then(|r| r.path_token.as_deref());
    let header_candidate = extract_api_key_candidate(&request.headers);
    let candidate = header_candidate.or(path_token);

    if path_token.is_some() && !guard.has_any_keys() {
        return write_unauthorized_json(client);
    }

    let mcp_target = classify_mcp_route_module(store, clean_path, parsed_mcp.as_ref());

    if let Some(cand) = candidate {
        let matches_global = guard.is_enabled() && guard.verify_candidate(cand);
        if !matches_global && guard.matches_any_module_key(cand) {
            let allowed_here = matches!(
                mcp_target,
                Some(Some(ref target_id)) if guard.verify_module_candidate(target_id, cand)
            );
            if !allowed_here {
                return write_forbidden_scoped_token_json(client);
            }
        }
    }

    let is_personal_api = is_personal_module_api_route(request, store, clean_path);
    let is_external_req =
        super::external_guard::is_external_client_request(client, &request.headers);
    let trust_direct_loopback = path_token.is_none()
        && !is_external_req
        && super::external_guard::loopback_api_key_bypass_enabled();
    let requires_global = !trust_direct_loopback
        && guard.is_enabled()
        && (is_protected_api_route(clean_path) || is_personal_api);
    let requires_scoped = !trust_direct_loopback
        && matches!(
            mcp_target,
            Some(Some(ref target_id)) if guard.has_scoped_key_for_module(target_id)
        );
    let requires_external_lock = store.snapshot().ui_auth_enabled
        && !super::external_guard::external_public_media_allowed()
        && (super::external_guard::is_external_locked_route(clean_path) || is_personal_api)
        && is_external_req;

    if !requires_global && !requires_scoped && !requires_external_lock && path_token.is_none() {
        return Ok(None);
    }

    if let Some(cand) = candidate {
        if guard.is_enabled() && guard.verify_candidate(cand) {
            return Ok(None);
        }
        if let Some(Some(ref target_id)) = mcp_target {
            if guard.verify_module_candidate(target_id, cand) {
                return Ok(None);
            }
        }
    }

    if path_token.is_none()
        && super::middleware::find_valid_session(&store.ui_auth(), &request.headers).is_some()
    {
        return Ok(None);
    }

    write_unauthorized_json(client)
}

fn write_unauthorized_json(client: &mut TcpStream) -> io::Result<Option<u16>> {
    let body = r#"{"error":{"message":"API authentication required: provide a valid Authorization: Bearer token or X-API-Key header","code":"UNAUTHORIZED"},"message":"API authentication required: provide a valid Authorization: Bearer token or X-API-Key header"}"#;
    write!(
        client,
        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nWWW-Authenticate: Bearer\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    client.flush()?;
    Ok(Some(401))
}

fn write_forbidden_scoped_token_json(client: &mut TcpStream) -> io::Result<Option<u16>> {
    let body = r#"{"error":{"message":"Forbidden: module-scoped MCP token is restricted to its assigned module MCP endpoint","code":"FORBIDDEN"},"message":"Forbidden: module-scoped MCP token is restricted to its assigned module MCP endpoint"}"#;
    write!(
        client,
        "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    client.flush()?;
    Ok(Some(403))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_key_guard_verifies_configured_keys_scoped_tokens_and_route_matching() {
        let guard = ApiKeyGuard::from_keys(vec!["k1-test-val".into(), "k2-test-val".into()])
            .with_module_keys(vec![("proxy_guard".into(), "pg-only-tok".into())])
            .with_allowed_mcp_origins(vec!["https://mcp.genrostore.com/".into()]);
        assert!(guard.is_enabled());
        assert!(guard.verify_candidate("k1-test-val"));
        assert!(guard.verify_candidate("k2-test-val"));
        assert!(!guard.verify_candidate("wrong-key"));
        assert!(!guard.verify_candidate("k1-test-val-extra"));
        assert!(!guard.verify_candidate("pg-only-tok"));
        assert!(guard.verify_module_candidate("proxy-guard", "pg-only-tok"));
        assert!(!guard.verify_module_candidate("muse-ai", "pg-only-tok"));
        assert!(guard.is_allowed_mcp_origin("https://mcp.genrostore.com"));

        assert!(is_protected_api_route("/muse-ai/v1/create-video"));
        assert!(is_protected_api_route("/v1/chat/completions"));
        assert!(is_protected_api_route("/omniroute/v1/chat/completions"));
        assert!(is_protected_api_route("/ominroute/v1/models"));
        assert!(is_protected_api_route("/omniroute/mcp"));
        assert!(is_protected_api_route("/jev/v1/systemone"));
        assert!(is_protected_api_route("/jev/mcp"));
        assert!(is_protected_api_route("/jev-ai/v1/models"));
        assert!(is_protected_api_route("/video/v1/providers"));
        assert!(is_protected_api_route("/video/v1/providers/kling/tasks"));
        assert!(is_protected_api_route("/mcp"));
        assert!(is_protected_api_route("/mcp/sse"));
        assert!(is_protected_api_route("/mcp/proxy-guard"));
        assert!(is_protected_api_route("/sse"));
        assert!(is_protected_api_route("/custom"));
        assert!(is_protected_api_route("/custom/my-mod/v1/chat"));
        assert!(!is_protected_api_route("/dashboard"));
        assert!(!is_protected_api_route("/omniroute/dashboard"));
        assert!(!is_protected_api_route("/login"));
    }

    #[test]
    fn muse_upstream_webhook_passthrough_is_strictly_scoped() {
        let make_req = |method: &str, path: &str| Request {
            method: method.to_string(),
            path: path.to_string(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        assert!(is_muse_upstream_webhook_passthrough(
            &make_req("POST", "/custom/muse-ai/v1/webhooks/upstream"),
            "/custom/muse-ai/v1/webhooks/upstream"
        ));
        assert!(is_muse_upstream_webhook_passthrough(
            &make_req("POST", "/muse-ai/v1/webhooks/upstream"),
            "/muse-ai/v1/webhooks/upstream"
        ));
        assert!(!is_muse_upstream_webhook_passthrough(
            &make_req("GET", "/custom/muse-ai/v1/webhooks/upstream"),
            "/custom/muse-ai/v1/webhooks/upstream"
        ));
        assert!(!is_muse_upstream_webhook_passthrough(
            &make_req("POST", "/custom/muse-ai/v1/create-video"),
            "/custom/muse-ai/v1/create-video"
        ));
        assert!(!is_muse_upstream_webhook_passthrough(
            &make_req("POST", "/custom/muse-ai/v1/webhooks/upstream/extra"),
            "/custom/muse-ai/v1/webhooks/upstream/extra"
        ));
    }
}
