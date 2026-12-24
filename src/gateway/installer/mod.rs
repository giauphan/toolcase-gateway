//! Platform module installer and converter.
//!
//! Supports installing self-contained modules from GitHub repositories,
//! zip archives, or local directories with automated manifest discovery,
//! conversion, path sanitization, and execution wrapping.

pub mod builder;
mod ingest;
mod manifest;
mod upgrade;
pub mod validation;

pub use ingest::{copy_dir_all, decode_base64, resolve_source};
pub use upgrade::upgrade_module;
pub use validation::{
    validate_module_manifest_direct, validate_module_source, ModuleValidationReport,
};

use crate::gateway::modules::{ModuleError, PersonalManifest};
use ingest::{extract_source_url, ingest_source_into_staging};
use manifest::{discover_or_synthesize_manifest, finalize_module_entrypoint, read_module_manifest};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Maximum age before orphaned transient `stage_*` / `backup_*` / `tmp_*` folders
/// inside `$GW_STATE_DIR/modules` are swept during directory scanning.
pub(crate) const STALE_TRANSIENT_INSTALLER_TTL: Duration = Duration::from_secs(15 * 60);

/// RAII drop guard ensuring temporary installer/upgrader staging directories
/// are removed automatically whenever an early error or panic unwinds before swap.
pub(crate) struct StagingDirGuard {
    path: PathBuf,
    armed: bool,
}

impl StagingDirGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if self.armed && self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Returns `true` if `name` is a temporary installer staging or backup directory prefix.
pub(crate) fn is_transient_installer_artifact_name(name: &str) -> bool {
    name.starts_with("stage_") || name.starts_with("backup_") || name.starts_with("tmp_")
}

/// Returns `true` if `name` must be skipped during module auto-discovery scanning.
pub(crate) fn is_transient_installer_dir_name(name: &str) -> bool {
    name.is_empty() || name.starts_with('.') || is_transient_installer_artifact_name(name)
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let base = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut out = PathBuf::new();
    for comp in base.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonicalize_or_normalize(path: &Path) -> PathBuf {
    let lex = normalize_lexical_path(path);
    if let Ok(canon) = fs::canonicalize(&lex) {
        return canon;
    }
    let mut suffix: Vec<OsString> = Vec::new();
    let mut cur = lex.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(mut canon_parent) = fs::canonicalize(parent) {
            for part in suffix.into_iter().rev() {
                canon_parent.push(part);
            }
            return canon_parent;
        }
        cur = parent;
    }
    lex
}

/// Returns `true` if `candidate` resolves inside `$GW_STATE_DIR/modules` (including
/// installed runtime directories `<state_dir>/modules/<id>` and `stage_*` folders),
/// which must never be used as upstream upgrade sources.
pub(crate) fn is_managed_state_module_path(candidate: &Path, state_dir: &Path) -> bool {
    let modules_root = canonicalize_or_normalize(&state_dir.join("modules"));
    let norm_candidate = canonicalize_or_normalize(candidate);
    norm_candidate.starts_with(&modules_root)
}

/// Removes stale transient `stage_*` / `backup_*` / `tmp_*` directories older than `max_age`.
pub(crate) fn sweep_stale_transient_installer_dirs(modules_root: &Path, max_age: Duration) {
    let Ok(entries) = fs::read_dir(modules_root) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name_os = entry.file_name();
        let name = name_os.to_string_lossy();
        if !is_transient_installer_artifact_name(&name) {
            continue;
        }
        let is_stale = fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age >= max_age);
        if is_stale {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// Source descriptor for module installation.
#[derive(Debug, Clone)]
pub enum InstallSource {
    GitHubUrl(String),
    ZipUrl(String),
    ZipFile(PathBuf),
    ZipBytes(Vec<u8>),
    LocalDir(PathBuf),
}

/// Optional configuration overrides when installing a module.
#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    pub id: Option<String>,
    pub name: Option<String>,
    pub namespace: Option<String>,
    pub entrypoint: Option<String>,
    pub protocol: Option<String>,
    pub branch: Option<String>,
}

