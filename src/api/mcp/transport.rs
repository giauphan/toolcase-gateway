//! MCP Server transport adapters: Scoped Stdio, Streamable HTTP, and SSE.

use crate::api::mcp::protocol::{
    is_valid_jsonrpc_id, negotiate_mcp_protocol_version, JsonRpcResponse, McpScope, INTERNAL_ERROR,
    INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR,
};
use crate::api::mcp::routing::{
    enforce_mcp_origin_and_version_headers, parse_mcp_http_route, McpEndpointKind,
};
use crate::api::mcp::sse::SessionScopeCheck;
use crate::config::ConfigStore;
use crate::features::mcp::ScopeResolutionError;
use crate::http::Request;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::net::TcpStream;

const MAX_JSONRPC_BATCH_SIZE: usize = 64;

/// Dispatches a JSON-RPC 2.0 request (single or batch) on the global MCP control plane.
pub fn process_json_rpc(raw_line: &str, store: &ConfigStore) -> Option<String> {
    process_json_rpc_scoped(raw_line, store, &McpScope::Global)
}

/// Dispatches a JSON-RPC 2.0 request (single object or batch array) within `scope`.
/// Notifications that do not require responses return `None`.
pub fn process_json_rpc_scoped(
    raw_line: &str,
    store: &ConfigStore,
    scope: &McpScope,
) -> Option<String> {
    let parsed: Value = match serde_json::from_str(raw_line) {
        Ok(v) => v,
        Err(e) => {
            let resp =
                JsonRpcResponse::error(None, PARSE_ERROR, &format!("Parse error: {e}"), None);
            return Some(serde_json::to_string(&resp).unwrap_or_default());
        }
    };

    if let Some(batch) = parsed.as_array() {
        if batch.is_empty() {
            let resp = JsonRpcResponse::error(
                None,
                INVALID_REQUEST,
                "Invalid Request: empty JSON-RPC batch",
                None,
            );
            return Some(serde_json::to_string(&resp).unwrap_or_default());
        }
        if batch.len() > MAX_JSONRPC_BATCH_SIZE {
            let resp = JsonRpcResponse::error(
                None,
                INVALID_REQUEST,
                &format!(
                    "Invalid Request: JSON-RPC batch exceeds maximum size ({MAX_JSONRPC_BATCH_SIZE})"
                ),
                None,
            );
            return Some(serde_json::to_string(&resp).unwrap_or_default());
        }
        let mut out = Vec::with_capacity(batch.len());
        for item in batch {
            if let Some(resp) = process_single_value(item, store, scope) {
                out.push(resp);
            }
        }
        if out.is_empty() {
            return None;
        }
        return Some(serde_json::to_string(&out).unwrap_or_default());
    }

    process_single_value(&parsed, store, scope)
        .map(|resp| serde_json::to_string(&resp).unwrap_or_default())
}

fn process_single_value(
    val: &Value,
    store: &ConfigStore,
    scope: &McpScope,
) -> Option<JsonRpcResponse> {
    let Some(obj) = val.as_object() else {
        return Some(JsonRpcResponse::error(
            None,
            INVALID_REQUEST,
            "Invalid Request: expected JSON object",
            None,
        ));
    };

    let has_id = obj.contains_key("id");
    let req_id = match obj.get("id") {
        None => None,
        Some(v) if is_valid_jsonrpc_id(v) => Some(v.clone()),
        Some(_) => {
            return Some(JsonRpcResponse::error(
                None,
                INVALID_REQUEST,
                "Invalid Request: 'id' must be string, number, or null",
                None,
            ));
        }
    };

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(JsonRpcResponse::error(
            req_id,
            INVALID_REQUEST,
            "Invalid JSON-RPC version: must be '2.0'",
            None,
        ));
    }

    let Some(method) = obj
        .get("method")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
    else {
        return Some(JsonRpcResponse::error(
            req_id,
            INVALID_REQUEST,
            "Invalid Request: 'method' must be a non-empty string",
            None,
        ));
    };

    if let Some(params) = obj.get("params") {
        if !params.is_object() && !params.is_array() && !params.is_null() {
            return Some(JsonRpcResponse::error(
                req_id,
                INVALID_REQUEST,
                "Invalid Request: 'params' must be an object or array",
                None,
            ));
        }
    }

    if !has_id {
        return None;
    }

    Some(dispatch_rpc_method(
        method,
        req_id,
        obj.get("params"),
        store,
        scope,
    ))
}

