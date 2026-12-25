//! Remote and local archive ingestion for gateway modules.

use super::InstallSource;
use crate::gateway::archive::extract_zip;
use crate::gateway::modules::ModuleError;
use std::fs;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::time::Duration;
use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_GITHUB_IDENT_LEN: usize = 128;
const GITHUB_TOKEN_ENV_KEYS: [&str; 3] = ["GW_GITHUB_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"];

/// Resolves an optional GitHub token for private repository install/upgrade flows.
/// Never logs or persists the secret value.
fn resolve_github_token_with(mut get_env: impl FnMut(&str) -> Option<String>) -> Option<String> {
    for key in GITHUB_TOKEN_ENV_KEYS {
        if let Some(val) = get_env(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn resolve_github_token() -> Option<String> {
    resolve_github_token_with(|k| std::env::var(k).ok())
}

/// Returns true only for GitHub-owned HTTPS archive hosts so tokens never leak to third parties.
fn is_github_archive_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.split(':').next().unwrap_or("");
    matches!(host, "codeload.github.com" | "api.github.com")
}

/// Builds a safe `git -c http.https://github.com/.extraheader=...` value using `x-access-token`.
fn github_basic_auth_extraheader(token: &str) -> String {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;
    let encoded = STANDARD.encode(format!("x-access-token:{token}").as_bytes());
    format!("AUTHORIZATION: basic {encoded}")
}

fn is_safe_github_ident(value: &str) -> bool {
    if value.is_empty()
        || value.len() > MAX_GITHUB_IDENT_LEN
        || value.starts_with('-')
        || value == "."
        || value == ".."
        || value.contains("..")
    {
        return false;
    }
    value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn validate_https_zip_url(raw_url: &str) -> Result<String, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err("Archive URL must not be empty".into());
    }
    if trimmed.chars().any(|c| c.is_control() || c == '\\') {
        return Err("Archive URL contains forbidden control characters or backslashes".into());
    }
    let Some(rest) = trimmed
        .get(..8)
        .filter(|prefix| prefix.eq_ignore_ascii_case("https://"))
        .and_then(|_| trimmed.get(8..))
    else {
        return Err("Archive URL must use https://".into());
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err("Archive URL is missing host".into());
    }
    if authority.contains('@') {
        return Err("Archive URL must not contain userinfo (@)".into());
    }
    Ok(trimmed.to_string())
}

fn is_forbidden_ipv4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    v4.is_loopback()
        || v4.is_unspecified()
        || octets[0] == 0
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_multicast()
        || v4.is_broadcast()
        || v4.is_documentation()
        || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        || (octets[0] == 198 && (18..=19).contains(&octets[1]))
        || octets[0] >= 240
}

fn is_forbidden_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_forbidden_ipv4(v4);
    }
    let segs = v6.segments();
    let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
    let is_unique_local = (segs[0] & 0xfe00) == 0xfc00;
    let is_documentation = segs[0] == 0x2001 && segs[1] == 0x0db8;
    let is_nat64 = segs[0] == 0x0064
        && segs[1] == 0xff9b
        && (segs[2] == 0x0001 || (segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0));
    let is_6to4 = segs[0] == 0x2002;
    let is_teredo = segs[0] == 0x2001 && segs[1] == 0x0000;
    let is_discard = segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0;

    v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        || is_link_local
        || is_unique_local
        || is_documentation
        || is_nat64
        || is_6to4
        || is_teredo
        || is_discard
}

fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        IpAddr::V6(v6) => is_forbidden_ipv6(v6),
    }
}

#[derive(Debug, Default)]
struct SsrfGuardResolver {
    inner: DefaultResolver,
}

impl Resolver for SsrfGuardResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let resolved = self.inner.resolve(uri, config, timeout)?;
        if resolved.iter().any(|addr| is_forbidden_ip(addr.ip())) {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(resolved)
    }
}