/// Returns the runtime state directory from `GW_STATE_DIR` or defaults to the canonical `.gw_state`.
pub fn get_state_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("GW_STATE_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            return if p.is_absolute() {
                p
            } else {
                std::env::current_dir().map(|cwd| cwd.join(&p)).unwrap_or(p)
            };
        }
    }

    // 1. If currently in gateway directory with existing .gw_state
    let local = Path::new(".gw_state");
    if local.is_dir() {
        if let Ok(cwd) = std::env::current_dir() {
            return cwd.join(local);
        }
        return local.to_path_buf();
    }

    // 2. Discover via executable path (e.g. symlinked in ~/.cargo/bin or under target/)
    if let Ok(exe) = std::env::current_exe() {
        let resolved = std::fs::canonicalize(&exe).unwrap_or(exe);
        for ancestor in resolved.ancestors() {
            let candidate = ancestor.join(".gw_state");
            if candidate.is_dir() {
                return candidate;
            }
        }
    }

    // 3. Search up from current working directory within project boundary and depth limit
    if let Ok(cwd) = std::env::current_dir() {
        for (depth, ancestor) in cwd.ancestors().enumerate() {
            if depth > 4 {
                break;
            }
            let candidate = ancestor.join(".gw_state");
            if candidate.is_dir() {
                return candidate;
            }
            // Stop traversal once we reach a VCS root or project boundary so we don't
            // silently adopt an unrelated parent directory's .gw_state.
            if ancestor.join(".git").exists() || ancestor.join("Cargo.toml").exists() {
                break;
            }
        }
    }

    // 4. Check user home directory paths
    if let Ok(home) = std::env::var("HOME") {
        let home_gw = PathBuf::from(&home).join(".gw_state");
        if home_gw.is_dir() {
            return home_gw;
        }
        let home_toolcase = PathBuf::from(&home)
            .join(".toolcase-gateway")
            .join(".gw_state");
        if home_toolcase.is_dir() {
            return home_toolcase;
        }
    }

    PathBuf::from(".gw_state")
}

/// Resolves a local directory path across working directory, gateway state directory root,
/// and executable ancestor boundaries.
pub fn resolve_local_directory_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("git@")
    {
        return None;
    }

    let direct = PathBuf::from(trimmed);
    if direct.is_dir() {
        return Some(direct);
    }

    // Try relative to the parent of the state directory or sibling checkouts
    let state_dir = get_state_dir();
    if let Some(parent) = state_dir.parent() {
        let candidate = parent.join(trimmed);
        if candidate.is_dir() {
            return Some(candidate);
        }
        if let Some(workspace_parent) = parent.parent() {
            let candidate = workspace_parent.join(trimmed);
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }

    // Try relative to current working directory or sibling checkouts
    if let Ok(cwd) = std::env::current_dir() {
        let candidate = cwd.join(trimmed);
        if candidate.is_dir() {
            return Some(candidate);
        }
        if let Some(parent) = cwd.parent() {
            let candidate = parent.join(trimmed);
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }

    // Try relative to ancestor directories of the current executable
    if let Ok(exe) = std::env::current_exe() {
        let mut curr = exe.parent();
        while let Some(parent) = curr {
            let candidate = parent.join(trimmed);
            if candidate.is_dir() {
                return Some(candidate);
            }
            curr = parent.parent();
        }
    }

    None
}

/// Auto-discovers self-contained modules from directories (modular plugin paradigm).
pub fn scan_and_register_modules(
    registry: &mut crate::gateway::modules::ModuleRegistry,
    state_dir: &Path,
) -> Vec<PersonalManifest> {
    let state_modules_root = state_dir.join("modules");
    sweep_stale_transient_installer_dirs(&state_modules_root, STALE_TRANSIENT_INSTALLER_TTL);
    let search_roots = [
        state_modules_root,
        PathBuf::from("modules"),
        PathBuf::from("addons"),
    ];
    let mut newly_registered = Vec::new();
    for root in &search_roots {
        scan_directory_for_modules(root, state_dir, registry, &mut newly_registered);
    }
    newly_registered
}

fn scan_directory_for_modules(
    root: &Path,
    state_dir: &Path,
    registry: &mut crate::gateway::modules::ModuleRegistry,
    newly_registered: &mut Vec<PersonalManifest>,
) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut candidate_dirs: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| {
            let name_os = entry.file_name();
            let name = name_os.to_string_lossy();
            if is_transient_installer_dir_name(&name) {
                return None;
            }
            let path = entry.path();
            path.is_dir().then_some(path)
        })
        .collect();
    candidate_dirs.sort();

    for path in candidate_dirs {
        try_register_module_from_dir(&path, state_dir, registry, newly_registered);
    }
}