fn dispatch_rpc_method(
    method: &str,
    req_id: Option<Value>,
    raw_params: Option<&Value>,
    store: &ConfigStore,
    scope: &McpScope,
) -> JsonRpcResponse {
    match method {
        "initialize" => {
            let requested_ver = raw_params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str);
            let negotiated = negotiate_mcp_protocol_version(requested_ver);
            let (server_name, server_version) =
                crate::features::mcp::resolve_scope_server_info(scope, store);
            let result = json!({
                "protocolVersion": negotiated,
                "serverInfo": {
                    "name": server_name,
                    "version": server_version
                },
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false },
                    "prompts": { "listChanged": false }
                }
            });
            JsonRpcResponse::success(req_id, result)
        }
        "notifications/initialized" | "initialized" | "ping" => {
            JsonRpcResponse::success(req_id, json!({}))
        }
        m if m.starts_with("notifications/") => JsonRpcResponse::success(req_id, json!({})),
        "tools/list" => {
            let tools = crate::features::mcp::list_tools_scoped(scope, store);
            JsonRpcResponse::success(req_id, json!({ "tools": tools }))
        }
        "tools/call" => dispatch_tools_call(req_id, raw_params, store, scope),
        "resources/list" => {
            let resources = crate::features::mcp::list_resources_scoped(scope, store);
            JsonRpcResponse::success(req_id, json!({ "resources": resources }))
        }
        "resources/templates/list" => {
            JsonRpcResponse::success(req_id, json!({ "resourceTemplates": [] }))
        }
        "prompts/list" => JsonRpcResponse::success(req_id, json!({ "prompts": [] })),
        "resources/read" => {
            let Some(uri) = raw_params
                .and_then(|p| p.get("uri"))
                .and_then(Value::as_str)
            else {
                return JsonRpcResponse::error(
                    req_id,
                    INVALID_PARAMS,
                    "Missing 'uri' in params",
                    None,
                );
            };
            match crate::features::mcp::read_resource_scoped(scope, uri, store) {
                Ok(val) => JsonRpcResponse::success(req_id, val),
                Err(err_msg) => JsonRpcResponse::error(
                    req_id,
                    INTERNAL_ERROR,
                    &format!("Resource read error: {err_msg}"),
                    None,
                ),
            }
        }
        _ => JsonRpcResponse::error(
            req_id,
            METHOD_NOT_FOUND,
            &format!("Method '{method}' not found"),
            None,
        ),
    }
}

fn dispatch_tools_call(
    req_id: Option<Value>,
    raw_params: Option<&Value>,
    store: &ConfigStore,
    scope: &McpScope,
) -> JsonRpcResponse {
    let Some(params) = raw_params.and_then(Value::as_object) else {
        return JsonRpcResponse::error(
            req_id,
            INVALID_PARAMS,
            "Invalid params: 'tools/call' expects a JSON object",
            None,
        );
    };
    let Some(name) = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
    else {
        return JsonRpcResponse::error(
            req_id,
            INVALID_PARAMS,
            "Missing tool 'name' in params",
            None,
        );
    };
    if name.contains('\0') {
        return JsonRpcResponse::error(
            req_id,
            INVALID_PARAMS,
            "Invalid tool 'name': NUL bytes are prohibited",
            None,
        );
    }
    let empty_args = json!({});
    let args = match params.get("arguments") {
        None | Some(Value::Null) => &empty_args,
        Some(v) => v,
    };

    match crate::features::mcp::call_tool_scoped(scope, name, args, store) {
        Ok(val) => JsonRpcResponse::success(req_id, val),
        Err(crate::features::mcp::McpToolError::InvalidParams(err_msg)) => JsonRpcResponse::error(
            req_id,
            INVALID_PARAMS,
            &format!("Invalid tool arguments: {err_msg}"),
            None,
        ),
        Err(crate::features::mcp::McpToolError::Execution(err_msg)) => JsonRpcResponse::error(
            req_id,
            INTERNAL_ERROR,
            &format!("Tool execution error: {err_msg}"),
            None,
        ),
    }
}

