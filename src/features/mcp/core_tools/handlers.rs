//! Execution handlers for core gateway MCP tools and resources.

use crate::config::ConfigStore;
use crate::gateway::modules::{ModuleStatus, PersonalManifest};
use serde_json::{json, Value};

/// Handles execution of core gateway tools, returning None if the tool is not a core tool.
pub fn call_core_tool(
    name: &str,
    params: &Value,
    store: &ConfigStore,
) -> Option<Result<Value, String>> {
    match name {
        "gateway_list_modules" => Some(handle_list_modules_tool(store)),
        "gateway_get_module_info" => Some(handle_get_module_info_tool(params, store)),
        "gateway_set_module_state" => Some(handle_set_module_state_tool(params, store)),
        "gateway_install_personal_module" => {
            Some(handle_install_personal_module_tool(params, store))
        }
        "gateway_upgrade_personal_module" => Some(handle_upgrade_personal_module(params, store)),
        "gateway_remove_personal_module" => Some(handle_remove_personal_module_tool(params, store)),
        "gateway_get_system_metrics" => Some(handle_get_system_metrics_tool(store)),
        _ => None,
    }
}

fn handle_list_modules_tool(store: &ConfigStore) -> Result<Value, String> {
    let reg = store.module_registry();
    let guard = reg.read().map_err(|e| e.to_string())?;
    let modules = guard.list_modules();
    Ok(json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string_pretty(&modules).unwrap_or_default()
        }]
    }))
}

fn handle_get_module_info_tool(params: &Value, store: &ConfigStore) -> Result<Value, String> {
    let id = match params.get("id").and_then(Value::as_str).map(str::trim) {
        Some(i) if !i.is_empty() => i,
        _ => return Err("Missing parameter 'id'".to_string()),
    };
    let reg = store.module_registry();
    let guard = reg.read().map_err(|e| e.to_string())?;
    let resolved_id = guard
        .resolve_module_id(id)
        .unwrap_or_else(|| id.to_string());
    let module = guard
        .get_module(&resolved_id)
        .ok_or_else(|| format!("Module '{id}' not found"))?;
    let personal_manifest = guard.get_personal_manifest(&resolved_id);

    let result = json!({
        "module": module,
        "personal_manifest": personal_manifest
    });
    Ok(json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string_pretty(&result).unwrap_or_default()
        }]
    }))
}

fn handle_set_module_state_tool(params: &Value, store: &ConfigStore) -> Result<Value, String> {
    let id = match params.get("id").and_then(Value::as_str).map(str::trim) {
        Some(i) if !i.is_empty() => i,
        _ => return Err("Missing parameter 'id'".to_string()),
    };
    let enabled = params
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| "Missing parameter 'enabled'".to_string())?;
    let status = if enabled {
        ModuleStatus::Enabled
    } else {
        ModuleStatus::Disabled
    };

    let (resolved_id, personal_manifest) = {
        let reg = store.module_registry();
        let mut guard = reg.write().map_err(|e| e.to_string())?;
        let resolved_id = guard
            .resolve_module_id(id)
            .unwrap_or_else(|| id.to_string());
        guard
            .set_module_status(&resolved_id, status)
            .map_err(|e| e.to_string())?;
        let pm = guard.get_personal_manifest(&resolved_id).cloned();
        (resolved_id, pm)
    };

    if let Err(err) = store.storage.set_module_enabled(&resolved_id, enabled) {
        if let Some(manifest) = personal_manifest {
            store
                .storage
                .save_module_with_status(&manifest, enabled)
                .map_err(|e| format!("Failed to persist module state to SQLite: {e}"))?;
        } else if !matches!(err, crate::storage::StorageError::NotFound(_)) {
            return Err(format!("Failed to persist module state to SQLite: {err}"));
        }
    }
    store
        .save_to_persistent_file()
        .map_err(|e| format!("Module state updated but persistence failed: {e}"))?;

    Ok(json!({
        "content": [{
            "type": "text",
            "text": format!("Module '{resolved_id}' state updated to {:?}", status)
        }]
    }))
}

