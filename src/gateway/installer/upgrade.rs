//! Module upgrade and atomic replacement logic.
//!
//! Upgrades an existing module in place, preserving existing configuration,
//! secrets, and custom settings while safely rolling back on failure.

use super::ingest::{copy_dir_all, extract_source_url, ingest_source_into_staging};
use super::manifest::{discover_or_synthesize_manifest, finalize_module_entrypoint};
use super::{
    is_managed_state_module_path, is_transient_installer_dir_name, InstallOptions, InstallSource,
    StagingDirGuard,
};
use crate::gateway::modules::{ModuleError, PersonalManifest};
use std::fs;
use std::path::{Path, PathBuf};

/// Upgrades an installed module from a supported source into `$GW_STATE_DIR/modules/<id>`.
///
/// Preserves existing `config.json` and persistent data files, and performs
/// an atomic filesystem replacement with automated rollback on failure.
pub fn upgrade_module(
    module_id: &str,
    source: InstallSource,
    mut options: InstallOptions,
    state_dir: &Path,
    registered_modules: Option<
        &std::collections::HashMap<String, crate::gateway::modules::ModuleDescriptor>,
    >,
) -> Result<PersonalManifest, ModuleError> {
    let clean_id = module_id.trim();
    if clean_id.is_empty()
        || !clean_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        || is_transient_installer_dir_name(clean_id)
    {
        return Err(ModuleError::InvalidId(clean_id.to_string()));
    }
    options.id = Some(clean_id.to_string());

    if let InstallSource::LocalDir(ref src_dir) = source {
        if is_managed_state_module_path(src_dir, state_dir) {
            return Err(ModuleError::InvalidManifest(format!(
                "Cannot upgrade module '{clean_id}' from internal runtime state directory '{}'",
                src_dir.display()
            )));
        }
    }

    let modules_root = state_dir.join("modules");
    fs::create_dir_all(&modules_root)
        .map_err(|e| ModuleError::InvalidManifest(format!("Failed to create modules root: {e}")))?;

    let target_dir = modules_root.join(clean_id);
    let existing_dir = find_existing_module_dir(clean_id, &target_dir);
    if existing_dir.is_none() {
        return Err(ModuleError::NotFound(format!(
            "Module '{clean_id}' is not currently installed; cannot upgrade"
        )));
    }

    // Create temporary staging directory guarded by RAII drop cleanup on any early return
    let staging_id = format!("stage_upg_{}", uuid::Uuid::new_v4());
    let staging_dir = modules_root.join(&staging_id);
    fs::create_dir_all(&staging_dir)
        .map_err(|e| ModuleError::InvalidManifest(format!("Failed to create staging dir: {e}")))?;
    let mut staging_guard = StagingDirGuard::new(staging_dir.clone());

    let source_str = extract_source_url(&source);

    // Ingest source files into staging_dir
    ingest_source_into_staging(&source, options.branch.as_deref(), &staging_dir)?;

    // Discover or synthesize the updated manifest
    let mut manifest = discover_or_synthesize_manifest(&staging_dir, &options)?;

    manifest.id = clean_id.to_string();
    if let Some(src) = source_str {
        manifest.source = Some(src);
    }

    let empty_map = std::collections::HashMap::new();
    let mod_map = registered_modules.unwrap_or(&empty_map);
    let ns_trimmed = manifest.namespace.trim().trim_end_matches('/');
    crate::modules::validation::validate_module_namespace(
        ns_trimmed,
        &manifest.namespace,
        &manifest.id,
        mod_map,
    )?;
    manifest.namespace = ns_trimmed.to_string();

    if let Some(ref grp) = manifest.group {
        crate::modules::validation::validate_sub_providers(&grp.providers)?;
    }

    // Compile Rust module in staging if Cargo.toml is present
    super::builder::build_rust_module_if_present(&staging_dir, &manifest.id)?;

    // Validate entrypoint and protocol in staging prior to atomic swap without corrupting manifest entrypoint
    let mut staged_manifest = manifest.clone();
    finalize_module_entrypoint(&mut staged_manifest, &staging_dir)?;
    crate::modules::validation::validate_module_protocol(
        &staged_manifest.protocol,
        &staged_manifest.entrypoint,
    )?;

    // Preserve existing config.json, runtime/cache/settings/oauth files, and manifest preserve_paths
    if let Some(ref prev_dir) = existing_dir {
        let extra_preserve_paths = collect_preserve_paths(prev_dir, &manifest.preserve_paths);
        preserve_module_configuration(prev_dir, &staging_dir, &extra_preserve_paths)?;
    }

    // Atomic directory replacement with rollback
    perform_atomic_directory_swap(&staging_dir, &target_dir, &modules_root)?;
    staging_guard.disarm();

    // Resolve finalized entrypoint path inside target_dir and set executable permissions
    finalize_module_entrypoint(&mut manifest, &target_dir)?;

    // Persist updated module.json into target directory
    let manifest_path = target_dir.join("module.json");
    if let Ok(json) = serde_json::to_string_pretty(&manifest) {
        let _ = fs::write(manifest_path, json);
    }

    Ok(manifest)
}

