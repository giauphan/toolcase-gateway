//! MCP API adapters: JSON-RPC 2.0 protocol, scoped routing, SSE sessions, and transports.

pub mod protocol;
pub mod routing;
pub mod sse;
pub mod transport;

pub use protocol::{
    JsonRpcError, JsonRpcRequest, JsonRpcResponse, McpResource, McpScope, McpTool,
    SUPPORTED_MCP_VERSIONS,
};
pub use routing::{enforce_mcp_origin_and_version_headers, parse_mcp_http_route, ParsedMcpRoute};
pub use transport::{
    handle_http_mcp, parse_stdio_mcp_scope, process_json_rpc, process_json_rpc_scoped,
    run_stdio_transport, run_stdio_transport_scoped,
};
