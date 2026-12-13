//! Rich Configuration Schemas and Schema Backfill Resolution for System Catalog Modules.

use serde_json::{json, Value};
use std::path::Path;

fn schema_field(
    key: &str,
    label: &str,
    field_type: &str,
    placeholder: Option<&str>,
    default_val: Option<Value>,
    desc: &str,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("key".to_string(), json!(key));
    obj.insert("label".to_string(), json!(label));
    obj.insert("type".to_string(), json!(field_type));
    if let Some(ph) = placeholder {
        obj.insert("placeholder".to_string(), json!(ph));
    }
    if let Some(def) = default_val {
        obj.insert("default".to_string(), def);
    }
    obj.insert("description".to_string(), json!(desc));
    Value::Object(obj)
}

fn secret_schema_field(key: &str, label: &str, placeholder: &str, desc: &str) -> Value {
    json!({
        "key": key,
        "label": label,
        "type": "password",
        "secret": true,
        "placeholder": placeholder,
        "description": desc,
    })
}

/// Returns the rich UI `config_schema` for standalone `muse-ai` matching `modules/muse-ai/module.json`.
pub fn muse_ai_config_schema() -> Value {
    json!({
        "title": "Muse AI Standalone Module Configuration",
        "module_id": "muse-ai",
        "namespace": "/custom/muse-ai",
        "har_endpoint": "/custom/muse-ai/har/import",
        "har_hint": "Drop muse.ai.har here or select file (.har, .json) to auto-extract session cookies, WebSocket auth/notary tokens, and VM ID into the multi-account pool",
        "fields": [
            schema_field(
                "base_url",
                "Muse Base URL",
                "text",
                Some("https://muse.ai"),
                Some(json!("https://muse.ai")),
                "Upstream Muse AI web origin",
            ),
            secret_schema_field(
                "cookie",
                "Default Session Cookie",
                "hatch_sess=...",
                "Primary Muse AI browser session cookie (or use HAR import / /accounts API for multi-account pooling)",
            ),
            secret_schema_field(
                "proxy_url",
                "Upstream HTTP/HTTPS Proxy URL",
                "http://user:pass@127.0.0.1:3128",
                "Optional HTTP CONNECT proxy for both REST bootstrap/cleanup and Noise XX WebSockets",
            ),
            schema_field(
                "max_concurrent_per_account",
                "Max Concurrent Requests / Account",
                "number",
                None,
                Some(json!(2)),
                "Per-account lease concurrency cap",
            ),
            schema_field(
                "account_cooldown_secs",
                "Account Cooldown (seconds)",
                "number",
                None,
                Some(json!(120)),
                "Cooldown duration applied only on auth/quota/proxy-auth errors",
            ),
            schema_field(
                "round_robin_enabled",
                "Enable Multi-Account Round-Robin",
                "boolean",
                None,
                Some(json!(true)),
                "Rotate across healthy pooled accounts",
            ),
            schema_field(
                "rotation_strategy",
                "Pool Rotation Strategy",
                "text",
                Some("least_loaded_round_robin | round_robin"),
                Some(json!("least_loaded_round_robin")),
                "Account selection policy across idle slots",
            ),
            schema_field(
                "auto_cleanup_threads",
                "Auto-Cleanup Remote & Local Threads",
                "boolean",
                None,
                Some(json!(true)),
                "Automatically purge expired CVM sessions, image_jobs, video_jobs, and multi-scene clips",
            ),
            schema_field(
                "thread_retention_secs",
                "Thread & Media Retention TTL (seconds)",
                "number",
                None,
                Some(json!(7200)),
                "Retention window in seconds (0 = ephemeral immediate CVM thread deletion)",
            ),
            schema_field(
                "approval_mode",
                "Scoped Sentinel Approval Mode",
                "text",
                Some("off | observe | on"),
                Some(json!("off")),
                "Automatic scoped approval mode for Muse Sentinel prompts",
            ),
        ]
    })
}

