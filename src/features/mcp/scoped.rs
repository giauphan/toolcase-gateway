//! Strict per-module MCP scope isolation, unprefixed tool projection, and endpoint discovery.

use super::builtin_mcp::{call_builtin_module_tool, list_builtin_module_tools};
use super::core_tools;
use super::module_tools::{
    build_module_resource, execute_resolved_module_target_checked, read_module_resource,
    synthesize_targets_for_module, ModuleToolTarget,
};
use super::schema_validation::validate_json_schema;
use super::tools::{call_tool_checked, list_resources, list_tools, read_resource, McpToolError};
use crate::api::mcp::protocol::{McpResource, McpScope, McpTool};
use crate::config::ConfigStore;
use crate::gateway::modules::{ModuleDescriptor, ModuleKind, ModuleStatus, PersonalManifest};
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeResolutionError {
    NotFound(String),
    Disabled(String),
    Internal(String),
}

impl std::fmt::Display for ScopeResolutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(m) | Self::Disabled(m) | Self::Internal(m) => f.write_str(m),
        }
    }
}

fn lookup_module_with_rescan(
    module_id: &str,
    store: &ConfigStore,
) -> Result<(ModuleDescriptor, Option<PersonalManifest>), ScopeResolutionError> {
    {
        let reg = store.module_registry();
        let guard = reg
            .read()
            .map_err(|e| ScopeResolutionError::Internal(e.to_string()))?;
        if let Some(desc) = guard.get_module(module_id) {
            let pm = guard.get_personal_manifest(module_id).cloned();
            return Ok((desc.clone(), pm));
        }
    }

    let _ = store.rescan_addons();
    let reg = store.module_registry();
    let guard = reg
        .read()
        .map_err(|e| ScopeResolutionError::Internal(e.to_string()))?;
    let desc = guard.get_module(module_id).cloned().ok_or_else(|| {
        ScopeResolutionError::NotFound(format!("No MCP module registered with id '{module_id}'"))
    })?;
    let pm = guard.get_personal_manifest(module_id).cloned();
    Ok((desc, pm))
}

/// Verifies that `scope` corresponds to a registered and currently enabled module.
pub fn ensure_scope_available(
    scope: &McpScope,
    store: &ConfigStore,
) -> Result<(), ScopeResolutionError> {
    match scope {
        McpScope::Global | McpScope::Core => Ok(()),
        McpScope::Module(module_id) => {
            let (desc, _) = lookup_module_with_rescan(module_id, store)?;
            if desc.status != ModuleStatus::Enabled {
                return Err(ScopeResolutionError::Disabled(format!(
                    "Module '{module_id}' is currently disabled"
                )));
            }
            Ok(())
        }
    }
}

/// Resolves `(serverInfo.name, serverInfo.version)` for `initialize` responses in `scope`.
pub fn resolve_scope_server_info(scope: &McpScope, store: &ConfigStore) -> (String, String) {
    match scope {
        McpScope::Global => (
            "toolcase-gateway".to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
        ),
        McpScope::Core => (
            "toolcase-gateway/core".to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
        ),
        McpScope::Module(module_id) => {
            if let Ok((desc, _)) = lookup_module_with_rescan(module_id, store) {
                let ver = desc
                    .version
                    .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
                (scope.server_name(), ver)
            } else {
                (scope.server_name(), env!("CARGO_PKG_VERSION").to_string())
            }
        }
    }
}

fn unprefix_tool_for_module(module: &ModuleDescriptor, target: &ModuleToolTarget) -> McpTool {
    let mod_prefix = format!("{}__", module.id);
    let clean_name = target
        .tool
        .name
        .strip_prefix(&mod_prefix)
        .unwrap_or(&target.tool.name)
        .to_string();
    let label_prefix = format!("[{}] ", module.name);
    let clean_desc = target
        .tool
        .description
        .strip_prefix(&label_prefix)
        .unwrap_or(&target.tool.description)
        .to_string();
    McpTool {
        name: clean_name,
        description: clean_desc,
        input_schema: target.tool.input_schema.clone(),
    }
}