/// Parses CLI arguments for `--mcp`, `--mcp=<module_id>`, or `--mcp --module <module_id>`.
pub fn parse_stdio_mcp_scope(args: &[String]) -> Option<Result<McpScope, String>> {
    let mut mcp_flag = false;
    let mut target_mod: Option<String> = None;
    let mut idx = 0;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--mcp" || arg == "--mcp-stdio" || arg == "-mcp" {
            mcp_flag = true;
        } else if let Some(val) = arg
            .strip_prefix("--mcp=")
            .or_else(|| arg.strip_prefix("--mcp-module="))
        {
            mcp_flag = true;
            target_mod = Some(val.trim().to_string());
        } else if arg == "--module" || arg == "--mcp-module" {
            let Some(next) = args.get(idx + 1) else {
                return Some(Err(format!("{arg} requires a module ID")));
            };
            target_mod = Some(next.trim().to_string());
            idx += 1;
        }
        idx += 1;
    }
    if !mcp_flag {
        return None;
    }
    match target_mod.as_deref() {
        None | Some("") | Some("all") | Some("global") => Some(Ok(McpScope::Global)),
        Some("core") => Some(Ok(McpScope::Core)),
        Some(id)
            if id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') =>
        {
            Some(Ok(McpScope::Module(id.to_string())))
        }
        Some(bad) => Some(Err(format!("Invalid MCP module identifier '{bad}'"))),
    }
}

pub fn run_stdio_transport(store: &ConfigStore) -> io::Result<()> {
    run_stdio_transport_scoped(store, &McpScope::Global)
}

pub fn run_stdio_transport_scoped(store: &ConfigStore, scope: &McpScope) -> io::Result<()> {
    if let Err(err) = crate::features::mcp::ensure_scope_available(scope, store) {
        return Err(io::Error::new(io::ErrorKind::NotFound, err.to_string()));
    }
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let reader = stdin.lock();

    for line_result in reader.lines() {
        let line = line_result?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(resp) = process_json_rpc_scoped(&line, store, scope) {
            writeln!(stdout, "{resp}")?;
            stdout.flush()?;
        }
    }

    Ok(())
}

pub fn handle_http_mcp(
    client: &mut TcpStream,
    request: &Request,
    store: &ConfigStore,
    clean_path: &str,
) -> io::Result<Option<u16>> {
    let Some(parsed_route) = parse_mcp_http_route(clean_path) else {
        return Ok(None);
    };

    let cors_header = match enforce_mcp_origin_and_version_headers(client, request, store)? {
        Ok(hdr) => hdr,
        Err(code) => return Ok(Some(code)),
    };

    if let Err(err) = crate::features::mcp::ensure_scope_available(&parsed_route.scope, store) {
        let (code, reason) = match err {
            ScopeResolutionError::NotFound(_) => (404, "Not Found"),
            ScopeResolutionError::Disabled(_) => (503, "Service Unavailable"),
            ScopeResolutionError::Internal(_) => (500, "Internal Server Error"),
        };
        crate::http::write_error(client, code, reason, &err.to_string())?;
        return Ok(Some(code));
    }

    if request.method.eq_ignore_ascii_case("get") {
        if parsed_route.kind == McpEndpointKind::Sse {
            let status = super::sse::handle_sse_stream_scoped(
                client,
                &cors_header,
                parsed_route.scope,
                &parsed_route.streamable_base,
            )?;
            return Ok(Some(status));
        }

        let body = json!({
            "error": format!(
                "GET not allowed on {}; use POST {} for Streamable HTTP or GET {} for SSE",
                parsed_route.streamable_base, parsed_route.streamable_base, parsed_route.sse_path
            )
        })
        .to_string();
        write_mcp_response(
            client,
            "405 Method Not Allowed",
            Some("Allow: POST, GET, DELETE\r\n"),
            &cors_header,
            Some(("application/json", body.as_bytes())),
        )?;
        return Ok(Some(405));
    }

    if request.method.eq_ignore_ascii_case("delete") {
        return handle_mcp_delete(client, request, &parsed_route.scope, &cors_header);
    }

    if request.method.eq_ignore_ascii_case("post") {
        let has_origin = request
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("origin"));
        return handle_mcp_post(
            client,
            request,
            store,
            &parsed_route.scope,
            &cors_header,
            has_origin,
        );
    }

    let body = json!({
        "error": format!(
            "Method not allowed; use POST {}, DELETE {}, or GET {}",
            parsed_route.streamable_base, parsed_route.streamable_base, parsed_route.sse_path
        )
    })
    .to_string();
    write_mcp_response(
        client,
        "405 Method Not Allowed",
        Some("Allow: POST, GET, DELETE\r\n"),
        &cors_header,
        Some(("application/json", body.as_bytes())),
    )?;
    Ok(Some(405))
}

