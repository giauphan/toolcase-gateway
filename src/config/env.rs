//! Environment variable parsing and file path resolution helpers.

use std::env;
use std::path::PathBuf;

pub fn env_or(key: &str, fallback: &str) -> String {
    env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| fallback.into())
}

pub fn parse_jev_api_keys(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn parse_openrouter_api_keys(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn parse_fallback_models(val: &serde_json::Value) -> Vec<String> {
    match val {
        serde_json::Value::Array(arr) => arr
            .iter()
            .filter_map(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        serde_json::Value::String(s) => s
            .split(&[',', '\n', '\r'][..])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

pub fn parse_jev_accounts(value: &str) -> Vec<crate::providers::jev::accounts::JevAccount> {
    let keys = parse_jev_api_keys(value);
    crate::providers::jev::accounts::JevAccountPool::new(&keys).accounts()
}

pub fn env_or_duration_ms(key: &str, fallback: u64) -> u64 {
    env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(fallback)
}

/// Runtime profile selected from `--mode` or `GATEWAY_ENV`/`GW_ENV`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeMode {
    Development,
    Production,
}

impl Default for RuntimeMode {
    fn default() -> Self {
        if cfg!(debug_assertions) {
            Self::Development
        } else {
            Self::Production
        }
    }
}

impl RuntimeMode {
    pub fn from_value(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" => Ok(Self::default()),
            "dev" | "development" | "local" => Ok(Self::Development),
            "prod" | "production" | "release" => Ok(Self::Production),
            other => Err(format!(
                "invalid runtime mode '{other}': expected development or production"
            )),
        }
    }

    /// Resolve precedence: `--mode` > `GATEWAY_ENV` > `GW_ENV` > build profile.
    pub fn resolve(args: &[String]) -> Result<Self, String> {
        if let Some(position) = args.iter().position(|arg| arg == "--mode") {
            let value = args
                .get(position + 1)
                .ok_or_else(|| "--mode requires a value (development|production)".to_string())?;
            return Self::from_value(value);
        }
        if let Some(value) = args.iter().find_map(|arg| arg.strip_prefix("--mode=")) {
            return Self::from_value(value);
        }
        for key in ["GATEWAY_ENV", "GW_ENV"] {
            if let Ok(value) = env::var(key) {
                if !value.trim().is_empty() {
                    return Self::from_value(&value);
                }
            }
        }
        Ok(Self::default())
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Development => "development",
            Self::Production => "production",
        }
    }

    pub fn is_production(self) -> bool {
        matches!(self, Self::Production)
    }

    /// Publish the canonical mode so child modules (e.g. daily-news) inherit it.
    pub fn apply(self) {
        env::set_var("GATEWAY_ENV", self.as_str());
        env::set_var("GW_ENV", self.as_str());
    }
}

/// Enforce the production credential policy.
///
/// Production must not persist plaintext credentials, so startup fails closed
/// when no master key is configured. Legacy plaintext rows are re-encrypted by
/// the storage adapter once a key is available.
pub fn enforce_production_secret_policy(
    mode: RuntimeMode,
    encryption_key: &str,
) -> Result<(), String> {
    if mode.is_production() && encryption_key.trim().is_empty() {
        return Err(
            "production mode requires GW_ENCRYPTION_KEY; generate one with \
             `openssl rand -hex 32` and store it only in the environment"
                .to_string(),
        );
    }
    Ok(())
}

pub fn resolve_env_file() -> PathBuf {
    if let Ok(configured) = env::var("GW_ENV_FILE") {
        let trimmed = configured.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            return if p.is_absolute() {
                p
            } else {
                env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(p)
            };
        }
    }

    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let local_env = cwd.join(".env");
    if local_env.is_file() {
        return local_env;
    }

    let state_dir = crate::gateway::installer::get_state_dir();
    if let Some(parent) = state_dir.parent() {
        let parent_env = parent.join(".env");
        if parent_env.is_file() {
            return parent_env;
        }
    }

    local_env
}

pub fn absolute_env_file(configured: PathBuf, current_dir: PathBuf) -> PathBuf {
    if configured.is_absolute() {
        configured
    } else {
        current_dir.join(configured)
    }
}

pub fn resolve_config_file() -> PathBuf {
    if let Ok(configured) = env::var("GW_CONFIG_FILE") {
        let trimmed = configured.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            return if p.is_absolute() {
                p
            } else {
                env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(p)
            };
        }
    }

    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let local_cfg = cwd.join("gateway_config.json");
    if local_cfg.is_file() {
        return local_cfg;
    }

    let state_dir = crate::gateway::installer::get_state_dir();
    if let Some(parent) = state_dir.parent() {
        let parent_cfg = parent.join("gateway_config.json");
        if parent_cfg.is_file() {
            return parent_cfg;
        }
    }
    let state_cfg = state_dir.join("gateway_config.json");
    if state_cfg.is_file() {
        return state_cfg;
    }

    local_cfg
}

pub fn absolute_config_file(configured: PathBuf, current_dir: PathBuf) -> PathBuf {
    if configured.is_absolute() {
        configured
    } else {
        current_dir.join(configured)
    }
}

fn unescape_double_quoted(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn parse_resilient_env_line(raw_line: &str) -> Option<(String, String)> {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let body = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
    let (raw_key, raw_val) = body.split_once('=')?;
    let key = raw_key.trim();
    if key.is_empty()
        || key.as_bytes()[0].is_ascii_digit()
        || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return None;
    }
    let val_trimmed = raw_val.trim();
    let value = if val_trimmed.len() >= 2
        && val_trimmed.starts_with('"')
        && val_trimmed.ends_with('"')
    {
        unescape_double_quoted(&val_trimmed[1..val_trimmed.len() - 1])
    } else if val_trimmed.len() >= 2 && val_trimmed.starts_with('\'') && val_trimmed.ends_with('\'')
    {
        val_trimmed[1..val_trimmed.len() - 1].to_string()
    } else {
        val_trimmed.to_string()
    };
    Some((key.to_string(), value))
}

