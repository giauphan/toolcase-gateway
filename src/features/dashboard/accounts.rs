use super::overview::mask_key;
use crate::config::ConfigStore;
use crate::http::write_error;
use std::fs;
use std::io::{self, Write};
use std::net::TcpStream;
use std::path::Path;

#[derive(serde::Deserialize)]
struct AddAccountsPayload {
    provider: Option<String>,
    label: Option<String>,
    api_keys: Option<serde_json::Value>,
    keys: Option<serde_json::Value>,
    accounts: Option<serde_json::Value>,
}

fn parse_string_entries(
    s: &str,
    default_label: Option<&str>,
    is_cookie: bool,
) -> Vec<(String, Option<String>)> {
    let delimiters: &[char] = if is_cookie {
        &['\n', '\r']
    } else {
        &['\n', '\r', ',']
    };
    s.split(delimiters)
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            if let Some((lbl, val)) = line.split_once(':') {
                let lbl = lbl.trim();
                let val = val.trim();
                if !lbl.is_empty() && !val.is_empty() && !lbl.contains('=') && !lbl.contains(';') {
                    return (val.to_string(), Some(lbl.to_string()));
                }
            }
            if !is_cookie {
                if let Some((lbl, key)) = line.split_once('=') {
                    let lbl = lbl.trim();
                    let key = key.trim();
                    if !lbl.is_empty() && !key.is_empty() && key.starts_with("sk-") {
                        return (key.to_string(), Some(lbl.to_string()));
                    }
                }
            }
            (line.to_string(), default_label.map(str::to_string))
        })
        .collect()
}