pub(super) fn ingest_github(
    url: &str,
    branch: Option<&str>,
    target_dir: &Path,
) -> Result<(), ModuleError> {
    let clean_url = url.trim().trim_end_matches('/');
    let path = clean_url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("github.com/");
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() < 2 {
        return Err(ModuleError::InvalidManifest(format!(
            "Invalid GitHub URL: {url}"
        )));
    }
    let owner = parts[0];
    let repo = parts[1].trim_end_matches(".git");
    if !is_safe_github_ident(owner) || !is_safe_github_ident(repo) {
        return Err(ModuleError::InvalidManifest(format!(
            "Invalid GitHub owner or repository identifier in URL: {url}"
        )));
    }

    let inferred_branch = if branch.is_none() && parts.len() >= 4 && parts[2] == "tree" {
        Some(parts[3])
    } else {
        branch
    };
    if let Some(b) = inferred_branch {
        if !is_safe_github_ident(b) {
            return Err(ModuleError::InvalidManifest(format!(
                "Invalid GitHub branch identifier: '{b}'"
            )));
        }
    }

    let branches_to_try = if let Some(b) = inferred_branch {
        vec![b.to_string()]
    } else {
        vec!["main".to_string(), "master".to_string()]
    };

    let mut last_err = String::new();
    let gh_token = resolve_github_token();

    for b in branches_to_try {
        let zip_url = format!("https://codeload.github.com/{owner}/{repo}/zip/refs/heads/{b}");
        match fetch_url_bytes(&zip_url, gh_token.as_deref()) {
            Ok(bytes) => {
                extract_zip(&bytes, target_dir)
                    .map_err(|e| ModuleError::InvalidManifest(e.to_string()))?;
                return Ok(());
            }
            Err(e) => {
                last_err = format!("Failed to download branch '{b}': {e}");
            }
        }
    }

    let target_str = target_dir.to_str().ok_or_else(|| {
        ModuleError::InvalidManifest("Staging directory path is not valid UTF-8".into())
    })?;
    let mut git_cmd = std::process::Command::new("git");
    git_cmd
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
    let clone_repo_url = format!("https://github.com/{owner}/{repo}.git");
    let extra_header = gh_token.as_deref().map(github_basic_auth_extraheader);
    let mut clone_args = Vec::with_capacity(8);
    if let Some(ref hdr) = extra_header {
        // Pass credentials via git config header (never embed tokens in URL).
        git_cmd
            .arg("-c")
            .arg(format!("http.https://github.com/.extraheader={hdr}"));
    }
    clone_args.extend(["clone", "--depth", "1"]);
    if let Some(b) = inferred_branch {
        clone_args.push("--branch");
        clone_args.push(b);
    }
    clone_args.push("--");
    clone_args.push(&clone_repo_url);
    clone_args.push(target_str);
    git_cmd.args(&clone_args);
    if let Ok(output) = super::builder::run_command_with_timeout(git_cmd, Duration::from_secs(60)) {
        if output.status.success() {
            let _ = fs::remove_dir_all(target_dir.join(".git"));
            return Ok(());
        }
    }

    if let Some(local_repo) = super::resolve_local_directory_path(repo)
        .or_else(|| super::resolve_local_directory_path(&format!("../{repo}")))
    {
        if local_repo.is_dir() {
            copy_dir_all(&local_repo, target_dir).map_err(|e| {
                ModuleError::InvalidManifest(format!("Failed to copy local repo: {e}"))
            })?;
            let _ = fs::remove_dir_all(target_dir.join(".git"));
            return Ok(());
        }
    }

    Err(ModuleError::InvalidManifest(format!(
        "Failed to download module from GitHub: {last_err}"
    )))
}

pub(super) fn ingest_zip_url(url: &str, target_dir: &Path) -> Result<(), ModuleError> {
    let bytes = fetch_url_bytes(url, None)
        .map_err(|e| ModuleError::InvalidManifest(format!("Failed to fetch zip URL: {e}")))?;
    extract_zip(&bytes, target_dir).map_err(|e| ModuleError::InvalidManifest(e.to_string()))?;
    Ok(())
}