fn handle_mcp_delete(
    client: &mut TcpStream,
    request: &Request,
    scope: &McpScope,
    cors_header: &str,
) -> io::Result<Option<u16>> {
    let Some(session_id) = super::sse::extract_session_id(request) else {
        write_mcp_response(client, "204 No Content", None, cors_header, None)?;
        return Ok(Some(204));
    };
    match super::sse::terminate_session_scoped(&session_id, scope) {
        SessionScopeCheck::Matched => {
            write_mcp_response(client, "204 No Content", None, cors_header, None)?;
            Ok(Some(204))
        }
        SessionScopeCheck::NotFound => {
            let body = br#"{"error":"MCP session not found or expired"}"#;
            write_mcp_response(
                client,
                "404 Not Found",
                None,
                cors_header,
                Some(("application/json", body)),
            )?;
            Ok(Some(404))
        }
        SessionScopeCheck::ScopeMismatch => {
            let body = br#"{"error":"MCP session does not belong to this module scope"}"#;
            write_mcp_response(
                client,
                "403 Forbidden",
                None,
                cors_header,
                Some(("application/json", body)),
            )?;
            Ok(Some(403))
        }
    }
}

fn handle_mcp_post(
    client: &mut TcpStream,
    request: &Request,
    store: &ConfigStore,
    scope: &McpScope,
    cors_header: &str,
    has_origin: bool,
) -> io::Result<Option<u16>> {
    let has_ct = request
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"));
    let is_json =
        has_ct.is_some_and(|(_, ct)| ct.to_ascii_lowercase().starts_with("application/json"));

    if (has_origin && !is_json) || (!has_origin && has_ct.is_some() && !is_json) {
        crate::http::write_error(
            client,
            415,
            "Unsupported Media Type",
            "MCP endpoint expects Content-Type: application/json",
        )?;
        return Ok(Some(415));
    }

    let session_id = super::sse::extract_session_id(request);
    if let Some(ref sid) = session_id {
        match super::sse::check_session_scope(sid, scope) {
            SessionScopeCheck::Matched => {}
            SessionScopeCheck::NotFound => {
                let body = br#"{"error":"SSE session not found or expired"}"#;
                write_mcp_response(
                    client,
                    "404 Not Found",
                    None,
                    cors_header,
                    Some(("application/json", body)),
                )?;
                return Ok(Some(404));
            }
            SessionScopeCheck::ScopeMismatch => {
                let body = br#"{"error":"Forbidden: SSE session belongs to a different MCP module scope"}"#;
                write_mcp_response(
                    client,
                    "403 Forbidden",
                    None,
                    cors_header,
                    Some(("application/json", body)),
                )?;
                return Ok(Some(403));
            }
        }
    }

    let req_str = String::from_utf8_lossy(&request.body);
    let resp_json_opt = process_json_rpc_scoped(&req_str, store, scope);

    if let Some(sid) = session_id {
        return handle_sse_session_dispatch(client, cors_header, &sid, resp_json_opt);
    }

    if let Some(resp_json) = resp_json_opt {
        write_mcp_response(
            client,
            "200 OK",
            None,
            cors_header,
            Some(("application/json", resp_json.as_bytes())),
        )?;
        return Ok(Some(200));
    }

    write_mcp_response(client, "202 Accepted", None, cors_header, None)?;
    Ok(Some(202))
}

