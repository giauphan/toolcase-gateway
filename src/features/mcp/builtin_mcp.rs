//! Isolated MCP tools for built-in gateway modules (`omniroute`, `muse`, `jev`)
//! when accessed through their dedicated per-module MCP endpoints (`/mcp/<module_id>`).

use super::tools::McpToolError;
use crate::api::mcp::protocol::McpTool;
use crate::config::ConfigStore;
use crate::features::har::safe_ws_url;
use crate::features::mask_key;
use serde_json::{json, Value};

/// Lists isolated MCP tools exposed on `/mcp/<module_id>` for built-in platform modules.
pub fn list_builtin_module_tools(module_id: &str) -> Vec<McpTool> {
    match module_id {
        "omniroute" => vec![
            McpTool {
                name: "get_status".to_string(),
                description: "Inspect OmniRoute upstream LLM proxy target, default model, failover chain, and I/O timeout.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
            McpTool {
                name: "list_models".to_string(),
                description: "Return configured OmniRoute default and fallback model identifiers.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
        ],
        "muse" => vec![
            McpTool {
                name: "get_pool_status".to_string(),
                description: "Inspect built-in Muse AI multi-account pool health, cooldowns, active workers, and queue capacity (with masked credentials).".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
            McpTool {
                name: "cleanup_threads".to_string(),
                description: "Trigger a Muse AI thread and expired job retention cleanup cycle.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "ttl_secs": {
                            "type": "integer",
                            "minimum": 0,
                            "maximum": 2592000,
                            "description": "Optional retention threshold in seconds (defaults to configured museai_thread_retention_secs)"
                        }
                    },
                    "additionalProperties": false
                }),
            },
        ],
        "jev" => vec![
            McpTool {
                name: "get_pool_status".to_string(),
                description: "Inspect Jev Decision & OpenRouter failover account pool health, masked keys, and credit cooldown configuration.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
            McpTool {
                name: "list_models".to_string(),
                description: "List configured Jev OpenRouter primary and fallback decision models.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
        ],
        _ => Vec::new(),
    }
}

/// Executes an isolated built-in module MCP tool call.
pub fn call_builtin_module_tool(
    module_id: &str,
    action: &str,
    params: &Value,
    store: &ConfigStore,
) -> Result<Value, McpToolError> {
    let cfg = store.snapshot();
    let payload = match (module_id, action) {
        ("omniroute", "get_status") => json!({
            "module": "omniroute",
            "target_host": cfg.target_host,
            "target_port": cfg.target_port,
            "default_model": cfg.default_model,
            "fallbacks": cfg.fallbacks,
            "io_timeout_secs": cfg.io_timeout.map(|d| d.as_secs()).unwrap_or(0)
        }),
        ("omniroute", "list_models") => {
            let mut models = Vec::new();
            if !cfg.default_model.trim().is_empty() {
                models.push(cfg.default_model.clone());
            }
            for fb in &cfg.fallbacks {
                if !models.iter().any(|m| m == fb) {
                    models.push(fb.clone());
                }
            }
            json!({
                "module": "omniroute",
                "default_model": cfg.default_model,
                "fallbacks": cfg.fallbacks,
                "models": models
            })
        }
        ("muse", "get_pool_status") => {
            let pool = store.muse_pool();
            let queue = store.muse_queue();
            json!({
                "module": "muse",
                "base_url": cfg.museai_base_url,
                "ws_url": safe_ws_url(&cfg.museai_ws_url),
                "total_accounts": pool.summaries().len(),
                "healthy_accounts": pool.healthy_account_count(),
                "cooldown_accounts": pool.cooldown_count(),
                "total_in_flight": pool.total_in_flight(),
                "total_capacity": pool.total_capacity(),
                "rotation_strategy": cfg.museai_rotation_strategy,
                "queue_depth": queue.queued_len(),
                "queue_max_depth": queue.max_depth(),
                "queue_active_workers": queue.active_workers(),
                "accounts": pool.summaries(),
                "cleanup_stats": crate::museai::get_cleanup_stats()
            })
        }
        ("muse", "cleanup_threads") => {
            let ttl = params
                .get("ttl_secs")
                .and_then(Value::as_u64)
                .unwrap_or(cfg.museai_thread_retention_secs);
            let (threads_purged, jobs_purged) = crate::museai::cleanup_cycle_with_config(ttl, &cfg);
            json!({
                "module": "muse",
                "ttl_secs": ttl,
                "threads_purged": threads_purged,
                "jobs_purged": jobs_purged,
                "status": "completed"
            })
        }
        ("jev", "get_pool_status") => {
            let pool = store.jev_pool();
            let jev_accounts: Vec<Value> = pool
                .accounts()
                .iter()
                .map(|a| json!({ "label": a.label, "masked_key": mask_key(&a.api_key) }))
                .collect();
            let or_accounts: Vec<Value> = pool
                .openrouter_accounts()
                .iter()
                .map(|a| {
                    let raw = if !a.api_key.is_empty() {
                        &a.api_key
                    } else {
                        &a.cookie
                    };
                    json!({ "label": a.label, "masked_key": mask_key(raw) })
                })
                .collect();
            json!({
                "module": "jev",
                "base_url": cfg.jev_base_url,
                "total_accounts": jev_accounts.len(),
                "exhausted_accounts": pool.exhausted_accounts_count(),
                "accounts": jev_accounts,
                "openrouter_enabled": cfg.jev_openrouter_enabled,
                "openrouter_model": cfg.jev_openrouter_model,
                "openrouter_total_accounts": or_accounts.len(),
                "openrouter_accounts": or_accounts,
                "credit_cooldown_secs": cfg.jev_credit_cooldown_secs
            })
        }
        ("jev", "list_models") => {
            let fallbacks = crate::providers::jev::accounts::effective_fallback_models(&cfg);
            json!({
                "module": "jev",
                "primary_model": cfg.jev_openrouter_model,
                "fallback_models": fallbacks,
                "openrouter_enabled": cfg.jev_openrouter_enabled
            })
        }
        _ => {
            return Err(McpToolError::InvalidParams(format!(
                "Unknown or unadvertised tool '{action}' for module '{module_id}'"
            )));
        }
    };

    Ok(json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string_pretty(&payload).unwrap_or_default()
        }]
    }))
}