pub(super) fn ingest_zip_file(path: &Path, target_dir: &Path) -> Result<(), ModuleError> {
    let meta = fs::metadata(path)
        .map_err(|e| ModuleError::InvalidManifest(format!("Failed to stat zip file: {e}")))?;
    if meta.len() > MAX_ARCHIVE_BYTES {
        return Err(ModuleError::InvalidManifest(
            "Local zip archive exceeds maximum permitted size (64MB)".into(),
        ));
    }
    let bytes = fs::read(path)
        .map_err(|e| ModuleError::InvalidManifest(format!("Failed to read zip file: {e}")))?;
    extract_zip(&bytes, target_dir).map_err(|e| ModuleError::InvalidManifest(e.to_string()))?;
    Ok(())
}

fn fetch_url_bytes(url: &str, github_bearer: Option<&str>) -> Result<Vec<u8>, String> {
    let validated_url = validate_https_zip_url(url)?;
    let config = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .timeout_connect(Some(Duration::from_secs(5)))
        .build();
    let agent = ureq::Agent::with_parts(
        config,
        DefaultConnector::default(),
        SsrfGuardResolver::default(),
    );

    let mut req = agent
        .get(&validated_url)
        .header("User-Agent", "toolcase-gateway");
    let send_gh_auth = github_bearer.is_some() && is_github_archive_url(&validated_url);
    if send_gh_auth {
        if let Some(tok) = github_bearer {
            req = req.header("Authorization", &format!("Bearer {tok}"));
        }
    }

    let resp = req.call().map_err(|e| format!("HTTP request error: {e}"))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        if matches!(status, 401 | 403 | 404) && is_github_archive_url(&validated_url) {
            let hint = if github_bearer.is_some() {
                "check that GW_GITHUB_TOKEN / GITHUB_TOKEN / GH_TOKEN has Contents: Read-only access to the repo"
            } else {
                "for private repos, set GW_GITHUB_TOKEN (or GITHUB_TOKEN / GH_TOKEN) with Contents: Read-only access"
            };
            return Err(format!(
                "HTTP {status} from GitHub archive endpoint ({hint})"
            ));
        }
        return Err(format!("HTTP {status} fetching archive"));
    }

    let mut bytes = Vec::new();
    let reader = resp.into_body().into_reader();
    let mut limited = reader.take(MAX_ARCHIVE_BYTES + 1);
    limited
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Failed to read response body: {e}"))?;

    if bytes.len() as u64 > MAX_ARCHIVE_BYTES {
        return Err("Downloaded archive exceeds maximum permitted size (64MB)".into());
    }
    Ok(bytes)
}

pub(super) fn unwrap_single_top_level_directory(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut dirs = Vec::new();
    let mut has_files = false;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name == "__MACOSX" {
            if name == "__MACOSX" {
                let _ = fs::remove_dir_all(entry.path());
            }
            continue;
        }
        match entry.file_type() {
            Ok(ft) if ft.is_dir() => dirs.push(entry.path()),
            Ok(ft) if ft.is_file() => has_files = true,
            _ => {}
        }
    }
    if !has_files && dirs.len() == 1 {
        let single_dir = &dirs[0];
        let temp_stage = dir.join(format!(".tmp_unwrap_{}", uuid::Uuid::new_v4()));
        if fs::rename(single_dir, &temp_stage).is_ok() {
            if let Ok(re_read) = fs::read_dir(&temp_stage) {
                for item in re_read.flatten() {
                    let target = dir.join(item.file_name());
                    let _ = fs::rename(item.path(), target);
                }
            }
            let _ = fs::remove_dir_all(&temp_stage);
        }
    }
}

