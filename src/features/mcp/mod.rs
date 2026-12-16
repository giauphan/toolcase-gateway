//! Feature module for the MCP control plane (global, core, and isolated per-module scopes).

pub mod builtin_mcp;
pub mod core_tools;
pub mod module_tools;
pub mod schema_validation;
pub mod scoped;
pub mod tools;

#[cfg(test)]
mod tests;

pub use scoped::{
    call_tool_scoped, describe_all_module_mcp_endpoints, ensure_scope_available,
    list_resources_scoped, list_tools_scoped, read_resource_scoped, resolve_scope_server_info,
    ScopeResolutionError,
};
pub use tools::{
    call_tool, call_tool_checked, list_resources, list_tools, read_resource, McpToolError,
};