fn handle_install_personal_module_tool(
    params: &Value,
    store: &ConfigStore,
) -> Result<Value, String> {
    let opts = extract_install_options(params);
    let state_dir = crate::gateway::installer::get_state_dir();
    let source_opt = if let Some(src) = opt_trimmed(params, "source") {
        Some(crate::gateway::installer::resolve_source(&src))
    } else if let Some(b64) = opt_trimmed(params, "zip_base64") {
        let bytes = crate::gateway::installer::decode_base64(&b64)
            .map_err(|e| format!("Invalid zip_base64: {e}"))?;
        Some(crate::gateway::installer::InstallSource::ZipBytes(bytes))
    } else {
        None
    };

    let installed_from_source = source_opt.is_some();
    let manifest = if let Some(source) = source_opt {
        crate::gateway::installer::install_module(source, opts, &state_dir)
            .map_err(|e| format!("Module installation failed: {e}"))?
    } else {
        serde_json::from_value::<PersonalManifest>(params.clone())
            .map_err(|e| format!("Invalid personal module manifest parameters: {e}"))?
    };

    let id = manifest.id.clone();
    {
        let reg = store.module_registry();
        let mut guard = reg.write().map_err(|e| e.to_string())?;
        if let Err(e) = guard.register_personal_module(manifest.clone()) {
            drop(guard);
            if installed_from_source {
                crate::gateway::installer::cleanup_module_files(&id, &state_dir);
            }
            return Err(e.to_string());
        }
    }
    store
        .storage
        .save_module_with_status(&manifest, true)
        .map_err(|e| format!("Module installed in memory but SQLite persistence failed: {e}"))?;
    store
        .save_to_persistent_file()
        .map_err(|e| format!("Module state updated but persistence failed: {e}"))?;

    Ok(json!({
        "content": [{
            "type": "text",
            "text": format!("Personal module '{id}' installed and registered successfully")
        }]
    }))
}

fn handle_remove_personal_module_tool(
    params: &Value,
    store: &ConfigStore,
) -> Result<Value, String> {
    let id = match params.get("id").and_then(Value::as_str).map(str::trim) {
        Some(i) if !i.is_empty() => i,
        _ => return Err("Missing parameter 'id'".to_string()),
    };
    let resolved_id = {
        let reg = store.module_registry();
        let mut guard = reg.write().map_err(|e| e.to_string())?;
        let resolved_id = guard
            .resolve_module_id(id)
            .unwrap_or_else(|| id.to_string());
        guard
            .unregister_personal_module(&resolved_id)
            .map_err(|e| e.to_string())?;
        resolved_id
    };
    let state_dir = crate::gateway::installer::get_state_dir();
    crate::gateway::installer::cleanup_module_files(&resolved_id, &state_dir);
    let _ = store.storage.remove_module(&resolved_id);
    store
        .save_to_persistent_file()
        .map_err(|e| format!("Module state updated but persistence failed: {e}"))?;

    Ok(json!({
        "content": [{
            "type": "text",
            "text": format!("Personal module '{resolved_id}' removed successfully")
        }]
    }))
}

fn handle_get_system_metrics_tool(store: &ConfigStore) -> Result<Value, String> {
    let config = store.snapshot();
    let admission = store.admission();
    let registry = store.module_registry();
    let reg = registry
        .read()
        .map_err(|e| format!("Module registry unavailable: {e}"))?;
    let list = reg.list_modules();
    let total_modules = list.len();
    let enabled_modules = list
        .iter()
        .filter(|m| m.status == ModuleStatus::Enabled)
        .count();
    let muse_pool = store.muse_pool();
    let metrics = json!({
        "status": "healthy",
        "system": "toolcase-gateway",
        "version": env!("CARGO_PKG_VERSION"),
        "target_host": config.target_host,
        "target_port": config.target_port,
        "active_connections": admission.active_connections(),
        "max_connections": admission.max_connections(),
        "in_flight_bytes": admission.in_flight_bytes(),
        "max_in_flight_bytes": admission.max_in_flight_bytes(),
        "total_modules": total_modules,
        "enabled_modules": enabled_modules,
        "jev_accounts_count": store.jev_pool().len(),
        "jev_exhausted_count": store.jev_pool().exhausted_accounts_count(),
        "openrouter_accounts_count": store.jev_pool().openrouter_accounts().len(),
        "muse_accounts_count": muse_pool.account_count(),
        "muse_healthy_accounts_count": muse_pool.healthy_account_count(),
    });
    Ok(json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string_pretty(&metrics).unwrap_or_default()
        }]
    }))
}

