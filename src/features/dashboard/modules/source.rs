//! Module source candidate resolution service for personal module upgrades.

use crate::gateway::installer::{
    get_state_dir, is_managed_state_module_path, resolve_local_directory_path,
};
use crate::gateway::modules::{get_system_module_catalog, ModuleDescriptor};
use std::path::Path;

pub(crate) fn resolve_candidate_source_with_state_dir(
    source: Option<&str>,
    state_dir: &Path,
) -> Option<String> {
    let raw = source?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with("http://") || raw.starts_with("https://") || raw.starts_with("git@") {
        return Some(raw.to_string());
    }
    let resolved = resolve_local_directory_path(raw)?;
    if is_managed_state_module_path(&resolved, state_dir) {
        return None;
    }
    Some(resolved.to_string_lossy().to_string())
}

pub(crate) fn resolve_upgrade_source_candidate(
    payload_source: Option<&str>,
    existing_desc: &ModuleDescriptor,
    resolved_id: &str,
) -> Option<String> {
    resolve_upgrade_source_candidate_with_state_dir(
        payload_source,
        existing_desc,
        resolved_id,
        &get_state_dir(),
    )
}

pub(crate) fn resolve_upgrade_source_candidate_with_state_dir(
    payload_source: Option<&str>,
    existing_desc: &ModuleDescriptor,
    resolved_id: &str,
    state_dir: &Path,
) -> Option<String> {
    if let Some(explicit) = payload_source.filter(|s| !s.trim().is_empty()) {
        let trimmed = explicit.trim();
        if trimmed.starts_with("http://")
            || trimmed.starts_with("https://")
            || trimmed.starts_with("git@")
        {
            return Some(trimmed.to_string());
        }
        return Some(
            resolve_local_directory_path(trimmed)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| trimmed.to_string()),
        );
    }

    resolve_candidate_source_with_state_dir(existing_desc.source.as_deref(), state_dir)
        .or_else(|| {
            get_system_module_catalog()
                .into_iter()
                .find(|c| c.id == resolved_id || c.namespace == existing_desc.namespace)
                .and_then(|c| {
                    resolve_candidate_source_with_state_dir(c.source.as_deref(), state_dir)
                })
        })
        .or_else(|| {
            [
                format!("addons/{resolved_id}"),
                format!("modules/{resolved_id}"),
                format!("gateway-modules/modules/{resolved_id}"),
                format!("../gateway-modules/modules/{resolved_id}"),
            ]
            .into_iter()
            .find_map(|rel| {
                resolve_local_directory_path(&rel)
                    .filter(|p| !is_managed_state_module_path(p, state_dir))
                    .map(|p| p.to_string_lossy().to_string())
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn sample_personal_descriptor(id: &str, namespace: &str, source: &str) -> ModuleDescriptor {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": id,
            "namespace": namespace,
            "kind": "personal",
            "status": "enabled",
            "capabilities": [],
            "source": source,
        }))
        .expect("valid ModuleDescriptor JSON")
    }

    #[test]
    fn test_resolve_upgrade_source_ignores_state_modules_and_falls_back_to_catalog() {
        let temp_state =
            std::env::temp_dir().join(format!("gw_src_state_{}", uuid::Uuid::new_v4()));
        let stage_dir = temp_state.join("modules").join("stage_upg_stale");
        let self_dir = temp_state.join("modules").join("facebook-suite");
        fs::create_dir_all(&stage_dir).unwrap();
        fs::create_dir_all(&self_dir).unwrap();

        let desc_stage = sample_personal_descriptor(
            "facebook-suite",
            "/custom/facebook",
            &stage_dir.to_string_lossy(),
        );
        let resolved_from_stage = resolve_upgrade_source_candidate_with_state_dir(
            None,
            &desc_stage,
            "facebook-suite",
            &temp_state,
        );
        assert_eq!(
            resolved_from_stage.as_deref(),
            Some("https://github.com/giauphan/gateway-modules/tree/main/modules/facebook-suite")
        );

        let desc_self = sample_personal_descriptor(
            "facebook-suite",
            "/custom/facebook",
            &self_dir.to_string_lossy(),
        );
        let resolved_from_self = resolve_upgrade_source_candidate_with_state_dir(
            None,
            &desc_self,
            "facebook-suite",
            &temp_state,
        );
        assert_eq!(
            resolved_from_self.as_deref(),
            Some("https://github.com/giauphan/gateway-modules/tree/main/modules/facebook-suite")
        );

        let _ = fs::remove_dir_all(&temp_state);
    }
}