fn isolated_tools_for_descriptor(
    module: &ModuleDescriptor,
) -> Vec<(McpTool, Option<ModuleToolTarget>)> {
    let targets = synthesize_targets_for_module(module);
    if !targets.is_empty() {
        return targets
            .into_iter()
            .map(|t| {
                let projected = unprefix_tool_for_module(module, &t);
                (projected, Some(t))
            })
            .collect();
    }
    if module.kind == ModuleKind::BuiltIn {
        return list_builtin_module_tools(&module.id)
            .into_iter()
            .map(|t| (t, None))
            .collect();
    }
    Vec::new()
}

/// Lists MCP tools visible strictly within `scope`.
pub fn list_tools_scoped(scope: &McpScope, store: &ConfigStore) -> Vec<McpTool> {
    match scope {
        McpScope::Global => list_tools(store),
        McpScope::Core => core_tools::list_core_tools(),
        McpScope::Module(module_id) => {
            let Ok((module, _)) = lookup_module_with_rescan(module_id, store) else {
                return Vec::new();
            };
            if module.status != ModuleStatus::Enabled {
                return Vec::new();
            }
            isolated_tools_for_descriptor(&module)
                .into_iter()
                .map(|(tool, _)| tool)
                .collect()
        }
    }
}

fn contains_nul_in_value(val: &Value) -> bool {
    match val {
        Value::String(s) => s.contains('\0'),
        Value::Array(arr) => arr.iter().any(contains_nul_in_value),
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| k.contains('\0') || contains_nul_in_value(v)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

/// Executes an MCP tool call strictly within `scope`, enforcing JSON Schema validation,
/// NUL-byte rejection, and hard cross-module / core-admin privilege isolation.
pub fn call_tool_scoped(
    scope: &McpScope,
    name: &str,
    params: &Value,
    store: &ConfigStore,
) -> Result<Value, McpToolError> {
    if !params.is_object() {
        return Err(McpToolError::InvalidParams(
            "Tool 'arguments' must be a JSON object".to_string(),
        ));
    }
    if name.contains('\0') || contains_nul_in_value(params) {
        return Err(McpToolError::InvalidParams(
            "NUL bytes are prohibited in MCP tool arguments".to_string(),
        ));
    }

    match scope {
        McpScope::Global => call_tool_checked(name, params, store),
        McpScope::Core => {
            let core_list = core_tools::list_core_tools();
            let Some(tool) = core_list.iter().find(|t| t.name == name) else {
                return Err(McpToolError::InvalidParams(format!(
                    "Unknown or unauthorized tool '{name}' on isolated 'core' MCP endpoint"
                )));
            };
            validate_json_schema(params, &tool.input_schema)
                .map_err(McpToolError::InvalidParams)?;
            core_tools::call_core_tool(name, params, store)
                .unwrap_or_else(|| Err(format!("Unknown core tool '{name}'")))
                .map_err(McpToolError::Execution)
        }
        McpScope::Module(module_id) => {
            let (module, pm) = lookup_module_with_rescan(module_id, store)
                .map_err(|e| McpToolError::Execution(e.to_string()))?;
            if module.status != ModuleStatus::Enabled {
                return Err(McpToolError::Execution(format!(
                    "Module '{module_id}' is currently disabled"
                )));
            }

            let mod_prefix = format!("{module_id}__");
            let normalized = name.strip_prefix(&mod_prefix).unwrap_or(name);
            let isolated = isolated_tools_for_descriptor(&module);
            let Some((tool_def, target_opt)) = isolated
                .into_iter()
                .find(|(tool, _)| tool.name == normalized)
            else {
                return Err(McpToolError::InvalidParams(format!(
                    "Unknown or unadvertised tool '{name}' on isolated module MCP '{module_id}'"
                )));
            };

            validate_json_schema(params, &tool_def.input_schema)
                .map_err(McpToolError::InvalidParams)?;

            if let Some(target) = target_opt {
                execute_resolved_module_target_checked(&module, &target, pm, params, store)
            } else {
                call_builtin_module_tool(module_id, &tool_def.name, params, store)
            }
        }
    }
}

/// Lists MCP resources visible strictly within `scope`.
pub fn list_resources_scoped(scope: &McpScope, store: &ConfigStore) -> Vec<McpResource> {
    match scope {
        McpScope::Global => list_resources(store),
        McpScope::Core => core_tools::list_core_resources(),
        McpScope::Module(module_id) => {
            let Ok((module, _)) = lookup_module_with_rescan(module_id, store) else {
                return Vec::new();
            };
            if module.status == ModuleStatus::Enabled {
                vec![build_module_resource(&module)]
            } else {
                Vec::new()
            }
        }
    }
}

/// Reads an MCP resource strictly within `scope`, rejecting cross-module and core config URIs.
pub fn read_resource_scoped(
    scope: &McpScope,
    uri: &str,
    store: &ConfigStore,
) -> Result<Value, String> {
    match scope {
        McpScope::Global => read_resource(uri, store),
        McpScope::Core => core_tools::read_core_resource(uri, store)
            .unwrap_or_else(|| Err(format!("Resource '{uri}' is not accessible on core MCP"))),
        McpScope::Module(module_id) => {
            let expected_uri = format!("gateway://modules/{module_id}");
            if uri.trim_end_matches('/') != expected_uri {
                return Err(format!(
                    "Resource '{uri}' is outside isolated MCP scope for module '{module_id}'"
                ));
            }
            read_module_resource(&expected_uri, store)
        }
    }
}

/// Builds the structured per-module MCP catalog surfaced on `/api/v1/dashboard/overview`.
pub fn describe_all_module_mcp_endpoints(store: &ConfigStore) -> Vec<Value> {
    let guard_auth = store.api_key_guard();
    let global_auth = guard_auth.is_enabled();

    let core_tools_vec: Vec<String> = core_tools::list_core_tools()
        .into_iter()
        .map(|t| t.name)
        .collect();
    let mut entries = vec![json!({
        "id": "core",
        "name": "Gateway Core Admin",
        "kind": "core",
        "status": "enabled",
        "version": env!("CARGO_PKG_VERSION"),
        "namespace": "/mcp/core",
        "streamable_http": "/mcp/core",
        "sse": "/mcp/core/sse",
        "direct_mcp": Value::Null,
        "stdio_command": "toolcase-gateway --mcp --module core",
        "tool_count": core_tools_vec.len(),
        "tools": core_tools_vec,
        "auth_required": global_auth,
        "scoped_key_configured": false
    })];

    let modules = store
        .module_registry()
        .read()
        .map(|r| r.list_modules())
        .unwrap_or_default();

    for module in modules {
        let tool_names: Vec<String> = isolated_tools_for_descriptor(&module)
            .into_iter()
            .map(|(t, _)| t.name)
            .collect();
        let ns = module.namespace.trim_end_matches('/');
        let direct_mcp = if module.kind == ModuleKind::Personal && !ns.is_empty() {
            Some(format!("{ns}/mcp"))
        } else {
            None
        };
        let scoped_key = guard_auth.has_scoped_key_for_module(&module.id);
        entries.push(json!({
            "id": module.id,
            "name": module.name,
            "kind": match module.kind {
                ModuleKind::BuiltIn => "builtin",
                ModuleKind::Personal => "personal",
            },
            "status": match module.status {
                ModuleStatus::Enabled => "enabled",
                ModuleStatus::Disabled => "disabled",
            },
            "version": module.version,
            "namespace": module.namespace,
            "streamable_http": format!("/mcp/{}", module.id),
            "sse": format!("/mcp/{}/sse", module.id),
            "direct_mcp": direct_mcp,
            "stdio_command": format!("toolcase-gateway --mcp --module {}", module.id),
            "tool_count": tool_names.len(),
            "tools": tool_names,
            "auth_required": global_auth || scoped_key,
            "scoped_key_configured": scoped_key
        }));
    }

    entries
}
