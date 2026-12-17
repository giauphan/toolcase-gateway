//! Isolated MCP tools for built-in gateway modules (`omniroute`, `muse`, `jev`)
//! when accessed through their dedicated per-module MCP endpoints (`/mcp/<module_id>`).

use super::tools::McpToolError;
use crate::api::mcp::protocol::McpTool;
use crate::config::ConfigStore;
use crate::features::har::safe_ws_url;
use crate::features::mask_key;
use serde_json::{json, Value};

fn builtin_mcp_tool(
    name: &str,
    description: &str,
    properties: Value,
    required: &[&str],
) -> McpTool {
    let mut schema = json!({
        "type": "object",
        "properties": properties,
        "additionalProperties": false
    });
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    McpTool {
        name: name.to_string(),
        description: description.to_string(),
        input_schema: schema,
    }
}

/// Lists isolated MCP tools exposed on `/mcp/<module_id>` for built-in platform modules.
pub fn list_builtin_module_tools(module_id: &str) -> Vec<McpTool> {
    match module_id {
        "omniroute" => vec![
            builtin_mcp_tool(
                "get_status",
                "Inspect OmniRoute upstream LLM proxy target, default model, failover chain, and I/O timeout.",
                json!({}),
                &[],
            ),
            builtin_mcp_tool(
                "list_models",
                "Return configured OmniRoute default and fallback model identifiers.",
                json!({}),
                &[],
            ),
        ],
        "muse" => vec![
            builtin_mcp_tool(
                "get_pool_status",
                "Inspect built-in Muse AI multi-account pool health, cooldowns, active workers, skill bootstrap summary, and queue capacity (with masked credentials).",
                json!({}),
                &[],
            ),
            builtin_mcp_tool(
                "cleanup_threads",
                "Trigger a Muse AI thread and expired job retention cleanup cycle.",
                json!({
                    "ttl_secs": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 2592000,
                        "description": "Optional retention threshold in seconds"
                    }
                }),
                &[],
            ),
            builtin_mcp_tool(
                "list_video_skills",
                "List built-in and custom video production SKILL.md modules and per-account skill bootstrap status.",
                json!({}),
                &[],
            ),
            builtin_mcp_tool(
                "recall_video_memory",
                "Recall a cross-account persistent VideoMemoryRecord by memory_key, or list recent memories.",
                json!({
                    "memory_key": { "type": "string", "description": "Memory key to recall (omit to list recent memories)" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Maximum memories to list" }
                }),
                &[],
            ),
            builtin_mcp_tool(
                "save_video_memory",
                "Create or update a persistent cross-account VideoMemoryRecord in SQLite.",
                json!({
                    "memory_key": { "type": "string", "description": "Unique continuity memory key" },
                    "scope": { "type": "string", "description": "Memory scope (default: 'series')" },
                    "character_bible": { "type": "string", "description": "Locked character anatomy, wardrobe, and facial traits" },
                    "style_grade": { "type": "string", "description": "Locked color grade and lighting aesthetic" },
                    "camera_lens_anchor": { "type": "string", "description": "Camera lens & movement anchor" },
                    "voice_profile": { "type": "string", "description": "Narrator / character voice profile" },
                    "prop_state_json": { "type": "string", "description": "JSON snapshot of monotonic prop state" },
                    "last_frame_path": { "type": "string", "description": "Optional last continuity frame path" },
                    "last_scene_index": { "type": "integer", "minimum": 0, "description": "Last completed scene index" }
                }),
                &["memory_key"],
            ),
        ],
        "jev" => vec![
            builtin_mcp_tool(
                "get_pool_status",
                "Inspect Jev Decision & OpenRouter failover account pool health, masked keys, and credit cooldown configuration.",
                json!({}),
                &[],
            ),
            builtin_mcp_tool(
                "list_models",
                "List configured Jev OpenRouter primary and fallback decision models.",
                json!({}),
                &[],
            ),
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
                "memory_table": crate::museai::memory_table_name(),
                "skills": crate::museai::skills_health_summary(std::path::Path::new(".")),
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
        ("muse", "list_video_skills") => {
            let skills = crate::museai::list_video_skills();
            let bootstrapped = crate::museai::list_bootstrapped_accounts().unwrap_or_default();
            json!({
                "module": "muse",
                "pack_version": crate::museai::BUILTIN_SKILL_PACK_VERSION,
                "count": skills.len(),
                "skills": skills,
                "bootstrapped_accounts": bootstrapped
            })
        }
        ("muse", "recall_video_memory") => {
            if let Some(mk) = params
                .get("memory_key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let rec = crate::museai::recall_video_memory(mk)
                    .map_err(|e| McpToolError::Execution(e.to_string()))?;
                json!({
                    "module": "muse",
                    "memory_key": mk,
                    "found": rec.is_some(),
                    "memory": rec
                })
            } else {
                let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
                let items = crate::museai::list_video_memories(limit)
                    .map_err(|e| McpToolError::Execution(e.to_string()))?;
                json!({
                    "module": "muse",
                    "count": items.len(),
                    "memories": items
                })
            }
        }
        ("muse", "save_video_memory") => {
            let rec = crate::museai::skill_memory_http::parse_memory_from_json(None, params);
            let saved = crate::museai::save_video_memory(&rec)
                .map_err(|e| McpToolError::InvalidParams(e.to_string()))?;
            json!({
                "module": "muse",
                "status": "saved",
                "memory": saved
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