fn find_existing_module_dir(clean_id: &str, target_dir: &Path) -> Option<PathBuf> {
    if target_dir.is_dir() {
        return Some(target_dir.to_path_buf());
    }
    let addons_dir = Path::new("addons").join(clean_id);
    if addons_dir.is_dir() {
        return Some(addons_dir);
    }
    let modules_dir = Path::new("modules").join(clean_id);
    if modules_dir.is_dir() {
        return Some(modules_dir);
    }
    None
}

/// Built-in top-level file and directory names preserved across in-place module upgrades.
const BUILTIN_PRESERVE_NAMES: &[&str] = &[
    "config.json",
    ".env",
    "oauth_config.json",
    "settings.json",
    ".state",
    "data",
    "cache",
    "runtime",
];

/// Collects deduplicated `preserve_paths` from both the installed module's `module.json`
/// (if readable) and the incoming manifest.
fn collect_preserve_paths(prev_dir: &Path, incoming_paths: &[String]) -> Vec<String> {
    let mut combined = Vec::new();
    let prev_manifest_path = prev_dir.join("module.json");
    if let Ok(raw) = fs::read_to_string(&prev_manifest_path) {
        if let Ok(prev_manifest) = serde_json::from_str::<PersonalManifest>(&raw) {
            for p in prev_manifest.preserve_paths {
                if !combined.contains(&p) {
                    combined.push(p);
                }
            }
        }
    }
    for p in incoming_paths {
        if !combined.contains(p) {
            combined.push(p.clone());
        }
    }
    combined
}

/// Validates that a manifest-declared preserve path is a safe relative path inside the module root.
fn validate_safe_preserve_rel_path(raw: &str) -> Result<PathBuf, ModuleError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\\') || trimmed.chars().any(|c| c.is_control()) {
        return Err(ModuleError::InvalidManifest(format!(
            "Unsafe preserve_paths entry '{raw}'"
        )));
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute() {
        return Err(ModuleError::InvalidManifest(format!(
            "Absolute path not allowed in preserve_paths: '{raw}'"
        )));
    }
    let mut normalized = PathBuf::new();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(seg) => normalized.push(seg),
            _ => {
                return Err(ModuleError::InvalidManifest(format!(
                    "Path traversal or special component not allowed in preserve_paths: '{raw}'"
                )));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(ModuleError::InvalidManifest(format!(
            "Empty normalized preserve_paths entry '{raw}'"
        )));
    }
    Ok(normalized)
}

fn is_builtin_preserved_name(name_str: &str) -> bool {
    BUILTIN_PRESERVE_NAMES.contains(&name_str)
        || name_str.ends_with(".db")
        || name_str.ends_with(".db-wal")
        || name_str.ends_with(".db-shm")
        || name_str.ends_with(".sqlite")
        || name_str.ends_with(".sqlite-wal")
        || name_str.ends_with(".sqlite-shm")
        || name_str.ends_with(".sqlite3")
        || name_str.ends_with(".sqlite3-wal")
        || name_str.ends_with(".sqlite3-shm")
}

/// Verifies that no component along `rel` under `base_dir` is a symlink.
fn reject_symlink_chain(base_dir: &Path, rel: &Path) -> Result<(), ModuleError> {
    let mut cursor = base_dir.to_path_buf();
    for comp in rel.components() {
        cursor.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cursor) {
            if meta.file_type().is_symlink() {
                return Err(ModuleError::InvalidManifest(format!(
                    "Refusing to preserve symlink path '{}'",
                    rel.display()
                )));
            }
        }
    }
    Ok(())
}

