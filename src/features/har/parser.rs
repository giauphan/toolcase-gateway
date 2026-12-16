use super::types::{HarExtractError, MuseHarConfig, RestEntry, WsEntry};

pub const MAX_HAR_BYTES: usize = 16 * 1024 * 1024;

fn apply_ws_entry(out: &mut MuseHarConfig, ws: WsEntry) {
    if let Some(v) = ws.ws_url {
        out.ws_url = Some(v);
    }
    if let Some(v) = ws.access_token {
        out.access_token = Some(v);
    }
    if let Some(v) = ws.notary_token {
        out.notary_token = Some(v);
    }
    if let Some(v) = ws.vm_id {
        out.vm_id = Some(v);
    }
}

fn apply_rest_entry(out: &mut MuseHarConfig, rest: RestEntry) {
    out.base_url = Some(rest.base_url);
    if rest.cookie.is_some() {
        out.cookie = rest.cookie;
    }
    if rest.ws_url.is_some() {
        out.ws_url = rest.ws_url;
    }
    if rest.access_token.is_some() {
        out.access_token = rest.access_token;
    }
    if rest.notary_token.is_some() {
        out.notary_token = rest.notary_token;
    }
    if rest.vm_id.is_some() {
        out.vm_id = rest.vm_id;
    }
}

fn sanitize_extracted_config(out: &mut MuseHarConfig) {
    if let Some(v) = &mut out.ws_url {
        *v = sanitize_value(v);
    }
    if let Some(v) = &mut out.base_url {
        *v = sanitize_value(v);
    }
    if let Some(v) = &mut out.access_token {
        *v = sanitize_value(v);
    }
    if let Some(v) = &mut out.notary_token {
        *v = sanitize_value(v);
    }
    if let Some(v) = &mut out.vm_id {
        *v = sanitize_value(v);
    }
    if let Some(v) = &mut out.cookie {
        *v = sanitize_value(v);
    }
}

pub fn extract_muse_config_from_har(bytes: &[u8]) -> Result<MuseHarConfig, HarExtractError> {
    if bytes.len() > MAX_HAR_BYTES {
        return Err(HarExtractError::InvalidJson(
            "HAR exceeds 16 MB limit".to_string(),
        ));
    }
    let value: serde_json::Value = match serde_json::from_slice(bytes) {
        Ok(v) => v,
        Err(e) => {
            if let Ok(text) = std::str::from_utf8(bytes) {
                if let Some(cookie_str) = parse_plain_cookie_text(text) {
                    let mut out = MuseHarConfig {
                        cookie: Some(cookie_str),
                        ..Default::default()
                    };
                    sanitize_extracted_config(&mut out);
                    return Ok(out);
                }
            }
            return Err(HarExtractError::InvalidJson(e.to_string()));
        }
    };
    let entries = value
        .get("log")
        .and_then(|l| l.get("entries"))
        .and_then(|e| e.as_array())
        .ok_or(HarExtractError::NotHar)?;

    let mut out = MuseHarConfig::default();
    for entry in entries {
        let url = match entry
            .get("request")
            .and_then(|r| r.get("url"))
            .and_then(|u| u.as_str())
        {
            Some(u) => u,
            None => continue,
        };
        if let Some(ws) = parse_ws_muse_entry(url) {
            apply_ws_entry(&mut out, ws);
        } else if let Some(rest) = parse_rest_muse_entry(url, entry) {
            apply_rest_entry(&mut out, rest);
        }
    }

    sanitize_extracted_config(&mut out);

    if out.found_fields() == 0 {
        return Err(HarExtractError::NoMuseEntries);
    }
    Ok(out)
}

pub(crate) fn parse_ws_muse_entry(url: &str) -> Option<WsEntry> {
    let (scheme, rest) = split_scheme(url)?;
    if !scheme.eq_ignore_ascii_case("wss") {
        return None;
    }
    let (authority_path, query) = match rest.find('?') {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, ""),
    };
    if !is_allowed_muse_ws_authority(authority_path) {
        return None;
    }
    let params = parse_query(query);
    let ws_url = Some(format!("wss://{authority_path}"));
    Some(WsEntry {
        ws_url,
        access_token: params
            .get("auth_token")
            .or_else(|| params.get("access_token"))
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty()),
        notary_token: params
            .get("notary_token")
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty()),
        vm_id: params
            .get("vm_id")
            .or_else(|| params.get("vmName"))
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty()),
    })
}