#[allow(clippy::incompatible_msrv)]
pub fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        if ty.is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("Refusing to copy symlink: {}", from.display()),
            ));
        }
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
            if let Ok(meta) = from.metadata() {
                if let Ok(mtime) = meta.modified() {
                    if let Ok(f) = fs::OpenOptions::new().write(true).open(&to) {
                        let _ = f.set_modified(mtime);
                    }
                }
                #[cfg(unix)]
                {
                    let _ = fs::set_permissions(&to, meta.permissions());
                }
            }
        }
    }
    Ok(())
}

/// Resolves a string parameter into an `InstallSource`.
pub fn resolve_source(raw: &str) -> InstallSource {
    let trimmed = raw.trim();
    if trimmed.starts_with("https://github.com/") || trimmed.starts_with("http://github.com/") {
        InstallSource::GitHubUrl(trimmed.to_string())
    } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        InstallSource::ZipUrl(trimmed.to_string())
    } else {
        let p = PathBuf::from(trimmed);
        if p.is_file() {
            InstallSource::ZipFile(p)
        } else {
            InstallSource::LocalDir(p)
        }
    }
}

/// Decodes a base64 encoded byte sequence.
pub fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    while clean.len() % 4 != 0 {
        clean.push(b'=');
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for chunk in clean.chunks_exact(4) {
        let mut b = [0u32; 4];
        let mut pad = 0;
        for (i, &byte) in chunk.iter().enumerate() {
            if byte == b'=' {
                b[i] = 0;
                pad += 1;
            } else if let Some(pos) = TABLE.iter().position(|&t| t == byte) {
                b[i] = pos as u32;
            } else {
                return Err(format!("Invalid base64 character: {}", byte as char));
            }
        }
        let triple = (b[0] << 18) | (b[1] << 12) | (b[2] << 6) | b[3];
        out.push(((triple >> 16) & 0xFF) as u8);
        if pad < 2 {
            out.push(((triple >> 8) & 0xFF) as u8);
        }
        if pad < 1 {
            out.push((triple & 0xFF) as u8);
        }
    }
    Ok(out)
}

fn dispatch_source_ingest(
    source: &InstallSource,
    branch: Option<&str>,
    staging_dir: &Path,
) -> Result<(), ModuleError> {
    match source {
        InstallSource::GitHubUrl(url) => ingest_github(url, branch, staging_dir),
        InstallSource::ZipUrl(url) => ingest_zip_url(url, staging_dir),
        InstallSource::ZipFile(path) => ingest_zip_file(path, staging_dir),
        InstallSource::ZipBytes(bytes) => extract_zip(bytes, staging_dir)
            .map(|_| ())
            .map_err(|e| ModuleError::InvalidManifest(e.to_string())),
        InstallSource::LocalDir(dir) => {
            let target_dir = super::resolve_local_directory_path(&dir.to_string_lossy())
                .unwrap_or_else(|| dir.clone());
            if !target_dir.is_dir() {
                return Err(ModuleError::NotFound(format!(
                    "Local module source directory '{}' does not exist or is not a directory",
                    dir.display()
                )));
            }
            copy_dir_all(&target_dir, staging_dir)
                .map_err(|e| ModuleError::InvalidManifest(format!("Failed to copy directory: {e}")))
        }
    }
}

fn extract_github_tree_subpath(url: &str) -> Option<String> {
    let clean = url.trim().trim_end_matches('/');
    let path = clean
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("github.com/");
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 5 && parts[2] == "tree" {
        Some(parts[4..].join("/"))
    } else {
        None
    }
}

fn find_staged_subpath_dir(staging_dir: &Path, subpath: &str) -> Option<PathBuf> {
    let direct = staging_dir.join(subpath);
    if direct.is_dir() {
        return Some(direct);
    }
    let entries = fs::read_dir(staging_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && path.join(subpath).is_dir() {
            return Some(path.join(subpath));
        }
    }
    None
}