/// Copies a single file or directory from `prev_dir/rel` to `staging_dir/rel`, rejecting symlinks
/// and preserving Unix file permissions.
fn copy_preserved_entry(
    prev_dir: &Path,
    staging_dir: &Path,
    rel: &Path,
) -> Result<(), ModuleError> {
    reject_symlink_chain(prev_dir, rel)?;
    let src = prev_dir.join(rel);
    let meta = match fs::symlink_metadata(&src) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(ModuleError::InvalidManifest(format!(
                "Failed to inspect preserved path '{}': {e}",
                rel.display()
            )));
        }
    };
    if meta.file_type().is_symlink() {
        return Err(ModuleError::InvalidManifest(format!(
            "Refusing to preserve symlink '{}'",
            rel.display()
        )));
    }

    let dest = staging_dir.join(rel);
    if meta.is_dir() {
        copy_dir_all(&src, &dest).map_err(|e| {
            ModuleError::InvalidManifest(format!(
                "Failed to preserve directory '{}': {e}",
                rel.display()
            ))
        })?;
    } else if meta.is_file() {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                ModuleError::InvalidManifest(format!(
                    "Failed to create parent directory for '{}': {e}",
                    rel.display()
                ))
            })?;
        }
        fs::copy(&src, &dest).map_err(|e| {
            ModuleError::InvalidManifest(format!(
                "Failed to preserve file '{}': {e}",
                rel.display()
            ))
        })?;
        #[cfg(unix)]
        {
            let _ = fs::set_permissions(&dest, meta.permissions());
        }
    }
    Ok(())
}

/// Preserves runtime `config.json`, persistent data/runtime/cache directories,
/// OAuth/settings files, SQLite databases, and manifest-declared `preserve_paths`
/// from the previous module directory.
fn preserve_module_configuration(
    prev_dir: &Path,
    staging_dir: &Path,
    extra_preserve_paths: &[String],
) -> Result<(), ModuleError> {
    let entries = fs::read_dir(prev_dir).map_err(|e| {
        ModuleError::InvalidManifest(format!("Failed to read previous module directory: {e}"))
    })?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if is_builtin_preserved_name(&name_str) {
            if let Ok(ft) = entry.file_type() {
                if ft.is_symlink() {
                    continue;
                }
            }
            copy_preserved_entry(prev_dir, staging_dir, Path::new(&name))?;
        }
    }

    for raw_rel in extra_preserve_paths {
        let rel = validate_safe_preserve_rel_path(raw_rel)?;
        copy_preserved_entry(prev_dir, staging_dir, &rel)?;
    }

    Ok(())
}