fn try_register_module_from_dir(
    path: &Path,
    state_dir: &Path,
    registry: &mut crate::gateway::modules::ModuleRegistry,
    newly_registered: &mut Vec<PersonalManifest>,
) {
    const CANDIDATES: &[&str] = &[
        "module.json",
        "manifest.json",
        "__manifest__.json",
        "toolcase-module.json",
    ];

    for name in CANDIDATES {
        let mpath = path.join(name);
        if let Some(mut manifest) = read_module_manifest(&mpath, path) {
            if manifest.source.is_none() && !is_managed_state_module_path(path, state_dir) {
                manifest.source = Some(path.to_string_lossy().to_string());
            }
            if registry.is_uninstalled(&manifest.id) {
                break;
            }
            if registry.get_module(&manifest.id).is_none()
                && registry.register_personal_module(manifest.clone()).is_ok()
            {
                newly_registered.push(manifest);
            }
            break;
        }
    }
}

/// Installs a module from any supported source into `$GW_STATE_DIR/modules/<id>`.
/// Discovers or synthesizes a self-contained `PersonalManifest`.
pub fn install_module(
    source: InstallSource,
    options: InstallOptions,
    state_dir: &Path,
) -> Result<PersonalManifest, ModuleError> {
    let modules_root = state_dir.join("modules");
    fs::create_dir_all(&modules_root)
        .map_err(|e| ModuleError::InvalidManifest(format!("Failed to create modules root: {e}")))?;

    // Create a temporary staging directory guarded by RAII cleanup on any early return
    let staging_id = format!("stage_{}", uuid::Uuid::new_v4());
    let staging_dir = modules_root.join(&staging_id);
    fs::create_dir_all(&staging_dir)
        .map_err(|e| ModuleError::InvalidManifest(format!("Failed to create staging dir: {e}")))?;
    let mut staging_guard = StagingDirGuard::new(staging_dir.clone());

    // Ingest the source files into staging_dir
    ingest_source_into_staging(&source, options.branch.as_deref(), &staging_dir)?;
    let source_str = extract_source_url(&source);

    // Discover or synthesize the manifest
    let mut manifest = discover_or_synthesize_manifest(&staging_dir, &options)?;

    if let Some(src) = source_str {
        if manifest.source.is_none() {
            manifest.source = Some(src);
        }
    }

    // Validate ID strictly to prevent path traversal or malformed paths
    let id_valid = !manifest.id.is_empty()
        && manifest
            .id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && !is_transient_installer_dir_name(&manifest.id);
    if !id_valid {
        return Err(ModuleError::InvalidId(manifest.id.clone()));
    }

    // Validate Namespace (path URL prefix is required and must start with /)
    let ns_trimmed = manifest.namespace.trim().trim_end_matches('/');
    crate::modules::validation::validate_module_namespace(
        ns_trimmed,
        &manifest.namespace,
        &manifest.id,
        &std::collections::HashMap::new(),
    )?;
    manifest.namespace = ns_trimmed.to_string();

    if let Some(ref grp) = manifest.group {
        crate::modules::validation::validate_sub_providers(&grp.providers)?;
    }

    // Compile Rust module in staging if Cargo.toml is present
    builder::build_rust_module_if_present(&staging_dir, &manifest.id)?;

    // Determine final module directory
    let target_dir = modules_root.join(&manifest.id);
    if target_dir.exists() {
        return Err(ModuleError::InvalidManifest(format!(
            "Module directory for '{}' already exists; remove the module first",
            manifest.id
        )));
    }

    fs::rename(&staging_dir, &target_dir).map_err(|e| {
        ModuleError::InvalidManifest(format!("Failed to finalize module directory: {e}"))
    })?;
    staging_guard.disarm();

    // Resolve entrypoint to absolute path inside target_dir and set executable permissions
    finalize_module_entrypoint(&mut manifest, &target_dir)?;

    // Persist finalized manifest.json into the module directory
    let manifest_path = target_dir.join("module.json");
    if let Ok(json) = serde_json::to_string_pretty(&manifest) {
        let _ = fs::write(manifest_path, json);
    }

    Ok(manifest)
}

