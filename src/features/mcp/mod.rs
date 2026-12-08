//! Feature module for the MCP control plane.

pub mod core_tools;
pub mod module_tools;
pub mod schema_validation;
pub mod tools;

#[cfg(test)]
mod tests;

pub use tools::{
    call_tool, call_tool_checked, list_resources, list_tools, read_resource, McpToolError,
};
