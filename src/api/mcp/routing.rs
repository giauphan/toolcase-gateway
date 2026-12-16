//! Scoped MCP route parser and HTTP security header validators (`Origin`, `MCP-Protocol-Version`).

use super::protocol::{is_supported_mcp_protocol_header, McpScope};
use crate::config::ConfigStore;
use crate::http::{header_value, Request};
use std::io;
use std::net::TcpStream;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpEndpointKind {
    StreamableHttp,
    Sse,
    Messages,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMcpRoute {
    pub scope: McpScope,
    pub kind: McpEndpointKind,
    pub streamable_base: String,
    pub sse_path: String,
    pub path_token: Option<String>,
}

fn is_safe_module_slug(seg: &str) -> bool {
    !seg.is_empty()
        && seg.len() <= 64
        && seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn is_safe_path_token(tok: &str) -> bool {
    !tok.is_empty()
        && tok.len() <= 256
        && !tok.contains('/')
        && !tok.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

/// Parses global, core, per-module (`/mcp/<module_id>...`), path-token (`/t/<token>`),
/// and built-in namespace MCP routes (`/omniroute/mcp`, `/muse-ai/mcp`, `/jev/mcp`).
pub fn parse_mcp_http_route(clean_path: &str) -> Option<ParsedMcpRoute> {
    match clean_path {
        "/mcp" => {
            return Some(ParsedMcpRoute {
                scope: McpScope::Global,
                kind: McpEndpointKind::StreamableHttp,
                streamable_base: "/mcp".to_string(),
                sse_path: "/mcp/sse".to_string(),
                path_token: None,
            });
        }
        "/mcp/sse" | "/sse" => {
            return Some(ParsedMcpRoute {
                scope: McpScope::Global,
                kind: McpEndpointKind::Sse,
                streamable_base: "/mcp".to_string(),
                sse_path: "/mcp/sse".to_string(),
                path_token: None,
            });
        }
        "/mcp/messages" => {
            return Some(ParsedMcpRoute {
                scope: McpScope::Global,
                kind: McpEndpointKind::Messages,
                streamable_base: "/mcp".to_string(),
                sse_path: "/mcp/sse".to_string(),
                path_token: None,
            });
        }
        "/omniroute/mcp" | "/ominroute/mcp" => {
            return Some(builtin_ns_route(
                "omniroute",
                clean_path,
                McpEndpointKind::StreamableHttp,
            ));
        }
        "/omniroute/mcp/sse" | "/ominroute/mcp/sse" => {
            let base = clean_path.trim_end_matches("/sse");
            return Some(builtin_ns_route("omniroute", base, McpEndpointKind::Sse));
        }
        "/muse-ai/mcp" => {
            return Some(builtin_ns_route(
                "muse",
                "/muse-ai/mcp",
                McpEndpointKind::StreamableHttp,
            ));
        }
        "/muse-ai/mcp/sse" => {
            return Some(builtin_ns_route(
                "muse",
                "/muse-ai/mcp",
                McpEndpointKind::Sse,
            ));
        }
        "/jev/mcp" | "/jev-ai/mcp" => {
            return Some(builtin_ns_route(
                "jev",
                clean_path,
                McpEndpointKind::StreamableHttp,
            ));
        }
        "/jev/mcp/sse" | "/jev-ai/mcp/sse" => {
            let base = clean_path.trim_end_matches("/sse");
            return Some(builtin_ns_route("jev", base, McpEndpointKind::Sse));
        }
        _ => {}
    }

    let rest = clean_path.strip_prefix("/mcp/")?;
    let segments: Vec<&str> = rest.split('/').collect();

    // Global path-token route: /mcp/t/<token>[/sse|/messages]
    if segments.first().copied() == Some("t") {
        let token = *segments.get(1)?;
        if !is_safe_path_token(token) {
            return None;
        }
        let kind = match segments.get(2).copied() {
            None => McpEndpointKind::StreamableHttp,
            Some("sse") if segments.len() == 3 => McpEndpointKind::Sse,
            Some("messages") if segments.len() == 3 => McpEndpointKind::Messages,
            _ => return None,
        };
        if segments.len() > 3 {
            return None;
        }
        let base = format!("/mcp/t/{token}");
        return Some(ParsedMcpRoute {
            scope: McpScope::Global,
            kind,
            sse_path: format!("{base}/sse"),
            streamable_base: base,
            path_token: Some(token.to_string()),
        });
    }

    let target = *segments.first()?;
    if !is_safe_module_slug(target) || matches!(target, "sse" | "messages" | "t") {
        return None;
    }
    let scope = if target == "core" {
        McpScope::Core
    } else {
        McpScope::Module(target.to_string())
    };

    match segments.as_slice() {
        [_] => Some(ParsedMcpRoute {
            scope,
            kind: McpEndpointKind::StreamableHttp,
            streamable_base: format!("/mcp/{target}"),
            sse_path: format!("/mcp/{target}/sse"),
            path_token: None,
        }),
        [_, "sse"] => Some(ParsedMcpRoute {
            scope,
            kind: McpEndpointKind::Sse,
            streamable_base: format!("/mcp/{target}"),
            sse_path: format!("/mcp/{target}/sse"),
            path_token: None,
        }),
        [_, "messages"] => Some(ParsedMcpRoute {
            scope,
            kind: McpEndpointKind::Messages,
            streamable_base: format!("/mcp/{target}"),
            sse_path: format!("/mcp/{target}/sse"),
            path_token: None,
        }),
        [_, "t", token] if is_safe_path_token(token) => {
            let base = format!("/mcp/{target}/t/{token}");
            Some(ParsedMcpRoute {
                scope,
                kind: McpEndpointKind::StreamableHttp,
                sse_path: format!("{base}/sse"),
                streamable_base: base,
                path_token: Some((*token).to_string()),
            })
        }
        [_, "t", token, "sse"] if is_safe_path_token(token) => {
            let base = format!("/mcp/{target}/t/{token}");
            Some(ParsedMcpRoute {
                scope,
                kind: McpEndpointKind::Sse,
                sse_path: format!("{base}/sse"),
                streamable_base: base,
                path_token: Some((*token).to_string()),
            })
        }
        [_, "t", token, "messages"] if is_safe_path_token(token) => {
            let base = format!("/mcp/{target}/t/{token}");
            Some(ParsedMcpRoute {
                scope,
                kind: McpEndpointKind::Messages,
                sse_path: format!("{base}/sse"),
                streamable_base: base,
                path_token: Some((*token).to_string()),
            })
        }
        _ => None,
    }
}

fn builtin_ns_route(id: &str, base: &str, kind: McpEndpointKind) -> ParsedMcpRoute {
    ParsedMcpRoute {
        scope: McpScope::Module(id.to_string()),
        kind,
        streamable_base: base.to_string(),
        sse_path: format!("{base}/sse"),
        path_token: None,
    }
}

/// Returns `true` when `clean_path` is a direct personal-module MCP path (e.g. `/custom/<mod>/mcp`).
pub fn is_direct_module_mcp_subpath(clean_path: &str) -> bool {
    clean_path.starts_with("/custom/")
        && (clean_path.ends_with("/mcp")
            || clean_path.ends_with("/mcp/sse")
            || clean_path.contains("/mcp/"))
}

/// Validates browser `Origin` (DNS-rebinding defense) and `MCP-Protocol-Version` headers.
/// Returns `Ok(Err(status_code))` if rejected and already written to `client`, or `Ok(Ok(cors_header))` if valid.
pub fn enforce_mcp_origin_and_version_headers(
    client: &mut TcpStream,
    request: &Request,
    store: &ConfigStore,
) -> io::Result<Result<String, u16>> {
    let origin_hdr = header_value(&request.headers, "origin");
    let cors_header = if let Some(origin) = origin_hdr {
        let allowed = crate::http::is_loopback_origin(origin)
            || store.api_key_guard().is_allowed_mcp_origin(origin);
        if !allowed {
            crate::http::write_error(
                client,
                403,
                "Forbidden",
                "Cross-origin MCP requests from untrusted origins are prohibited",
            )?;
            return Ok(Err(403));
        }
        format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n")
    } else {
        String::new()
    };

    if let Some(ver_hdr) = header_value(&request.headers, "mcp-protocol-version") {
        if !is_supported_mcp_protocol_header(ver_hdr) {
            crate::http::write_error(
                client,
                400,
                "Bad Request",
                &format!("Unsupported MCP-Protocol-Version header '{ver_hdr}'"),
            )?;
            return Ok(Err(400));
        }
    }

    Ok(Ok(cors_header))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_global_core_module_and_path_token_mcp_routes() {
        let g = parse_mcp_http_route("/mcp").unwrap();
        assert_eq!(g.scope, McpScope::Global);
        assert_eq!(g.kind, McpEndpointKind::StreamableHttp);

        let c = parse_mcp_http_route("/mcp/core").unwrap();
        assert_eq!(c.scope, McpScope::Core);

        let m = parse_mcp_http_route("/mcp/proxy-guard").unwrap();
        assert_eq!(m.scope, McpScope::Module("proxy-guard".into()));
        assert_eq!(m.streamable_base, "/mcp/proxy-guard");
        assert_eq!(m.sse_path, "/mcp/proxy-guard/sse");
        assert_eq!(m.path_token, None);

        let ms = parse_mcp_http_route("/mcp/proxy-guard/sse").unwrap();
        assert_eq!(ms.scope, McpScope::Module("proxy-guard".into()));
        assert_eq!(ms.kind, McpEndpointKind::Sse);

        let mt = parse_mcp_http_route("/mcp/muse-ai/t/sec_123").unwrap();
        assert_eq!(mt.scope, McpScope::Module("muse-ai".into()));
        assert_eq!(mt.path_token.as_deref(), Some("sec_123"));
        assert_eq!(mt.streamable_base, "/mcp/muse-ai/t/sec_123");

        let mts = parse_mcp_http_route("/mcp/muse-ai/t/sec_123/sse").unwrap();
        assert_eq!(mts.kind, McpEndpointKind::Sse);
        assert_eq!(mts.path_token.as_deref(), Some("sec_123"));

        assert!(parse_mcp_http_route("/mcp/bad..slug").is_none());
        assert!(parse_mcp_http_route("/v1/chat/completions").is_none());
    }
}
