use std::fs;
use std::io;
use std::path::Path;

fn parse_env_line_key(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let after_export = match trimmed.strip_prefix("export") {
        Some(rest) if rest.starts_with(char::is_whitespace) => rest.trim_start(),
        _ => trimmed,
    };
    let (key, _) = after_export.split_once('=')?;
    let clean = key.trim();
    (!clean.is_empty()).then_some(clean)
}

fn format_env_assignment(key: &str, raw_value: &str) -> String {
    let sanitized: String = raw_value
        .chars()
        .filter(|c| !c.is_ascii_control())
        .collect();
    let needs_quotes = sanitized
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '#' | ';' | '\\'));
    if needs_quotes {
        format!(
            "{key}=\"{}\"",
            sanitized.replace('\\', "\\\\").replace('"', "\\\"")
        )
    } else {
        format!("{key}={sanitized}")
    }
}

pub fn persist_muse_env(path: &Path, fields: &[(&str, &str)]) -> io::Result<()> {
    persist_muse_env_with_removed(path, fields, &[])
}

pub fn persist_muse_env_with_removed(
    path: &Path,
    fields: &[(&str, &str)],
    removed_keys: &[&str],
) -> io::Result<()> {
    const MANAGED: [&str; 6] = [
        "GW_MUSEAI_WS_URL",
        "GW_MUSEAI_BASE_URL",
        "GW_MUSEAI_ACCESS_TOKEN",
        "GW_MUSEAI_NOTARY_TOKEN",
        "GW_MUSEAI_VM_ID",
        "GW_MUSEAI_COOKIE",
    ];

    let managed: std::collections::HashMap<&str, &str> = fields
        .iter()
        .filter(|(k, v)| MANAGED.contains(k) && !v.is_empty())
        .map(|(k, v)| (*k, *v))
        .collect();

    if managed.is_empty() && removed_keys.is_empty() {
        return Ok(());
    }

    let lines: Vec<String> = if path.exists() {
        fs::read_to_string(path)?
            .lines()
            .map(ToString::to_string)
            .collect()
    } else {
        vec![]
    };

    let mut kept_in_place: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut kept: Vec<String> = Vec::with_capacity(lines.len());
    for line in lines {
        if let Some(bare) = parse_env_line_key(&line).filter(|k| MANAGED.contains(k)) {
            if removed_keys.contains(&bare) {
                continue;
            }
            if !managed.contains_key(bare) {
                kept_in_place.insert(bare.to_string());
                kept.push(line);
            }
        } else {
            kept.push(line);
        }
    }
    let mut lines = kept;

    for (key, value) in &managed {
        if kept_in_place.contains(*key) {
            continue;
        }
        lines.push(format_env_assignment(key, value));
    }

    let mut content = lines.join("\n");
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    if content.is_empty() && !path.exists() {
        return Ok(());
    }

    crate::storage::write_atomic_0600(path, content.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::{format_env_assignment, parse_env_line_key};

    #[test]
    fn parses_export_and_spaced_env_keys_and_quotes_dotenv_special_chars() {
        assert_eq!(
            parse_env_line_key("  export   GW_MUSEAI_COOKIE = \"abc\""),
            Some("GW_MUSEAI_COOKIE")
        );
        assert_eq!(parse_env_line_key("# GW_MUSEAI_COOKIE=abc"), None);
        assert_eq!(
            format_env_assignment("GW_MUSEAI_ACCESS_TOKEN", "tok#hash'quote"),
            "GW_MUSEAI_ACCESS_TOKEN=\"tok#hash'quote\""
        );
    }
}