fn extract_entry_from_value(
    val: &serde_json::Value,
    default_label: Option<&str>,
    is_cookie: bool,
) -> Vec<(String, Option<String>)> {
    match val {
        serde_json::Value::Array(arr) => arr
            .iter()
            .flat_map(|item| extract_entry_from_value(item, default_label, is_cookie))
            .collect(),
        serde_json::Value::Object(map) => {
            let key = map
                .get("api_key")
                .or_else(|| map.get("key"))
                .or_else(|| map.get("cookie"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let label = map
                .get("label")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| default_label.map(str::to_string));
            if let Some(k) = key {
                vec![(k.to_string(), label)]
            } else {
                Vec::new()
            }
        }
        serde_json::Value::String(s) => parse_string_entries(s, default_label, is_cookie),
        _ => Vec::new(),
    }
}

fn extract_account_entries(
    payload: &AddAccountsPayload,
    is_cookie: bool,
) -> Vec<(String, Option<String>)> {
    let mut entries = Vec::new();
    let default_label = payload
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(ref val) = payload.accounts {
        entries.extend(extract_entry_from_value(val, default_label, is_cookie));
    }
    if let Some(ref val) = payload.api_keys {
        entries.extend(extract_entry_from_value(val, default_label, is_cookie));
    }
    if let Some(ref val) = payload.keys {
        entries.extend(extract_entry_from_value(val, default_label, is_cookie));
    }

    if let Some(dl) = default_label {
        let count = entries
            .iter()
            .filter(|(_, l)| l.as_deref() == Some(dl))
            .count();
        if count > 1 {
            let mut sub_idx = 1;
            for (_, l) in &mut entries {
                if l.as_deref() == Some(dl) {
                    *l = Some(format!("{dl}-{sub_idx}"));
                    sub_idx += 1;
                }
            }
        }
    }

    entries
}

pub fn handle_save_provider_settings(
    client: &mut TcpStream,
    body: &[u8],
    store: &ConfigStore,
) -> io::Result<()> {
    let payload: AddAccountsPayload = match serde_json::from_slice(body) {
        Ok(p) => p,
        Err(err) => {
            return write_error(client, 400, "Bad Request", &format!("Invalid JSON: {err}"));
        }
    };

    let provider = payload
        .provider
        .as_deref()
        .unwrap_or("jev")
        .trim()
        .to_ascii_lowercase();

    let is_direct_jev = provider == "jev" || provider == "jev-ai";
    let is_openrouter_key = matches!(
        provider.as_str(),
        "openrouter-key" | "openrouter_key" | "openrouter/key" | "openroute-key" | "openroute/key"
    );
    let is_openrouter_cookie = matches!(
        provider.as_str(),
        "openrouter-cookie"
            | "openrouter_cookie"
            | "openrouter/cookie"
            | "openroute-cookie"
            | "openroute/cookie"
            | "jev-browser"
    );
    let is_openrouter_general = matches!(
        provider.as_str(),
        "openrouter" | "openroute" | "openroute/jev" | "openrouter/jev"
    );
    let is_muse = matches!(provider.as_str(), "muse" | "museai" | "muse-ai");

    if !is_direct_jev
        && !is_openrouter_key
        && !is_openrouter_cookie
        && !is_openrouter_general
        && !is_muse
    {
        return write_error(
            client,
            400,
            "Bad Request",
            &format!("Unsupported provider '{provider}'. Supported providers: 'jev', 'openrouter-key', 'openrouter-cookie', 'openrouter', 'muse'"),
        );
    }

    if is_muse {
        return super::muse_accounts::handle_upsert_muse_accounts(client, body, store);
    }

    let entries = extract_account_entries(&payload, is_openrouter_cookie);

    if entries.is_empty() {
        return write_error(
            client,
            400,
            "Bad Request",
            "No valid non-empty API keys provided",
        );
    }

    if is_openrouter_key || is_openrouter_cookie || is_openrouter_general {
        let force_type = if is_openrouter_key {
            Some(true)
        } else if is_openrouter_cookie {
            Some(false)
        } else {
            None
        };
        let added_count = store.add_jev_openrouter_typed_accounts(&entries, force_type);
        let persist_err = store.save_to_persistent_file().err().map(|e| e.to_string());
        if let Some(ref err) = persist_err {
            eprintln!("warning: failed to persist OpenRouter accounts: {err}");
        }

        let accounts: Vec<serde_json::Value> = store
            .jev_pool()
            .openrouter_accounts()
            .iter()
            .map(|acc| {
                serde_json::json!({
                    "label": acc.label,
                    "masked_key": mask_key(if !acc.api_key.is_empty() { &acc.api_key } else { &acc.cookie }),
                    "masked_cookie": mask_key(&acc.cookie),
                    "masked_api_key": mask_key(&acc.api_key),
                })
            })
            .collect();

        let mut resp = serde_json::json!({
            "ok": true,
            "provider": "openrouter/jev",
            "added_count": added_count,
            "total_accounts": accounts.len(),
            "accounts": accounts,
            "persisted": persist_err.is_none(),
        });
        if let Some(err) = persist_err {
            resp["warning"] = serde_json::json!(format!(
                "Accounts added in memory, but persistence failed: {err}"
            ));
        }

        let resp_bytes = serde_json::to_vec(&resp).unwrap_or_default();
        write!(
            client,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            resp_bytes.len()
        )?;
        client.write_all(&resp_bytes)?;
        return client.flush();
    }

    let added_count = store.add_jev_accounts(&entries);
    let persist_err = store.save_to_persistent_file().err().map(|e| e.to_string());
    if let Some(ref err) = persist_err {
        eprintln!("warning: failed to persist JEV accounts: {err}");
    }

    let accounts: Vec<serde_json::Value> = store
        .jev_pool()
        .accounts()
        .iter()
        .map(|acc| {
            serde_json::json!({
                "label": acc.label,
                "masked_key": mask_key(&acc.api_key),
            })
        })
        .collect();

    let mut resp = serde_json::json!({
        "ok": true,
        "provider": "jev",
        "added_count": added_count,
        "total_accounts": accounts.len(),
        "accounts": accounts,
        "persisted": persist_err.is_none(),
    });
    if let Some(err) = persist_err {
        resp["warning"] = serde_json::json!(format!(
            "Accounts added in memory, but persistence failed: {err}"
        ));
    }

    let resp_bytes = serde_json::to_vec(&resp).unwrap_or_default();
    write!(
        client,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp_bytes.len()
    )?;
    client.write_all(&resp_bytes)?;
    client.flush()
}

fn parse_jev_api_keys_env_line(line: &str) -> Option<bool> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') {
        return None;
    }
    let (had_export, after_export) = match trimmed.strip_prefix("export") {
        Some(rest) if rest.starts_with(char::is_whitespace) => (true, rest.trim_start()),
        _ => (false, trimmed),
    };
    after_export
        .split_once('=')
        .is_some_and(|(k, _)| k.trim() == "GW_JEV_API_KEYS")
        .then_some(had_export)
}

pub fn persist_jev_keys(path: &Path, keys: &[String]) -> io::Result<()> {
    let clean_keys: Vec<String> = keys
        .iter()
        .map(|k| {
            k.chars()
                .filter(|c| !c.is_ascii_control())
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|k| !k.is_empty())
        .collect();
    if clean_keys.is_empty() {
        return Ok(());
    }

    let joined_keys = clean_keys
        .join(",")
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let new_line = format!("GW_JEV_API_KEYS=\"{joined_keys}\"");

    let lines: Vec<String> = if path.exists() {
        fs::read_to_string(path)?
            .lines()
            .map(ToString::to_string)
            .collect()
    } else {
        Vec::new()
    };

    let mut replaced = false;
    let mut updated_lines = Vec::with_capacity(lines.len() + 1);

    for line in lines {
        if let Some(had_export) = parse_jev_api_keys_env_line(&line) {
            if !replaced {
                if had_export {
                    updated_lines.push(format!("export {new_line}"));
                } else {
                    updated_lines.push(new_line.clone());
                }
                replaced = true;
            }
        } else {
            updated_lines.push(line);
        }
    }

    if !replaced {
        updated_lines.push(new_line);
    }

    let mut content = updated_lines.join("\n");
    if !content.ends_with('\n') {
        content.push('\n');
    }

    crate::storage::write_atomic_0600(path, content.as_bytes())
}
