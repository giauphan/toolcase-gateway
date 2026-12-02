//! Automated compilation and build lifecycle for native Rust modules.
//!
//! Inspects staging directories for `Cargo.toml`, compiles release binaries
//! via `cargo build --release`, and guarantees zero cold-start execution latency.

use crate::gateway::modules::ModuleError;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Checks if `cargo` is installed and executable on the host system.
pub fn is_cargo_available() -> bool {
    Command::new("cargo")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

fn parse_toml_name_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with("name") {
        return None;
    }
    let (_, val) = trimmed.split_once('=')?;
    let name = val.trim().trim_matches('"').trim_matches('\'').trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn extract_bin_section_name(content: &str) -> Option<String> {
    let pos = content.find("[[bin]]")?;
    for line in content[pos..].lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("[[") && !trimmed.starts_with("[[bin]]") {
            break;
        }
        if let Some(name) = parse_toml_name_line(trimmed) {
            return Some(name);
        }
    }
    None
}

fn extract_package_name(content: &str) -> Option<String> {
    content.lines().find_map(parse_toml_name_line)
}

/// Discovers the expected binary name from Cargo.toml or falls back to `default_id`.
pub fn detect_crate_binary_name(cargo_toml_path: &Path, default_id: &str) -> String {
    let Ok(content) = fs::read_to_string(cargo_toml_path) else {
        return default_id.to_string();
    };
    extract_bin_section_name(&content)
        .or_else(|| extract_package_name(&content))
        .unwrap_or_else(|| default_id.to_string())
}

fn is_file_newer_than(path: &Path, reference: std::time::SystemTime) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .is_ok_and(|mtime| mtime > reference)
}

fn is_dir_newer_than(dir: &Path, reference: std::time::SystemTime) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| is_file_newer_than(&entry.path(), reference))
}

fn extract_package_version(cargo_toml_path: &Path) -> Option<String> {
    let content = fs::read_to_string(cargo_toml_path).ok()?;
    let mut in_package = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
            continue;
        }
        if !in_package || !trimmed.starts_with("version") {
            continue;
        }
        if let Some((key, val)) = trimmed.split_once('=') {
            if key.trim() == "version" {
                let ver = val.trim().trim_matches('"').trim_matches('\'').trim();
                if !ver.is_empty() {
                    return Some(ver.to_string());
                }
            }
        }
    }
    None
}

fn is_file_significantly_newer(
    path: &Path,
    reference: std::time::SystemTime,
    grace: std::time::Duration,
) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|mtime| mtime.duration_since(reference).ok())
        .is_some_and(|delta| delta > grace)
}

fn is_dir_significantly_newer(
    dir: &Path,
    reference: std::time::SystemTime,
    grace: std::time::Duration,
) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if is_dir_significantly_newer(&path, reference, grace) {
                return true;
            }
        } else if is_file_significantly_newer(&path, reference, grace) {
            return true;
        }
    }
    false
}

/// Verifies whether a precompiled binary shipped in a freshly cloned/extracted repository
/// executes cleanly on this host and reports the exact package version declared in `Cargo.toml`.
pub fn is_prebuilt_binary_version_match(
    dir: &Path,
    cargo_toml: &Path,
    binary_path: &Path,
) -> bool {
    if !binary_path.is_file() {
        return false;
    }
    let Some(expected_ver) = extract_package_version(cargo_toml) else {
        return false;
    };
    let Ok(bin_mtime) = fs::metadata(binary_path).and_then(|m| m.modified()) else {
        return false;
    };
    let clone_grace = std::time::Duration::from_secs(10);
    if is_file_significantly_newer(cargo_toml, bin_mtime, clone_grace)
        || is_dir_significantly_newer(&dir.join("src"), bin_mtime, clone_grace)
    {
        return false;
    }

    ensure_executable(binary_path);
    let mut cmd = Command::new(binary_path);
    cmd.arg("--version");
    let Ok(out) = run_command_with_timeout(cmd, std::time::Duration::from_secs(3)) else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout.contains(&expected_ver)
}