/// Atomically replaces `target_dir` with `staging_dir`.
fn perform_atomic_directory_swap(
    staging_dir: &Path,
    target_dir: &Path,
    modules_root: &Path,
) -> Result<(), ModuleError> {
    if target_dir.exists() {
        let backup_id = format!("backup_upg_{}", uuid::Uuid::new_v4());
        let backup_dir = modules_root.join(&backup_id);

        fs::rename(target_dir, &backup_dir).map_err(|e| {
            let _ = fs::remove_dir_all(staging_dir);
            ModuleError::InvalidManifest(format!("Failed to backup current module directory: {e}"))
        })?;

        if let Err(e) = fs::rename(staging_dir, target_dir) {
            let _ = fs::rename(&backup_dir, target_dir);
            let _ = fs::remove_dir_all(staging_dir);
            return Err(ModuleError::InvalidManifest(format!(
                "Failed to replace module directory (rolled back): {e}"
            )));
        }

        let _ = fs::remove_dir_all(&backup_dir);
    } else if let Err(e) = fs::rename(staging_dir, target_dir) {
        let _ = fs::remove_dir_all(staging_dir);
        return Err(ModuleError::InvalidManifest(format!(
            "Failed to finalize module directory: {e}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::installer::install_module;

    #[test]
    fn test_upgrade_module_updates_version_and_preserves_config() {
        let temp_state =
            std::env::temp_dir().join(format!("gw_upg_state_{}", uuid::Uuid::new_v4()));
        let v1_dir = std::env::temp_dir().join(format!("v1_src_{}", uuid::Uuid::new_v4()));
        let v2_dir = std::env::temp_dir().join(format!("v2_src_{}", uuid::Uuid::new_v4()));

        fs::create_dir_all(&v1_dir).unwrap();
        fs::create_dir_all(&v2_dir).unwrap();

        // Create v1 module files
        let v1_manifest = serde_json::json!({
            "id": "test-upgrade-module",
            "name": "Upgrade Test Module v1",
            "version": "1.0.0",
            "namespace": "/custom/upg-test",
            "entrypoint": "run.sh",
            "protocol": "stdio-stream",
            "capabilities": ["chat"]
        });
        fs::write(v1_dir.join("module.json"), v1_manifest.to_string()).unwrap();
        fs::write(v1_dir.join("run.sh"), "#!/bin/sh\necho v1").unwrap();

        // Create v2 module files
        let v2_manifest = serde_json::json!({
            "id": "test-upgrade-module",
            "name": "Upgrade Test Module v2",
            "version": "2.1.0",
            "namespace": "/custom/upg-test",
            "entrypoint": "run.sh",
            "protocol": "stdio-stream",
            "capabilities": ["chat", "video"]
        });
        fs::write(v2_dir.join("module.json"), v2_manifest.to_string()).unwrap();
        fs::write(v2_dir.join("run.sh"), "#!/bin/sh\necho v2").unwrap();

        // 1. Install v1
        let opts = InstallOptions {
            id: Some("test-upgrade-module".to_string()),
            ..Default::default()
        };
        let m1 = install_module(
            InstallSource::LocalDir(v1_dir.clone()),
            opts.clone(),
            &temp_state,
        )
        .expect("install v1 succeeds");
        assert_eq!(m1.version, "1.0.0");

        // 2. Add user configuration and credentials into module directory
        let target_dir = temp_state.join("modules").join("test-upgrade-module");
        let user_config = serde_json::json!({
            "api_key": "sk-super-secret-12345",
            "base_url": "https://api.example.com",
            "timeout_secs": 60
        });
        fs::write(
            target_dir.join("config.json"),
            serde_json::to_string_pretty(&user_config).unwrap(),
        )
        .unwrap();
        fs::write(target_dir.join(".env"), "CUSTOM_ENV_TOKEN=val_token").unwrap();

        // 3. Perform upgrade to v2
        let upgraded = upgrade_module(
            "test-upgrade-module",
            InstallSource::LocalDir(v2_dir.clone()),
            opts,
            &temp_state,
            None,
        )
        .expect("upgrade succeeds");

        assert_eq!(upgraded.version, "2.1.0");
        assert_eq!(upgraded.name, "Upgrade Test Module v2");
        assert!(upgraded.capabilities.contains(&"video".to_string()));
        assert!(upgraded.entrypoint.contains("test-upgrade-module"));
        assert!(!upgraded.entrypoint.contains("stage_upg_"));

        // 4. Verify config.json and .env were strictly preserved
        let config_str = fs::read_to_string(target_dir.join("config.json")).unwrap();
        let parsed_cfg: serde_json::Value = serde_json::from_str(&config_str).unwrap();
        assert_eq!(
            parsed_cfg.get("api_key").and_then(|v| v.as_str()),
            Some("sk-super-secret-12345")
        );
        assert_eq!(
            parsed_cfg.get("timeout_secs").and_then(|v| v.as_i64()),
            Some(60)
        );

        let env_str = fs::read_to_string(target_dir.join(".env")).unwrap();
        assert_eq!(env_str, "CUSTOM_ENV_TOKEN=val_token");

        // Cleanup
        let _ = fs::remove_dir_all(&v1_dir);
        let _ = fs::remove_dir_all(&v2_dir);
        let _ = fs::remove_dir_all(&temp_state);
    }

    #[test]
    fn test_upgrade_module_atomic_rollback_on_failure() {
        let temp_state =
            std::env::temp_dir().join(format!("gw_upg_state_{}", uuid::Uuid::new_v4()));
        let v1_dir = std::env::temp_dir().join(format!("v1_src_{}", uuid::Uuid::new_v4()));
        let bad_v2_dir = std::env::temp_dir().join(format!("bad_v2_{}", uuid::Uuid::new_v4()));

        fs::create_dir_all(&v1_dir).unwrap();
        fs::create_dir_all(&bad_v2_dir).unwrap();

        fs::write(
            v1_dir.join("module.json"),
            serde_json::json!({
                "id": "mod-rollback",
                "name": "Rollback Test",
                "version": "1.0.0",
                "namespace": "/custom/rollback",
                "entrypoint": "run.sh",
                "protocol": "stdio-stream",
                "capabilities": ["chat"]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(v1_dir.join("run.sh"), "#!/bin/sh\necho original").unwrap();

        let opts = InstallOptions {
            id: Some("mod-rollback".to_string()),
            ..Default::default()
        };
        install_module(
            InstallSource::LocalDir(v1_dir.clone()),
            opts.clone(),
            &temp_state,
        )
        .expect("install succeeds");

        let target_dir = temp_state.join("modules").join("mod-rollback");
        fs::write(target_dir.join("config.json"), r#"{"secret": "keep_me"}"#).unwrap();

        // Bad v2 has invalid namespace with double slashes
        fs::write(
            bad_v2_dir.join("module.json"),
            serde_json::json!({
                "id": "mod-rollback",
                "name": "Rollback Test",
                "version": "2.0.0",
                "namespace": "/custom//invalid",
                "entrypoint": "run.sh",
                "protocol": "stdio-stream"
            })
            .to_string(),
        )
        .unwrap();

        let res = upgrade_module(
            "mod-rollback",
            InstallSource::LocalDir(bad_v2_dir.clone()),
            opts,
            &temp_state,
            None,
        );
        assert!(res.is_err());

        // Assert v1 module directory is still intact and zero stage_upg_* leaked
        assert!(target_dir.is_dir());
        let config_str = fs::read_to_string(target_dir.join("config.json")).unwrap();
        assert!(config_str.contains("keep_me"));
        let leaked = fs::read_dir(temp_state.join("modules"))
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("stage_"));
        assert!(!leaked, "failed upgrade must not leave stage_upg_* behind");

        let _ = fs::remove_dir_all(&v1_dir);
        let _ = fs::remove_dir_all(&bad_v2_dir);
        let _ = fs::remove_dir_all(&temp_state);
    }

    #[test]
    fn test_upgrade_module_rejects_self_or_staging_source_and_cleans_failed_ingest() {
        let temp_state =
            std::env::temp_dir().join(format!("gw_upg_guard_{}", uuid::Uuid::new_v4()));
        let v1_dir = std::env::temp_dir().join(format!("v1_guard_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&v1_dir).unwrap();

        fs::write(
            v1_dir.join("module.json"),
            serde_json::json!({
                "id": "guard-mod",
                "name": "Guard Mod",
                "version": "1.75.7",
                "namespace": "/custom/guard-mod",
                "entrypoint": "run.sh",
                "protocol": "stdio-stream"
            })
            .to_string(),
        )
        .unwrap();
        fs::write(v1_dir.join("run.sh"), "#!/bin/sh\necho ok").unwrap();

        install_module(
            InstallSource::LocalDir(v1_dir.clone()),
            InstallOptions::default(),
            &temp_state,
        )
        .expect("install succeeds");

        let modules_root = temp_state.join("modules");
        let self_dir = modules_root.join("guard-mod");
        let stale_stage = modules_root.join("stage_upg_legacy_v116");
        fs::create_dir_all(&stale_stage).unwrap();

        // Both self-copy and internal stage_upg_* sources must be rejected fail-closed
        let self_err = upgrade_module(
            "guard-mod",
            InstallSource::LocalDir(self_dir.clone()),
            InstallOptions::default(),
            &temp_state,
            None,
        );
        assert!(self_err.is_err());

        let stage_err = upgrade_module(
            "guard-mod",
            InstallSource::LocalDir(stale_stage.clone()),
            InstallOptions::default(),
            &temp_state,
            None,
        );
        assert!(stage_err.is_err());
        let _ = fs::remove_dir_all(&stale_stage);

        // Ingest failure (nonexistent outside directory) must clean up its own stage_upg_<uuid>
        let missing_external =
            std::env::temp_dir().join(format!("missing_upg_src_{}", uuid::Uuid::new_v4()));
        let ingest_err = upgrade_module(
            "guard-mod",
            InstallSource::LocalDir(missing_external),
            InstallOptions::default(),
            &temp_state,
            None,
        );
        assert!(ingest_err.is_err());
        let leaked = fs::read_dir(&modules_root)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("stage_"));
        assert!(!leaked, "ingest error must clean up stage_upg_<uuid>");
        assert!(self_dir.is_dir());

        let _ = fs::remove_dir_all(&v1_dir);
        let _ = fs::remove_dir_all(&temp_state);
    }

    #[test]
    fn test_upgrade_module_not_found() {
        let temp_state =
            std::env::temp_dir().join(format!("gw_upg_state_{}", uuid::Uuid::new_v4()));
        let dummy_dir = std::env::temp_dir().join(format!("dummy_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dummy_dir).unwrap();

        let opts = InstallOptions::default();
        let res = upgrade_module(
            "non-existent-module",
            InstallSource::LocalDir(dummy_dir.clone()),
            opts,
            &temp_state,
            None,
        );
        assert!(matches!(res, Err(ModuleError::NotFound(_))));

        let _ = fs::remove_dir_all(&dummy_dir);
        let _ = fs::remove_dir_all(&temp_state);
    }
}

#[cfg(test)]
#[path = "upgrade_preserve_tests.rs"]
mod preserve_tests;