fn hoist_directory_to_staging(sub_dir: &Path, staging_dir: &Path) {
    let temp_hoist = staging_dir.with_file_name(format!(".tmp_hoist_{}", uuid::Uuid::new_v4()));
    let moved =
        fs::rename(sub_dir, &temp_hoist).is_ok() || copy_dir_all(sub_dir, &temp_hoist).is_ok();
    if !moved {
        return;
    }
    let _ = fs::remove_dir_all(staging_dir);
    if fs::rename(&temp_hoist, staging_dir).is_err() {
        let _ = fs::create_dir_all(staging_dir);
        let _ = copy_dir_all(&temp_hoist, staging_dir);
        let _ = fs::remove_dir_all(&temp_hoist);
    }
}

fn hoist_github_subpath_if_needed(source: &InstallSource, staging_dir: &Path) {
    let InstallSource::GitHubUrl(url) = source else {
        return;
    };
    let Some(subpath) = extract_github_tree_subpath(url) else {
        return;
    };
    if let Some(sub_dir) = find_staged_subpath_dir(staging_dir, &subpath) {
        hoist_directory_to_staging(&sub_dir, staging_dir);
    }
}

pub(super) fn ingest_source_into_staging(
    source: &InstallSource,
    branch: Option<&str>,
    staging_dir: &Path,
) -> Result<(), ModuleError> {
    if let Err(e) = dispatch_source_ingest(source, branch, staging_dir) {
        let _ = fs::remove_dir_all(staging_dir);
        return Err(e);
    }

    unwrap_single_top_level_directory(staging_dir);
    hoist_github_subpath_if_needed(source, staging_dir);

    Ok(())
}