pub(crate) fn is_allowed_muse_ws_authority(authority_path: &str) -> bool {
    let authority = authority_path.split('/').next().unwrap_or("");
    if authority.contains('@') {
        return false;
    }
    let host = authority
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host == "metaaivm.com" || host.ends_with(".metaaivm.com")
}

pub(crate) fn is_allowed_muse_ws_url(url: &str) -> bool {
    let Some((scheme, rest)) = split_scheme(url) else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("wss") {
        return false;
    }
    let authority_path = rest.split('?').next().unwrap_or(rest);
    is_allowed_muse_ws_authority(authority_path)
}

fn extract_falco_post_fallback(
    request: Option<&serde_json::Value>,
) -> (Option<String>, Option<String>, Option<String>) {
    let Some(post_text) = request
        .and_then(|r| r.get("postData"))
        .and_then(|p| p.get("text"))
        .and_then(|t| t.as_str())
    else {
        return (None, None, None);
    };
    let Ok(payload_json) = serde_json::from_str::<serde_json::Value>(post_text) else {
        return (None, None, None);
    };
    let claim_token = payload_json
        .get("user")
        .and_then(|u| u.get("claims"))
        .and_then(|c| c.as_array())
        .and_then(|claims| {
            claims.iter().find_map(|item| {
                item.as_str()
                    .and_then(|s| s.strip_prefix("at."))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
        });
    let mut found_vm_id: Option<String> = None;
    let mut found_ws_url: Option<String> = None;
    if let Some(events) = payload_json.get("events").and_then(|e| e.as_array()) {
        for ev in events {
            let Some(inner_str) = ev.get("payload").and_then(|p| p.as_str()) else {
                continue;
            };
            let Ok(inner) = serde_json::from_str::<serde_json::Value>(inner_str) else {
                continue;
            };
            if let Some(vm) = inner
                .get("vm_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty() && *v != "." && *v != "vm-438")
            {
                found_vm_id = Some(vm.to_string());
            }
            if let Some(host) = inner
                .get("vm_hostname")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|h| !h.is_empty())
            {
                let candidate = format!("wss://{host}/");
                if is_allowed_muse_ws_url(&candidate) {
                    found_ws_url = Some(candidate);
                }
            }
        }
    }
    (claim_token, found_vm_id, found_ws_url)
}

pub(crate) fn parse_rest_muse_entry(url: &str, entry: &serde_json::Value) -> Option<RestEntry> {
    let (scheme, rest) = split_scheme(url)?;
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority_path = rest.split(['?', '#']).next().unwrap_or(rest);
    let authority = authority_path.split('/').next().unwrap_or("");
    if authority.contains('@') {
        return None;
    }
    let (host_raw, port_opt) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    let host = host_raw.to_ascii_lowercase();
    let is_muse = host == "muse.ai" || host.ends_with(".muse.ai");
    if !is_muse {
        return None;
    }
    let request = entry.get("request");
    let cookie = request
        .and_then(|r| r.get("headers"))
        .and_then(|h| h.as_array())
        .and_then(|headers| {
            headers
                .iter()
                .find(|h| {
                    h.get("name")
                        .and_then(|n| n.as_str())
                        .is_some_and(|name| name.eq_ignore_ascii_case("cookie"))
                })
                .and_then(|h| h.get("value").and_then(|v| v.as_str()))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| request.and_then(extract_har_cookie_array));
    let response_content = entry.get("response").and_then(|r| r.get("content"));
    let response_body = response_content
        .and_then(|c| c.get("text"))
        .and_then(|t| t.as_str())
        .and_then(|raw| {
            let is_base64 = response_content
                .and_then(|c| c.get("encoding"))
                .and_then(|e| e.as_str())
                .is_some_and(|enc| enc.eq_ignore_ascii_case("base64"));
            if is_base64 {
                use base64::Engine as _;
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(raw.trim())
                    .ok()?;
                serde_json::from_slice::<serde_json::Value>(&decoded).ok()
            } else {
                serde_json::from_str::<serde_json::Value>(raw).ok()
            }
        });
    let response_string = |key: &str| {
        response_body
            .as_ref()
            .and_then(|body| body.get(key))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let selected_vm = response_body
        .as_ref()
        .and_then(|body| body.get("vms"))
        .and_then(|value| value.as_array())
        .and_then(|vms| {
            vms.iter()
                .find(|vm| vm.get("is_preferred").and_then(|value| value.as_bool()) == Some(true))
                .or_else(|| vms.iter().find(|vm| vm.get("endpoint_url").is_some()))
                .or_else(|| vms.first())
        });
    let selected_vm_string = |key: &str| {
        selected_vm
            .and_then(|vm| vm.get(key))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let (falco_token, falco_vm_id, falco_ws_url) = if authority_path.ends_with("/api/falco") {
        extract_falco_post_fallback(request)
    } else {
        (None, None, None)
    };
    let ws_url = response_string("endpoint_url")
        .or_else(|| selected_vm_string("endpoint_url"))
        .filter(|value| is_allowed_muse_ws_url(value))
        .or(falco_ws_url);
    let access_token = response_string("access_token")
        .or_else(|| response_string("auth_token"))
        .or_else(|| response_string("token"))
        .or(falco_token);
    let notary_token = response_string("notary_token");
    let vm_id = response_string("vm_id")
        .or_else(|| selected_vm_string("vm_id"))
        .or_else(|| selected_vm_string("id"))
        .or(falco_vm_id);
    let base_url = match port_opt {
        Some(p) if !p.is_empty() && p != "443" => format!("https://{host}:{p}"),
        _ => format!("https://{host}"),
    };
    Some(RestEntry {
        base_url,
        cookie,
        ws_url,
        access_token,
        notary_token,
        vm_id,
    })
}

pub(crate) fn extract_har_cookie_array(request: &serde_json::Value) -> Option<String> {
    let cookies = request.get("cookies")?.as_array()?;
    let pairs: Vec<String> = cookies
        .iter()
        .filter_map(|cookie| {
            let name = cookie.get("name")?.as_str()?.trim();
            let value = cookie.get("value")?.as_str()?.trim();
            if name.is_empty() || value.is_empty() {
                None
            } else {
                Some(format!("{name}={value}"))
            }
        })
        .collect();
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

pub(crate) fn split_scheme(url: &str) -> Option<(&str, &str)> {
    url.split_once("://")
}

pub(crate) fn parse_query(query: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    for pair in query.split('&') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.find('=') {
            Some(i) => (&pair[..i], &pair[i + 1..]),
            None => (pair, ""),
        };
        // last occurrence wins, matching "freshest" semantics
        out.insert(percent_decode(k), percent_decode(v));
    }
    out
}

pub(crate) fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn sanitize_value(s: &str) -> String {
    // Env-file injection prevention: remove ASCII control characters.
    s.chars().filter(|c| !c.is_ascii_control()).collect()
}

pub(crate) fn parse_plain_cookie_text(text: &str) -> Option<String> {
    let mut pairs = Vec::new();
    if text.contains('\t') {
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let parts: Vec<&str> = trimmed.split('\t').collect();
            if parts.len() >= 7 {
                let name = parts[5].trim();
                let val = parts[6].trim();
                if !name.is_empty() && !val.is_empty() {
                    pairs.push(format!("{name}={val}"));
                }
            }
        }
    } else {
        let clean = text.trim();
        let clean = match clean.get(..7) {
            Some(prefix) if prefix.eq_ignore_ascii_case("cookie:") => clean[7..].trim(),
            _ => clean,
        };
        for part in clean.split(';') {
            let part = part.trim();
            if let Some((k, v)) = part.split_once('=') {
                let k = k.trim();
                let v = v.trim();
                if !k.is_empty() && !v.is_empty() {
                    pairs.push(format!("{k}={v}"));
                }
            }
        }
    }
    if pairs.is_empty() {
        None
    } else {
        Some(pairs.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::parse_plain_cookie_text;

    #[test]
    fn cookie_prefix_check_handles_utf8_boundaries_safely() {
        assert_eq!(
            parse_plain_cookie_text("aaaaaaé=x"),
            Some("aaaaaaé=x".to_string())
        );
        assert_eq!(
            parse_plain_cookie_text("cookie: sid=abc; theme=dark"),
            Some("sid=abc; theme=dark".to_string())
        );
    }
}