/// Returns the rich UI `config_schema` for `proxy-guard` matching `modules/proxy-guard/module.json`.
pub fn proxy_guard_config_schema() -> Value {
    json!({
        "title": "Proxy Guard & Traffic Optimizer Config",
        "module_id": "proxy-guard",
        "namespace": "/custom/proxy-guard",
        "fields": [
            schema_field(
                "upstream_proxy_pool",
                "Upstream Proxy Pool (1 IP or Multi-Proxy, 1 per line)",
                "textarea",
                Some("1.2.3.4\nhttp://username:password@host:port\nsocks5://username:password@host:port"),
                None,
                "Enter 1 or more upstream proxies (1 per line, e.g. 1.2.3.4, host:port, or http://username:password@host:port). Single IP works seamlessly with Round-Robin; duplicates are automatically deduplicated.",
            ),
            schema_field(
                "default_country",
                "Country Acronym (2-Letter ISO or -cc-XX)",
                "text",
                Some("VN, US, or -cc-vn"),
                Some(json!("VN")),
                "2-letter country acronym (e.g. VN, US) or -cc-vn to automatically append -cc-<country> to proxy usernames.",
            ),
            schema_field(
                "append_cc_to_username",
                "Append -cc-<country> to Username",
                "boolean",
                None,
                Some(json!(true)),
                "When enabled (or when Country Acronym starts with -cc-), appends -cc-<country> directly to each proxy username.",
            ),
            schema_field(
                "rotation_strategy",
                "Proxy Rotation Strategy",
                "text",
                Some("round_robin, sticky_session, lowest_failures, random"),
                Some(json!("round_robin")),
                "Load balancing algorithm: round_robin, sticky_session, lowest_failures, or random",
            ),
            schema_field(
                "upstream_proxy_url",
                "Single Upstream Proxy IP / URL",
                "text",
                Some("1.2.3.4 or http://user:pass@pr.oxylabs.io:7777"),
                None,
                "Single upstream proxy IP or URL (supports Round-Robin reuse and session rotation)",
            ),
            schema_field(
                "proxy_listener_port",
                "Local Intercepting Proxy Port",
                "number",
                None,
                Some(json!(3128)),
                "Local port to listen for incoming client HTTP/CONNECT traffic (0 to disable local proxy server)",
            ),
            schema_field(
                "block_analytics",
                "Block Analytics (GA, GTM, Pixel, Hotjar)",
                "boolean",
                None,
                Some(json!(true)),
                "Intercept Google Analytics, Tag Manager, Meta Pixel, Hotjar, Clarity",
            ),
            schema_field(
                "block_ads",
                "Block Ad Networks & Trackers",
                "boolean",
                None,
                Some(json!(true)),
                "Intercept DoubleClick, Google Syndication, Criteo, Taboola, Outbrain",
            ),
            schema_field(
                "block_telemetry",
                "Block Error Telemetry (Sentry, Datadog RUM)",
                "boolean",
                None,
                Some(json!(true)),
                "Intercept Sentry, Bugsnag, Datadog RUM, Segment, Amplitude",
            ),
            schema_field(
                "block_media",
                "Block Heavy Media (Images, Video, Audio)",
                "boolean",
                None,
                Some(json!(true)),
                "Intercept heavy PNG, JPG, WebP, MP4, WebM assets to save maximal bandwidth",
            ),
            schema_field(
                "block_fonts",
                "Block Custom Web Fonts",
                "boolean",
                None,
                Some(json!(true)),
                "Intercept WOFF, WOFF2, TTF fonts",
            ),
            schema_field(
                "cost_per_gb_usd",
                "Proxy Cost ($ / GB)",
                "number",
                None,
                Some(json!(3.5)),
                "Price per Gigabyte of your paid upstream proxy for cost calculation",
            ),
        ]
    })
}

fn read_disk_manifest_json(id: &str, entrypoint: Option<&str>) -> Option<Value> {
    let mut candidates = Vec::with_capacity(2);
    if let Some(ep) = entrypoint {
        if let Some(parent) = Path::new(ep).parent() {
            candidates.push(parent.join("module.json"));
        }
    }
    if !id.contains("..") && !id.contains('/') && !id.contains('\\') {
        candidates.push(
            crate::gateway::installer::get_state_dir()
                .join("modules")
                .join(id)
                .join("module.json"),
        );
    }

    for path in candidates {
        if path.is_file() {
            if let Ok(raw) = std::fs::read_to_string(path) {
                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                    return Some(val);
                }
            }
        }
    }
    None
}

fn read_disk_manifest_schema(id: &str, entrypoint: Option<&str>) -> Option<Value> {
    let val = read_disk_manifest_json(id, entrypoint)?;
    let schema = val.get("config_schema")?.clone();
    (super::manifest::has_renderable_config_fields(&schema)
        && !super::manifest::is_default_module_config_schema(&schema))
    .then_some(schema)
}

/// Resolves a personal module's version, upgrading placeholder `"0.1.0"` or missing versions
/// from the module's on-disk `module.json` when available.
pub fn resolve_personal_version(
    id: &str,
    entrypoint: Option<&str>,
    current: Option<&str>,
) -> Option<String> {
    let trimmed = current.map(str::trim).filter(|s| !s.is_empty());
    if let Some(ver) = trimmed {
        if ver != "0.1.0" {
            return Some(ver.to_string());
        }
    }
    if let Some(val) = read_disk_manifest_json(id, entrypoint) {
        if let Some(disk_ver) = val
            .get("version")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty() && *v != "0.1.0")
        {
            return Some(disk_ver.to_string());
        }
    }
    trimmed.map(ToString::to_string)
}

/// Resolves the best available `config_schema` for a personal module, upgrading missing or generic
/// default schemas from the module's on-disk `module.json` or system catalog entry.
pub fn resolve_personal_config_schema(
    id: &str,
    name: &str,
    ns: &str,
    entrypoint: Option<&str>,
    explicit: Option<Value>,
) -> Value {
    if let Some(schema) = explicit {
        if super::manifest::has_renderable_config_fields(&schema)
            && !super::manifest::is_default_module_config_schema(&schema)
        {
            return super::manifest::normalize_module_config_schema(schema, id, ns);
        }
    }

    if let Some(disk_schema) = read_disk_manifest_schema(id, entrypoint) {
        return super::manifest::normalize_module_config_schema(disk_schema, id, ns);
    }

    if let Some(cat_schema) = super::catalog::get_system_module_catalog()
        .into_iter()
        .find(|c| c.id == id)
        .and_then(|c| c.config_schema)
    {
        return super::manifest::normalize_module_config_schema(cat_schema, id, ns);
    }

    super::manifest::default_module_config_schema(id, name, ns)
}