/// Checks if the precompiled binary exists and is newer than all Rust source files and Cargo.toml.
pub fn is_binary_fresh(dir: &Path, binary_path: &Path) -> bool {
    let Ok(bin_mtime) = fs::metadata(binary_path).and_then(|m| m.modified()) else {
        return false;
    };
    if is_file_newer_than(&dir.join("Cargo.toml"), bin_mtime) {
        return false;
    }
    !is_dir_newer_than(&dir.join("src"), bin_mtime)
}

/// Resolves a path to an absolute path so child processes with `current_dir` do not double-prefix relative paths.
fn resolve_absolute_path(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if path.is_relative() {
        if let Ok(cwd) = std::env::current_dir() {
            return cwd.join(path);
        }
    }
    path.to_path_buf()
}

fn ensure_executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path.is_file() {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
        }
    }
}

/// Executes a command with a bounded execution timeout, killing the process on expiration.
pub fn run_command_with_timeout(
    mut cmd: Command,
    timeout: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let stdout_handle = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(mut r) = stdout_pipe.take() {
            let _ = std::io::Read::read_to_end(&mut r, &mut b);
        }
        b
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(mut r) = stderr_pipe.take() {
            let _ = std::io::Read::read_to_end(&mut r, &mut b);
        }
        b
    });

    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait()? {
            Some(st) => break st,
            None => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("Command timed out after {timeout:?}"),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// Compiles a Rust module in staging if `Cargo.toml` is present and binary needs building.
pub fn build_rust_module_if_present(
    staging_dir: &Path,
    module_id: &str,
) -> Result<Option<PathBuf>, ModuleError> {
    let abs_staging = resolve_absolute_path(staging_dir);
    let cargo_toml = abs_staging.join("Cargo.toml");
    if !cargo_toml.is_file() {
        return Ok(None);
    }

    let bin_name = detect_crate_binary_name(&cargo_toml, module_id);
    let target_bin = abs_staging.join(&bin_name);
    let release_subdir_bin = abs_staging.join("target").join("release").join(&bin_name);

    if is_binary_fresh(&abs_staging, &target_bin)
        || is_prebuilt_binary_version_match(&abs_staging, &cargo_toml, &target_bin)
    {
        ensure_executable(&target_bin);
        return Ok(Some(target_bin));
    }

    if is_binary_fresh(&abs_staging, &release_subdir_bin)
        || is_prebuilt_binary_version_match(&abs_staging, &cargo_toml, &release_subdir_bin)
    {
        let _ = fs::copy(&release_subdir_bin, &target_bin);
        ensure_executable(&release_subdir_bin);
        ensure_executable(&target_bin);
        return Ok(Some(target_bin));
    }

    if !is_cargo_available() {
        if target_bin.is_file() {
            ensure_executable(&target_bin);
            return Ok(Some(target_bin));
        }
        if release_subdir_bin.is_file() {
            let _ = fs::copy(&release_subdir_bin, &target_bin);
            ensure_executable(&target_bin);
            return Ok(Some(target_bin));
        }
        return Err(ModuleError::InvalidManifest(format!(
            "Rust module '{module_id}' has Cargo.toml but no native binary, and 'cargo' is not installed on host"
        )));
    }

    // Run cargo build --release using absolute paths so current_dir does not double-prefix relative staging paths
    let module_target_dir = abs_staging.join("target");
    let mut cmd = Command::new("cargo");
    cmd.arg("build")
        .arg("--release")
        .arg("--manifest-path")
        .arg(&cargo_toml)
        .current_dir(&abs_staging)
        .env("CARGO_TARGET_DIR", &module_target_dir);

    let output =
        run_command_with_timeout(cmd, std::time::Duration::from_secs(180)).map_err(|e| {
            ModuleError::InvalidManifest(format!("Failed to execute 'cargo build': {e}"))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ModuleError::InvalidManifest(format!(
            "Compilation of Rust module '{module_id}' failed: {stderr}"
        )));
    }

    // Locate compiled binary in target/release/<bin_name> or fallback
    let release_bin = module_target_dir.join("release").join(&bin_name);
    let final_bin = if release_bin.is_file() {
        if release_bin != target_bin {
            let _ = fs::copy(&release_bin, &target_bin);
        }
        ensure_executable(&release_bin);
        target_bin
    } else {
        target_bin
    };

    ensure_executable(&final_bin);
    Ok(Some(final_bin))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_cargo_available() {
        // Cargo should be available in our dev/CI environment
        assert!(is_cargo_available());
    }

    #[test]
    fn test_detect_crate_binary_name() {
        let temp = std::env::temp_dir().join(format!("test_builder_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp).unwrap();
        let cargo_toml = temp.join("Cargo.toml");
        fs::write(
            &cargo_toml,
            r#"
[package]
name = "my-test-package"
version = "0.1.0"

[[bin]]
name = "custom-binary-exe"
path = "src/main.rs"
"#,
        )
        .unwrap();

        let bin_name = detect_crate_binary_name(&cargo_toml, "fallback");
        assert_eq!(bin_name, "custom-binary-exe");

        let cargo_toml_no_bin = temp.join("Cargo_no_bin.toml");
        fs::write(
            &cargo_toml_no_bin,
            r#"
[package]
name = "pkg-only"
version = "0.1.0"
"#,
        )
        .unwrap();
        let bin_name2 = detect_crate_binary_name(&cargo_toml_no_bin, "fallback");
        assert_eq!(bin_name2, "pkg-only");
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn test_is_binary_fresh_and_missing() {
        let temp =
            std::env::temp_dir().join(format!("test_builder_fresh_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp).unwrap();
        let bin = temp.join("nonexistent");
        assert!(!is_binary_fresh(&temp, &bin));
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn test_build_rust_module_with_relative_staging_path() {
        let abs_base =
            std::env::temp_dir().join(format!("test_rel_stage_{}", uuid::Uuid::new_v4()));
        let src_dir = abs_base.join("src");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(
            abs_base.join("Cargo.toml"),
            "[package]\nname = \"mini-rel-mod\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(src_dir.join("main.rs"), "fn main() {}\n").unwrap();

        // Construct a relative path from current_dir to abs_base (e.g. "../../../../tmp/test_rel_stage_...")
        let cwd = std::env::current_dir().unwrap();
        let depth = cwd.components().count();
        let mut rel_path = PathBuf::new();
        for _ in 0..depth.saturating_sub(1) {
            rel_path.push("..");
        }
        rel_path.push(abs_base.strip_prefix("/").unwrap_or(&abs_base));
        assert!(rel_path.is_relative());

        let built = build_rust_module_if_present(&rel_path, "mini-rel-mod")
            .expect("relative staging path build should succeed")
            .expect("binary path returned");
        assert!(built.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = fs::metadata(&built).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        }

        let _ = fs::remove_dir_all(&abs_base);
    }

    #[test]
    #[cfg(unix)]
    fn test_prebuilt_binary_version_match_skips_redundant_rebuild() {
        let temp = std::env::temp_dir().join(format!(
            "test_prebuilt_match_{}",
            uuid::Uuid::new_v4()
        ));
        let src_dir = temp.join("src");
        fs::create_dir_all(&src_dir).unwrap();

        let bin_path = temp.join("proxy-guard");
        fs::write(&bin_path, "#!/bin/sh\necho 'proxy-guard 1.24.1'\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(15));

        // Simulate git clone creating Cargo.toml & src/ right after the prebuilt binary
        let cargo_toml = temp.join("Cargo.toml");
        fs::write(
            &cargo_toml,
            "[package]\nname = \"proxy-guard\"\nversion = \"1.24.1\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(src_dir.join("main.rs"), "fn main() {}\n").unwrap();

        assert!(!is_binary_fresh(&temp, &bin_path));
        assert!(is_prebuilt_binary_version_match(
            &temp,
            &cargo_toml,
            &bin_path
        ));

        // Version mismatch must return false so stale binaries trigger a rebuild
        fs::write(
            &cargo_toml,
            "[package]\nname = \"proxy-guard\"\nversion = \"1.25.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        assert!(!is_prebuilt_binary_version_match(
            &temp,
            &cargo_toml,
            &bin_path
        ));

        let _ = fs::remove_dir_all(&temp);
    }
}