/// Loads `.env` via `dotenvy` first, falling back to a resilient line-by-line parser when
/// a single malformed/unquoted line (such as an unquoted cookie containing `;`) would otherwise
/// cause `dotenvy` to abort and drop all remaining environment variables.
///
/// Returns `Ok(true)` when loaded cleanly via `dotenvy`, `Ok(false)` when loaded via resilient
/// fallback, and `Err` only when the file cannot be read.
pub fn load_env_file_resilient(path: &std::path::Path) -> std::io::Result<bool> {
    if !path.is_file() {
        return Ok(true);
    }
    if dotenvy::from_path(path).is_ok() {
        return Ok(true);
    }
    let content = std::fs::read_to_string(path)?;
    for line in content.lines() {
        if let Some((key, value)) = parse_resilient_env_line(line) {
            if env::var_os(&key).is_none() {
                env::set_var(&key, &value);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::RuntimeMode;

    #[test]
    fn parses_mode_aliases_and_rejects_unknown() {
        assert_eq!(
            RuntimeMode::from_value("dev").expect("dev alias"),
            RuntimeMode::Development
        );
        assert_eq!(
            RuntimeMode::from_value("PRODUCTION").expect("production alias"),
            RuntimeMode::Production
        );
        assert_eq!(
            RuntimeMode::from_value("release").expect("release alias"),
            RuntimeMode::Production
        );
        assert_eq!(
            RuntimeMode::from_value("").expect("empty uses build default"),
            RuntimeMode::default()
        );
        assert!(RuntimeMode::from_value("staging").is_err());
    }

    #[test]
    fn cli_mode_overrides_build_default() {
        let args = vec![
            "toolcase-gateway".to_string(),
            "--mode".to_string(),
            "production".to_string(),
        ];
        assert_eq!(
            RuntimeMode::resolve(&args).expect("--mode value"),
            RuntimeMode::Production
        );

        let args = vec![
            "toolcase-gateway".to_string(),
            "--mode=development".to_string(),
        ];
        assert_eq!(
            RuntimeMode::resolve(&args).expect("--mode=value"),
            RuntimeMode::Development
        );
    }

    #[test]
    fn cli_mode_requires_value() {
        let args = vec!["toolcase-gateway".to_string(), "--mode".to_string()];
        assert!(RuntimeMode::resolve(&args).is_err());
    }

    #[test]
    fn production_fails_closed_without_encryption_key() {
        use super::enforce_production_secret_policy;

        assert!(
            enforce_production_secret_policy(RuntimeMode::Development, "").is_ok(),
            "development may run without a master key"
        );
        assert!(
            enforce_production_secret_policy(RuntimeMode::Production, "").is_err(),
            "production must fail closed without a master key"
        );
        assert!(
            enforce_production_secret_policy(RuntimeMode::Production, "   ").is_err(),
            "blank keys must not satisfy the production policy"
        );
        assert!(
            enforce_production_secret_policy(RuntimeMode::Production, "deadbeef").is_ok(),
            "production accepts a configured master key"
        );
    }

    #[test]
    fn resilient_env_loader_recovers_valid_keys_despite_unquoted_cookie_semicolons() {
        use super::{load_env_file_resilient, parse_resilient_env_line};

        let parsed_cookie =
            parse_resilient_env_line("GW_MUSEAI_COOKIE=datr=abc; hatch_sess=xyz 123")
                .expect("unquoted cookie line must still parse");
        assert_eq!(parsed_cookie.0, "GW_MUSEAI_COOKIE");
        assert_eq!(parsed_cookie.1, "datr=abc; hatch_sess=xyz 123");

        let parsed_quoted = parse_resilient_env_line(
            "GW_MUSEAI_STATIC_PROXY_URL=\"http://static_ip~~unmetered~rr:pw@127.0.0.1:3128\"",
        )
        .expect("quoted static proxy line");
        assert_eq!(parsed_quoted.0, "GW_MUSEAI_STATIC_PROXY_URL");
        assert_eq!(
            parsed_quoted.1,
            "http://static_ip~~unmetered~rr:pw@127.0.0.1:3128"
        );

        let parsed_escaped =
            parse_resilient_env_line(r#"GW_ESCAPED="a\\\"b\\c\nd""#).expect("single-pass unescape");
        assert_eq!(parsed_escaped.1, "a\\\"b\\c\nd");

        let dir = std::env::temp_dir().join(format!(
            "toolcase_resilient_env_test_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let env_path = dir.join(".env");
        let key_name = format!("GW_TEST_RESILIENT_STATIC_{}", uuid::Uuid::new_v4().simple());
        std::fs::write(
            &env_path,
            format!("GW_MUSEAI_COOKIE=a=1; b=2 c=3\n{key_name}=\"http://127.0.0.1:3128\"\n"),
        )
        .expect("write test .env");

        let used_dotenvy = load_env_file_resilient(&env_path).expect("resilient load succeeds");
        assert!(
            !used_dotenvy,
            "unquoted semicolon line triggers fallback parser"
        );
        assert_eq!(
            std::env::var(&key_name).ok().as_deref(),
            Some("http://127.0.0.1:3128")
        );

        std::env::remove_var(&key_name);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