/// Upgrades an installed personal provider module, maintaining config and persistent data.
fn handle_upgrade_personal_module(params: &Value, store: &ConfigStore) -> Result<Value, String> {
    let raw_id = match params.get("id").and_then(Value::as_str).map(str::trim) {
        Some(i) if !i.is_empty() => i,
        _ => return Err("Missing parameter 'id'".to_string()),
    };

    let reg = store.module_registry();
    let (id, existing_desc, registered_mods) = {
        let read_guard = reg
            .read()
            .map_err(|e| format!("Module registry read error: {e}"))?;
        let resolved_id = read_guard
            .resolve_module_id(raw_id)
            .unwrap_or_else(|| raw_id.to_string());
        let desc = read_guard
            .get_module(&resolved_id)
            .cloned()
            .ok_or_else(|| format!("Module '{raw_id}' is not installed; cannot upgrade"))?;
        if desc.kind == crate::gateway::modules::ModuleKind::BuiltIn {
            return Err(format!(
                "Built-in module '{resolved_id}' cannot be upgraded via this tool"
            ));
        }
        (resolved_id, desc, read_guard.modules().clone())
    };

    let _upgrade_guard = crate::features::dashboard::try_acquire_upgrade(&id)
        .map_err(|msg| format!("Upgrade conflict: {msg}"))?;

    let install_source = if let Some(b64) = opt_trimmed(params, "zip_base64") {
        let bytes = crate::gateway::installer::decode_base64(&b64)
            .map_err(|e| format!("Invalid zip_base64: {e}"))?;
        crate::gateway::installer::InstallSource::ZipBytes(bytes)
    } else {
        let explicit_source = opt_trimmed(params, "source");
        let raw_source = crate::features::dashboard::resolve_upgrade_source_candidate(
            explicit_source.as_deref(),
            &existing_desc,
            &id,
        )
        .ok_or_else(|| {
            format!(
                "Module '{id}' has no configured source repository to upgrade from. Please provide a 'source' parameter."
            )
        })?;
        crate::gateway::installer::resolve_source(&raw_source)
    };

    let opts = crate::gateway::installer::InstallOptions {
        id: Some(id.clone()),
        name: None,
        namespace: None,
        entrypoint: None,
        protocol: None,
        branch: opt_trimmed(params, "branch"),
    };

    let state_dir = crate::gateway::installer::get_state_dir();
    let new_manifest = crate::gateway::installer::upgrade_module(
        &id,
        install_source,
        opts,
        &state_dir,
        Some(&registered_mods),
    )
    .map_err(|e| format!("Module upgrade failed: {e}"))?;

    let updated_desc = {
        let mut write_guard = reg
            .write()
            .map_err(|e| format!("Module registry write error: {e}"))?;
        write_guard
            .upgrade_personal_module(new_manifest.clone())
            .map_err(|e| e.to_string())?
    };

    let is_enabled = updated_desc.status == ModuleStatus::Enabled;
    store
        .storage
        .save_module_with_status(&new_manifest, is_enabled)
        .map_err(|e| format!("Module upgraded in memory but SQLite persistence failed: {e}"))?;
    store
        .save_to_persistent_file()
        .map_err(|e| format!("Module upgraded but persistence failed: {e}"))?;

    let version_str = updated_desc.version.as_deref().unwrap_or("unknown");
    Ok(json!({
        "content": [{
            "type": "text",
            "text": format!("Personal module '{id}' upgraded successfully to version {version_str}")
        }],
        "module": updated_desc,
        "manifest": new_manifest
    }))
}

/// Reads official core gateway resources by URI.
pub fn read_core_resource(uri: &str, store: &ConfigStore) -> Option<Result<Value, String>> {
    match uri {
        "gateway://modules" => {
            let reg = store.module_registry();
            let guard = match reg.read() {
                Ok(g) => g,
                Err(e) => return Some(Err(e.to_string())),
            };
            let modules = guard.list_modules();
            Some(Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/json",
                    "text": serde_json::to_string_pretty(&modules).unwrap_or_default()
                }]
            })))
        }
        "gateway://routes" => {
            let reg = store.module_registry();
            let guard = match reg.read() {
                Ok(g) => g,
                Err(e) => return Some(Err(e.to_string())),
            };
            let routes: Vec<_> = guard
                .list_modules()
                .into_iter()
                .map(|m| {
                    json!({
                        "id": m.id,
                        "namespace": m.namespace,
                        "status": m.status,
                        "kind": m.kind
                    })
                })
                .collect();
            Some(Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/json",
                    "text": serde_json::to_string_pretty(&routes).unwrap_or_default()
                }]
            })))
        }
        "gateway://health" => {
            let health = json!({
                "status": "pass",
                "version": env!("CARGO_PKG_VERSION"),
                "zero_async": true,
                "fail_closed": true
            });
            Some(Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/json",
                    "text": serde_json::to_string_pretty(&health).unwrap_or_default()
                }]
            })))
        }
        _ => None,
    }
}

fn opt_trimmed(params: &Value, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_install_options(params: &Value) -> crate::gateway::installer::InstallOptions {
    crate::gateway::installer::InstallOptions {
        id: opt_trimmed(params, "id"),
        name: opt_trimmed(params, "name"),
        namespace: opt_trimmed(params, "namespace"),
        entrypoint: opt_trimmed(params, "entrypoint"),
        protocol: opt_trimmed(params, "protocol"),
        branch: opt_trimmed(params, "branch"),
    }
}
