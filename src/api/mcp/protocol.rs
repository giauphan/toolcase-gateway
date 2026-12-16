//! Model Context Protocol (MCP) JSON-RPC 2.0 types, scopes, and protocol negotiation.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PARSE_ERROR: i32 = -32700;
pub const INVALID_REQUEST: i32 = -32600;
pub const METHOD_NOT_FOUND: i32 = -32601;
pub const INVALID_PARAMS: i32 = -32602;
pub const INTERNAL_ERROR: i32 = -32603;

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
pub const STREAMABLE_HTTP_PROTOCOL_VERSION: &str = "2025-03-26";

pub const SUPPORTED_MCP_VERSIONS: &[&str] = &[
    "2026-07-28",
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];

/// Execution and discovery scope for an MCP endpoint or session.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum McpScope {
    /// Global gateway MCP control plane (`/mcp`, `--mcp`) exposing core + module tools.
    Global,
    /// Core gateway administration tools only (`/mcp/core`, `--mcp --module core`).
    Core,
    /// Strictly isolated single-module MCP control plane (`/mcp/<module_id>`, `--mcp --module <module_id>`).
    Module(String),
}

impl McpScope {
    pub fn server_name(&self) -> String {
        match self {
            Self::Global => "toolcase-gateway".to_string(),
            Self::Core => "toolcase-gateway/core".to_string(),
            Self::Module(id) => format!("toolcase-gateway/{id}"),
        }
    }

    pub fn target_module_id(&self) -> Option<&str> {
        match self {
            Self::Module(id) => Some(id.as_str()),
            Self::Global | Self::Core => None,
        }
    }
}

/// Negotiates the MCP protocol version requested during `initialize`.
/// Preserves `2024-11-05` when `protocolVersion` is omitted, echoes any supported
/// version verbatim, and returns `2025-03-26` when an unsupported version is requested.
pub fn negotiate_mcp_protocol_version(requested: Option<&str>) -> &'static str {
    let Some(ver) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        return MCP_PROTOCOL_VERSION;
    };
    for &supported in SUPPORTED_MCP_VERSIONS {
        if supported == ver {
            return supported;
        }
    }
    STREAMABLE_HTTP_PROTOCOL_VERSION
}

/// Validates an inbound `MCP-Protocol-Version` HTTP header value per MCP 2025-06-18+.
pub fn is_supported_mcp_protocol_header(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty() && SUPPORTED_MCP_VERSIONS.contains(&trimmed)
}

/// Validates a JSON-RPC 2.0 `id` value (`String`, `Number`, or `Null`).
pub fn is_valid_jsonrpc_id(val: &Value) -> bool {
    val.is_string() || val.is_number() || val.is_null()
}

/// JSON-RPC 2.0 Request or Notification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Option<Value>,
}

/// JSON-RPC 2.0 Response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

/// JSON-RPC 2.0 Error.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcResponse {
    pub fn success(id: Option<Value>, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: Option<Value>, code: i32, message: &str, data: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.to_string(),
                data,
            }),
        }
    }
}

/// MCP Tool definition for `tools/list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema", alias = "input_schema")]
    pub input_schema: Value,
}

impl From<crate::modules::manifest::ModuleToolDefinition> for McpTool {
    fn from(def: crate::modules::manifest::ModuleToolDefinition) -> Self {
        Self {
            name: def.name,
            description: def.description,
            input_schema: def.input_schema,
        }
    }
}

impl From<&crate::modules::manifest::ModuleToolDefinition> for McpTool {
    fn from(def: &crate::modules::manifest::ModuleToolDefinition) -> Self {
        Self {
            name: def.name.clone(),
            description: def.description.clone(),
            input_schema: def.input_schema.clone(),
        }
    }
}

/// MCP Resource definition for `resources/list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpResource {
    pub uri: String,
    pub name: String,
    pub description: String,
    #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_json_rpc_serialization_and_version_negotiation() {
        let resp =
            JsonRpcResponse::success(Some(Value::from(1)), serde_json::json!({"status": "ok"}));
        let str_rep = serde_json::to_string(&resp).unwrap();
        assert!(str_rep.contains("\"jsonrpc\":\"2.0\""));
        assert!(str_rep.contains("\"id\":1"));

        assert_eq!(negotiate_mcp_protocol_version(None), "2024-11-05");
        assert_eq!(
            negotiate_mcp_protocol_version(Some("2025-11-25")),
            "2025-11-25"
        );
        assert_eq!(
            negotiate_mcp_protocol_version(Some("2025-03-26")),
            "2025-03-26"
        );
        assert_eq!(
            negotiate_mcp_protocol_version(Some("1999-01-01")),
            "2025-03-26"
        );
        assert!(is_supported_mcp_protocol_header("2025-06-18"));
        assert!(!is_supported_mcp_protocol_header("1999-01-01"));
    }
}
