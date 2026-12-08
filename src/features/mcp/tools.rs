//! Application use cases for MCP control plane tools and resources.
//! Facade orchestrating core gateway management tools and module-contributed tools.

use super::core_tools;
use super::module_tools;
use super::schema_validation::validate_json_schema;

pub use super::core_tools::{list_core_resources, list_core_tools};
pub use super::module_tools::{list_module_resources, list_module_tools};
use crate::api::mcp::protocol::{McpResource, McpTool};
use crate::config::ConfigStore;
use serde_json::Value;

/// Structured error separating MCP schema validation failures (`-32602`) from execution errors (`-32603`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpToolError {
    InvalidParams(String),
    Execution(String),
}

impl std::fmt::Display for McpToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidParams(msg) | Self::Execution(msg) => f.write_str(msg),
        }
    }
}

/// Returns the complete aggregated registry of core gateway tools and active module tools.
pub fn list_tools(store: &ConfigStore) -> Vec<McpTool> {
    let mut tools = core_tools::list_core_tools();
    tools.extend(module_tools::list_module_tools(store));
    tools
}

/// Returns the complete aggregated registry of core gateway resources and module resources.
pub fn list_resources(store: &ConfigStore) -> Vec<McpResource> {
    let mut resources = core_tools::list_core_resources();
    resources.extend(module_tools::list_module_resources(store));
    resources
}

/// Validates `params` against the tool's declared `inputSchema` and executes the tool.
pub fn call_tool_checked(
    name: &str,
    params: &Value,
    store: &ConfigStore,
) -> Result<Value, McpToolError> {
    if !params.is_object() {
        return Err(McpToolError::InvalidParams(
            "Tool 'arguments' must be a JSON object".to_string(),
        ));
    }
    if let Some(tool) = list_tools(store).into_iter().find(|t| t.name == name) {
        validate_json_schema(params, &tool.input_schema).map_err(McpToolError::InvalidParams)?;
    }
    if let Some(res) = core_tools::call_core_tool(name, params, store) {
        return res.map_err(McpToolError::Execution);
    }
    module_tools::call_module_tool(name, params, store).map_err(McpToolError::Execution)
}

/// Executes an MCP tool call by name, delegating to core tools or module tools.
pub fn call_tool(name: &str, params: &Value, store: &ConfigStore) -> Result<Value, String> {
    call_tool_checked(name, params, store).map_err(|err| err.to_string())
}

/// Reads an MCP resource by URI, delegating to core resources or module resources.
pub fn read_resource(uri: &str, store: &ConfigStore) -> Result<Value, String> {
    if let Some(res) = core_tools::read_core_resource(uri, store) {
        return res;
    }
    module_tools::read_module_resource(uri, store)
}