fn handle_sse_session_dispatch(
    client: &mut TcpStream,
    cors_header: &str,
    session_id: &str,
    resp_json_opt: Option<String>,
) -> io::Result<Option<u16>> {
    if let Some(resp_json) = resp_json_opt {
        if super::sse::send_to_session(session_id, resp_json) {
            write_mcp_response(client, "202 Accepted", None, cors_header, None)?;
            return Ok(Some(202));
        }
        let body = br#"{"error":"SSE session not found or expired"}"#;
        write_mcp_response(
            client,
            "404 Not Found",
            None,
            cors_header,
            Some(("application/json", body)),
        )?;
        return Ok(Some(404));
    }
    write_mcp_response(client, "202 Accepted", None, cors_header, None)?;
    Ok(Some(202))
}

fn write_mcp_response(
    client: &mut TcpStream,
    status_line: &str,
    extra_headers: Option<&str>,
    cors_header: &str,
    payload: Option<(&str, &[u8])>,
) -> io::Result<()> {
    let extra = extra_headers.unwrap_or("");
    if let Some((content_type, data)) = payload {
        let head = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n{extra}{cors_header}Content-Length: {}\r\nConnection: close\r\n\r\n",
            data.len()
        );
        client.write_all(head.as_bytes())?;
        client.write_all(data)?;
    } else {
        let head = format!(
            "HTTP/1.1 {status_line}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n{extra}{cors_header}Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        client.write_all(head.as_bytes())?;
    }
    client.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::mcp::protocol::MCP_PROTOCOL_VERSION;

    #[test]
    fn test_mcp_initialize_batch_and_ping_flow() {
        let store = ConfigStore::new(
            crate::config::Config::default(),
            std::path::PathBuf::from("/tmp/mcp_test.env"),
        );

        let init_req = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
        let init_resp = process_json_rpc(init_req, &store).unwrap();
        let val: Value = serde_json::from_str(&init_resp).unwrap();
        assert_eq!(val["id"], 1);
        assert_eq!(val["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);

        let note = r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#;
        assert!(process_json_rpc(note, &store).is_none());

        let batch = r#"[{"jsonrpc":"2.0","method":"notifications/initialized"},{"jsonrpc":"2.0","id":2,"method":"ping"}]"#;
        let batch_resp = process_json_rpc(batch, &store).unwrap();
        let arr: Value = serde_json::from_str(&batch_resp).unwrap();
        assert_eq!(arr.as_array().unwrap().len(), 1);
        assert_eq!(arr[0]["id"], 2);

        let bad_ver_no_id = r#"{"jsonrpc":"1.0","method":"ping"}"#;
        let bad_resp = process_json_rpc(bad_ver_no_id, &store).unwrap();
        let val: Value = serde_json::from_str(&bad_resp).unwrap();
        assert_eq!(val["error"]["code"], INVALID_REQUEST);
        assert!(val["id"].is_null());
    }

    #[test]
    fn test_mcp_rejects_oversized_jsonrpc_batch() {
        let store = ConfigStore::new(
            crate::config::Config::default(),
            std::path::PathBuf::from("/tmp/mcp_test_oversized.env"),
        );
        let items: Vec<Value> = (0..=MAX_JSONRPC_BATCH_SIZE)
            .map(|i| json!({"jsonrpc": "2.0", "id": i, "method": "ping"}))
            .collect();
        let raw = serde_json::to_string(&items).unwrap();
        let resp = process_json_rpc(&raw, &store).unwrap();
        let val: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(val["error"]["code"], INVALID_REQUEST);
    }
}