pub(super) fn extract_source_url(source: &InstallSource) -> Option<String> {
    match source {
        InstallSource::GitHubUrl(u) | InstallSource::ZipUrl(u) => Some(u.clone()),
        InstallSource::LocalDir(p) | InstallSource::ZipFile(p) => {
            Some(p.to_string_lossy().to_string())
        }
        InstallSource::ZipBytes(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_github_tree_subpath() {
        let url = "https://github.com/org/repo/tree/main/modules/news";
        assert_eq!(
            extract_github_tree_subpath(url),
            Some("modules/news".to_string())
        );

        let url_no_tree = "https://github.com/org/repo";
        assert_eq!(extract_github_tree_subpath(url_no_tree), None);
    }

    #[test]
    fn test_hoist_github_subpath_if_needed() {
        let temp_dir = std::env::temp_dir().join(format!("test_hoist_{}", uuid::Uuid::new_v4()));
        let sub = temp_dir.join("modules").join("news");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("main.py"), "print('news')").unwrap();

        let source = InstallSource::GitHubUrl(
            "https://github.com/org/repo/tree/main/modules/news".to_string(),
        );
        hoist_github_subpath_if_needed(&source, &temp_dir);

        assert!(temp_dir.join("main.py").is_file());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_validate_https_zip_url_rejects_unsafe_urls() {
        assert!(validate_https_zip_url("http://example.com/a.zip").is_err());
        assert!(validate_https_zip_url("file:///etc/passwd").is_err());
        assert!(validate_https_zip_url("https://user:pass@example.com/a.zip").is_err());
        assert!(validate_https_zip_url("https://example.com\\@evil.com/a.zip").is_err());
        assert!(validate_https_zip_url("https://example.com/a.zip\r\nX-Inject: 1").is_err());
        assert!(validate_https_zip_url("https:///a.zip").is_err());
        assert!(validate_https_zip_url("").is_err());
        assert!(validate_https_zip_url("https://example.com/archive.zip").is_ok());
    }

    #[test]
    fn test_is_forbidden_ip_blocks_non_public_ranges() {
        let blocked = [
            "127.0.0.1",
            "0.0.0.0",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "224.0.0.1",
            "192.0.2.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::127.0.0.1",
            "2002:7f00:0001::",
        ];
        for ip_str in blocked {
            let ip: IpAddr = ip_str.parse().unwrap();
            assert!(is_forbidden_ip(ip), "expected {ip_str} to be forbidden");
        }
        assert!(!is_forbidden_ip("140.82.121.4".parse().unwrap()));
        assert!(!is_forbidden_ip("2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn test_is_safe_github_ident_and_ingest_github_guards() {
        assert!(is_safe_github_ident("giauphan"));
        assert!(is_safe_github_ident("toolcase-gateway"));
        assert!(is_safe_github_ident("release_v1.2.3"));
        assert!(!is_safe_github_ident(""));
        assert!(!is_safe_github_ident("--upload-pack=evil"));
        assert!(!is_safe_github_ident("-bad"));
        assert!(!is_safe_github_ident(".."));
        assert!(!is_safe_github_ident("a..b"));
        assert!(!is_safe_github_ident("bad/repo"));

        let dst = std::env::temp_dir().join(format!("test_gh_guard_{}", uuid::Uuid::new_v4()));
        assert!(ingest_github("https://github.com/-bad/repo", None, &dst).is_err());
        assert!(ingest_github("https://github.com/org/repo", Some("--evil"), &dst).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn test_copy_dir_all_rejects_symlink() {
        let base = std::env::temp_dir().join(format!("test_sym_{}", uuid::Uuid::new_v4()));
        let src = base.join("src");
        let dst = base.join("dst");
        fs::create_dir_all(&src).unwrap();
        let secret = base.join("secret.txt");
        fs::write(&secret, "top-secret").unwrap();
        std::os::unix::fs::symlink(&secret, src.join("leak.txt")).unwrap();

        let err = copy_dir_all(&src, &dst).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_ingest_zip_file_rejects_oversized_archive() {
        let tmp = std::env::temp_dir().join(format!("test_big_zip_{}.zip", uuid::Uuid::new_v4()));
        let dst = std::env::temp_dir().join(format!("test_big_zip_dst_{}", uuid::Uuid::new_v4()));
        let f = fs::File::create(&tmp).unwrap();
        f.set_len(MAX_ARCHIVE_BYTES + 1).unwrap();
        drop(f);

        let err = ingest_zip_file(&tmp, &dst).unwrap_err();
        assert!(err.to_string().contains("exceeds maximum permitted size"));
        let _ = fs::remove_file(&tmp);
        let _ = fs::remove_dir_all(&dst);
    }

    #[test]
    fn test_resolve_github_token_priority_and_host_scoping() {
        let none = resolve_github_token_with(|_| None);
        assert!(none.is_none());

        let blank_skip = resolve_github_token_with(|k| match k {
            "GW_GITHUB_TOKEN" => Some("   ".into()),
            "GITHUB_TOKEN" => Some("ghp_second".into()),
            _ => Some("ghp_third".into()),
        });
        assert_eq!(blank_skip.as_deref(), Some("ghp_second"));

        let first = resolve_github_token_with(|k| match k {
            "GW_GITHUB_TOKEN" => Some("ghp_primary".into()),
            "GITHUB_TOKEN" => Some("ghp_second".into()),
            _ => None,
        });
        assert_eq!(first.as_deref(), Some("ghp_primary"));

        let reject_ctl = resolve_github_token_with(|k| match k {
            "GW_GITHUB_TOKEN" => Some("bad\r\ntoken".into()),
            _ => None,
        });
        assert!(reject_ctl.is_none());

        assert!(is_github_archive_url(
            "https://codeload.github.com/org/repo/zip/refs/heads/main"
        ));
        assert!(is_github_archive_url(
            "https://api.github.com/repos/org/repo/zipball/main"
        ));
        assert!(!is_github_archive_url(
            "https://evil.example.com/archive.zip"
        ));
        assert!(!is_github_archive_url(
            "https://codeload.github.com.evil.com/a.zip"
        ));

        let hdr = github_basic_auth_extraheader("ghp_secret");
        assert!(hdr.starts_with("AUTHORIZATION: basic "));
        assert!(!hdr.contains("ghp_secret"));
    }
}