/// Cleans up extracted module files from `$GW_STATE_DIR/modules/<id>`, `addons/<id>`, and `modules/<id>`.
pub fn cleanup_module_files(id: &str, state_dir: &Path) {
    let targets = [
        state_dir.join("modules").join(id),
        PathBuf::from("addons").join(id),
        PathBuf::from("modules").join(id),
    ];
    for target in &targets {
        if target.exists() {
            let _ = fs::remove_dir_all(target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_base64_decode_valid() {
        let input = "SGVsbG8gV29ybGQ=";
        let decoded = decode_base64(input).unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), "Hello World");
    }

    #[test]
    fn test_resolve_source_github_and_zip() {
        match resolve_source("https://github.com/my-org/my-module") {
            InstallSource::GitHubUrl(u) => assert!(u.contains("my-org/my-module")),
            _ => panic!("Expected GitHubUrl"),
        }

        match resolve_source("https://example.com/archive.zip") {
            InstallSource::ZipUrl(u) => assert!(u.contains("archive.zip")),
            _ => panic!("Expected ZipUrl"),
        }
    }

    #[test]
    fn test_resolve_local_directory_path() {
        assert_eq!(
            resolve_local_directory_path("https://github.com/foo/bar"),
            None
        );
        assert_eq!(resolve_local_directory_path(""), None);
        assert_eq!(resolve_local_directory_path("nonexistent_dir_12345"), None);

        let src_dir = std::env::temp_dir().join(format!("test_resolve_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&src_dir).unwrap();
        assert_eq!(
            resolve_local_directory_path(&src_dir.to_string_lossy()),
            Some(src_dir.clone())
        );
        let _ = fs::remove_dir_all(&src_dir);
    }

    #[test]
    fn test_install_module_from_local_dir_with_python_script() {
        let temp_state = std::env::temp_dir().join(format!("gw_state_{}", uuid::Uuid::new_v4()));
        let source_dir = std::env::temp_dir().join(format!("src_mod_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&source_dir).unwrap();

        let py_script = source_dir.join("main.py");
        fs::write(&py_script, "print('{\"status\": 200}')").unwrap();

        let options = InstallOptions {
            id: Some("test-py-module".to_string()),
            name: Some("Test Py Module".to_string()),
            namespace: Some("/custom/py".to_string()),
            ..Default::default()
        };

        let manifest = install_module(
            InstallSource::LocalDir(source_dir.clone()),
            options,
            &temp_state,
        )
        .expect("install succeeds");

        assert_eq!(manifest.id, "test-py-module");
        assert_eq!(manifest.namespace, "/custom/py");
        assert!(manifest.entrypoint.ends_with("run.sh"));
        assert!(Path::new(&manifest.entrypoint).is_file());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ep_meta = fs::metadata(&manifest.entrypoint).unwrap();
            assert_eq!(ep_meta.permissions().mode() & 0o777, 0o700);
        }

        cleanup_module_files("test-py-module", &temp_state);
        assert!(!temp_state.join("modules").join("test-py-module").exists());

        let _ = fs::remove_dir_all(&source_dir);
        let _ = fs::remove_dir_all(&temp_state);
    }

    #[test]
    fn test_install_module_local_http_preserves_url_entrypoint() {
        let temp_state = std::env::temp_dir().join(format!("gw_state_{}", uuid::Uuid::new_v4()));
        let source_dir = std::env::temp_dir().join(format!("src_mod_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&source_dir).unwrap();

        let options = InstallOptions {
            id: Some("test-http-module".to_string()),
            name: Some("Test HTTP Module".to_string()),
            namespace: Some("/custom/http".to_string()),
            entrypoint: Some("http://127.0.0.1:8080".to_string()),
            protocol: Some("local-http".to_string()),
            ..Default::default()
        };

        let manifest = install_module(
            InstallSource::LocalDir(source_dir.clone()),
            options,
            &temp_state,
        )
        .expect("install succeeds");

        assert_eq!(manifest.id, "test-http-module");
        assert_eq!(manifest.entrypoint, "http://127.0.0.1:8080");
        assert_eq!(manifest.protocol, "local-http");

        let mod_dir = temp_state.join("modules").join("test-http-module");
        let loaded =
            read_module_manifest(&mod_dir.join("module.json"), &mod_dir).expect("reads manifest");
        assert_eq!(loaded.entrypoint, "http://127.0.0.1:8080");

        cleanup_module_files("test-http-module", &temp_state);
        let _ = fs::remove_dir_all(&source_dir);
        let _ = fs::remove_dir_all(&temp_state);
    }

    #[test]
    fn test_scan_skips_transient_stage_and_backup_dirs_and_cleans_failed_install_staging() {
        let temp_state = std::env::temp_dir().join(format!("gw_scan_{}", uuid::Uuid::new_v4()));
        let modules_root = temp_state.join("modules");
        let orphan_stage = modules_root.join("stage_upg_224901d1-dead-beef");
        let real_mod = modules_root.join("real-guard-mod");
        fs::create_dir_all(&orphan_stage).unwrap();
        fs::create_dir_all(&real_mod).unwrap();

        // Orphaned staging dir carries an ancient v1.0.0 manifest for the same module ID
        fs::write(
            orphan_stage.join("module.json"),
            serde_json::json!({
                "id": "real-guard-mod",
                "name": "Stale Staging Copy",
                "version": "1.0.0",
                "namespace": "/custom/real-guard",
                "entrypoint": "run.sh",
                "protocol": "stdio-stream"
            })
            .to_string(),
        )
        .unwrap();
        fs::write(orphan_stage.join("run.sh"), "#!/bin/sh\necho old\n").unwrap();

        // Real installed module is v2.5.0 without explicit source field
        fs::write(
            real_mod.join("module.json"),
            serde_json::json!({
                "id": "real-guard-mod",
                "name": "Real Guard Module",
                "version": "2.5.0",
                "namespace": "/custom/real-guard",
                "entrypoint": "run.sh",
                "protocol": "stdio-stream"
            })
            .to_string(),
        )
        .unwrap();
        fs::write(real_mod.join("run.sh"), "#!/bin/sh\necho v2.5\n").unwrap();

        let mut reg = crate::gateway::modules::ModuleRegistry::new();
        scan_directory_for_modules(&modules_root, &temp_state, &mut reg, &mut Vec::new());

        let registered = reg
            .get_personal_manifest("real-guard-mod")
            .expect("registers real module");
        assert_eq!(registered.version, "2.5.0");
        assert_eq!(registered.name, "Real Guard Module");
        // Installed runtime dir under $GW_STATE_DIR/modules must not pollute manifest.source
        assert_eq!(registered.source, None);

        // Failed install from nonexistent LocalDir must not leak any stage_* directory
        let missing_src = temp_state.join("nonexistent_src_dir");
        let err = install_module(
            InstallSource::LocalDir(missing_src),
            InstallOptions::default(),
            &temp_state,
        );
        assert!(err.is_err());
        let leaked_stage = fs::read_dir(&modules_root).unwrap().flatten().any(|e| {
            e.file_name().to_string_lossy().starts_with("stage_") && e.path() != orphan_stage
        });
        assert!(!leaked_stage, "failed install must clean up stage_<uuid>");

        // Stale sweep with zero TTL removes orphan_stage while keeping real_mod untouched
        sweep_stale_transient_installer_dirs(&modules_root, Duration::ZERO);
        assert!(!orphan_stage.exists());
        assert!(real_mod.is_dir());

        let _ = fs::remove_dir_all(&temp_state);
    }
}
