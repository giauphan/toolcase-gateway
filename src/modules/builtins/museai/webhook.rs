//! SSRF-safe push webhook notifications with HMAC-SHA256 signing for `tg-bot` integration.

use crate::providers::museai::transport::is_loopback_url;
use sha2::{Digest, Sha256};
use std::io;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_CALLBACK_URL_LEN: usize = 1024;
const MAX_CALLBACK_SECRET_LEN: usize = 256;
const MAX_CALLBACK_METADATA_BYTES: usize = 8 * 1024;
const WEBHOOK_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const WEBHOOK_MAX_ATTEMPTS: usize = 3;

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WebhookConfig {
    pub callback_url: String,
    #[serde(default, skip_serializing)]
    pub callback_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback_metadata: Option<serde_json::Value>,
}

fn parse_url_scheme_and_host(url_str: &str) -> Option<(&str, String)> {
    let (scheme, rest) = url_str.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or(rest);
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = if let Some(after_bracket) = authority.strip_prefix('[') {
        after_bracket.split(']').next()?
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    if host.is_empty() {
        return None;
    }
    Some((scheme, host.trim_end_matches('.').to_ascii_lowercase()))
}

fn is_allowlisted_webhook_host(lower_host: &str) -> bool {
    if lower_host == "127.0.0.1" || lower_host == "localhost" || lower_host == "::1" {
        return true;
    }
    std::env::var("GW_MUSEAI_WEBHOOK_ALLOW_HOSTS")
        .ok()
        .is_some_and(|raw| {
            raw.split(',')
                .map(|item| item.trim().trim_end_matches('.').to_ascii_lowercase())
                .any(|allowed| !allowed.is_empty() && allowed == lower_host)
        })
}

/// Validates an outbound `callback_url` against SSRF rules.
/// Permits loopback / explicitly allowlisted internal bot hosts (`http://` or `https://`)
/// and verified public `https://` endpoints.
pub fn validate_callback_url(raw: &str) -> io::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "callback_url cannot be empty",
        ));
    }
    if trimmed.len() > MAX_CALLBACK_URL_LEN || trimmed.chars().any(char::is_control) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "callback_url exceeds maximum length or contains control characters",
        ));
    }
    let Some((scheme, host)) = parse_url_scheme_and_host(trimmed) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "callback_url must be a valid http:// or https:// URL without embedded credentials",
        ));
    };
    if is_allowlisted_webhook_host(&host) {
        return Ok(trimmed.to_string());
    }
    if !scheme.eq_ignore_ascii_case("https") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "external callback_url must use https:// (http:// is only permitted for loopback or GW_MUSEAI_WEBHOOK_ALLOW_HOSTS)",
        ));
    }
    if !crate::providers::museai::video::is_secure_external_host(&host) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "callback_url host '{host}' rejected: private, link-local, or unverified intranet hosts require GW_MUSEAI_WEBHOOK_ALLOW_HOSTS"
            ),
        ));
    }
    Ok(trimmed.to_string())
}

/// Extracts optional `callback_url`, `callback_secret`, and `callback_metadata` from a create request.
pub fn extract_webhook_config(body: &serde_json::Value) -> io::Result<Option<WebhookConfig>> {
    let Some(raw_url_val) = body.get("callback_url").or_else(|| body.get("webhook_url")) else {
        return Ok(None);
    };
    if raw_url_val.is_null() {
        return Ok(None);
    }
    let raw_url = raw_url_val.as_str().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "callback_url must be a string")
    })?;
    if raw_url.trim().is_empty() {
        return Ok(None);
    }
    let callback_url = validate_callback_url(raw_url)?;

    let callback_secret = match body
        .get("callback_secret")
        .or_else(|| body.get("webhook_secret"))
    {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "callback_secret must be a string",
                )
            })?;
            let trimmed = s.trim();
            if trimmed.len() > MAX_CALLBACK_SECRET_LEN {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "callback_secret exceeds maximum length of 256 characters",
                ));
            }
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
    };

    let callback_metadata = match body.get("callback_metadata") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => {
            let encoded = serde_json::to_vec(v)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            if encoded.len() > MAX_CALLBACK_METADATA_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "callback_metadata exceeds 8 KiB limit",
                ));
            }
            Some(v.clone())
        }
    };

    Ok(Some(WebhookConfig {
        callback_url,
        callback_secret,
        callback_metadata,
    }))
}

/// Computes RFC-2104 `HMAC-SHA256(secret, message)` encoded as lowercase hex.
pub fn compute_hmac_sha256_hex(secret: &[u8], message: &[u8]) -> String {
    const BLOCK_LEN: usize = 64;
    let mut key_block = [0u8; BLOCK_LEN];
    if secret.len() > BLOCK_LEN {
        let hashed = Sha256::digest(secret);
        for (idx, b) in hashed.iter().copied().take(32).enumerate() {
            key_block[idx] = b;
        }
    } else {
        key_block[..secret.len()].copy_from_slice(secret);
    }

    let mut ipad = [0x36u8; BLOCK_LEN];
    let mut opad = [0x5cu8; BLOCK_LEN];
    for idx in 0..BLOCK_LEN {
        ipad[idx] ^= key_block[idx];
        opad[idx] ^= key_block[idx];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let mac = outer.finalize();

    let mut out = String::with_capacity(64);
    for b in mac.iter() {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn resolve_effective_secret(explicit: Option<&str>) -> Option<String> {
    if let Some(s) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_string());
    }
    std::env::var("GW_MUSEAI_WEBHOOK_SECRET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn deliver_webhook_blocking(
    cfg: &WebhookConfig,
    event: &str,
    job_id: &str,
    mut payload: serde_json::Value,
) {
    if validate_callback_url(&cfg.callback_url).is_err() {
        return;
    }
    if let Some(ref meta) = cfg.callback_metadata {
        payload["callback_metadata"] = meta.clone();
    }
    payload["event"] = serde_json::Value::String(event.to_string());

    let Ok(body_bytes) = serde_json::to_vec(&payload) else {
        return;
    };
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let ts_str = ts.to_string();

    let sig_header = resolve_effective_secret(cfg.callback_secret.as_deref()).map(|secret| {
        let mut signed_msg = Vec::with_capacity(ts_str.len() + 1 + body_bytes.len());
        signed_msg.extend_from_slice(ts_str.as_bytes());
        signed_msg.push(b'.');
        signed_msg.extend_from_slice(&body_bytes);
        format!(
            "sha256={}",
            compute_hmac_sha256_hex(secret.as_bytes(), &signed_msg)
        )
    });

    let bypass_proxy = is_loopback_url(&cfg.callback_url)
        || parse_url_scheme_and_host(&cfg.callback_url)
            .is_some_and(|(_, h)| is_allowlisted_webhook_host(&h));
    let agent =
        crate::runtime::http_pool::pooled_http_agent(crate::runtime::http_pool::HttpAgentOptions {
            bypass_proxy,
            proxy_url: None,
            timeout_global: Some(WEBHOOK_HTTP_TIMEOUT),
            max_redirects: 0,
            http_status_as_error: false,
        })
        .unwrap_or_else(|_| {
            let mut builder = ureq::Agent::config_builder()
                .timeout_global(Some(WEBHOOK_HTTP_TIMEOUT))
                .max_redirects(0)
                .http_status_as_error(false);
            if bypass_proxy {
                builder = builder.proxy(None);
            }
            ureq::Agent::new_with_config(builder.build())
        });

    for attempt in 0..WEBHOOK_MAX_ATTEMPTS {
        let mut req = agent
            .post(&cfg.callback_url)
            .header("Content-Type", "application/json")
            .header("User-Agent", "toolcase-gateway-muse-webhook/1.0")
            .header("X-Muse-Event", event)
            .header("X-Muse-Job-Id", job_id)
            .header("X-Muse-Timestamp", &ts_str);
        if let Some(ref sig) = sig_header {
            req = req.header("X-Muse-Signature-256", sig);
        }
        match req.send(&body_bytes) {
            Ok(resp) if resp.status().as_u16() < 500 => return,
            Ok(_) | Err(_) if attempt + 1 < WEBHOOK_MAX_ATTEMPTS => {
                thread::sleep(Duration::from_millis(400 * (1u64 << attempt)));
            }
            _ => {
                crate::runtime::logger::log_message(
                    "WARN",
                    "museai_webhook",
                    &format!("Webhook delivery exhausted retries for job {job_id} ({event})"),
                );
            }
        }
    }
}

const DEFAULT_WEBHOOK_WORKERS: usize = 4;
const MAX_WEBHOOK_WORKERS: usize = 32;
const DEFAULT_WEBHOOK_QUEUE_DEPTH: usize = 1024;

fn global_webhook_queue() -> &'static crate::providers::museai::queue::MuseJobQueue {
    static QUEUE: std::sync::OnceLock<crate::providers::museai::queue::MuseJobQueue> =
        std::sync::OnceLock::new();
    QUEUE.get_or_init(|| {
        let workers = std::env::var("GW_MUSEAI_WEBHOOK_WORKERS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
            .map(|n| n.min(MAX_WEBHOOK_WORKERS))
            .unwrap_or(DEFAULT_WEBHOOK_WORKERS);
        let depth = std::env::var("GW_MUSEAI_WEBHOOK_QUEUE_DEPTH")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_WEBHOOK_QUEUE_DEPTH);
        crate::providers::museai::queue::MuseJobQueue::new_recoverable(workers, depth)
    })
}

/// Waits up to `timeout` for all queued and in-flight webhook deliveries to finish.
pub fn wait_for_webhooks_idle(timeout: Duration) -> bool {
    global_webhook_queue().wait_until_idle(timeout)
}

/// Fires an asynchronous push webhook notification on a bounded worker pool when `webhook` is configured.
pub fn dispatch_webhook_async(
    webhook: Option<&WebhookConfig>,
    event: &'static str,
    job_id: &str,
    payload: serde_json::Value,
) {
    let Some(cfg) = webhook.cloned() else {
        return;
    };
    let jid = job_id.to_string();
    if let Err(err) = global_webhook_queue().enqueue(move || {
        deliver_webhook_blocking(&cfg, event, &jid, payload);
    }) {
        crate::runtime::logger::log_message(
            "WARN",
            "museai_webhook",
            &format!("Dropping webhook {event} for job {job_id}: {err}"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_sha256_matches_rfc4231_test_vectors() {
        assert_eq!(
            compute_hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        let long_key = [0xaau8; 131];
        assert_eq!(
            compute_hmac_sha256_hex(
                &long_key,
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            ),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn callback_url_validation_allows_loopback_and_blocks_private_ssrf() {
        assert!(validate_callback_url("http://127.0.0.1:9000/hooks/muse").is_ok());
        assert!(validate_callback_url("http://localhost:8081/tg-bot").is_ok());
        assert!(validate_callback_url("https://hooks.example.com/muse").is_ok());
        assert!(validate_callback_url("http://hooks.example.com/muse").is_err());
        assert!(validate_callback_url("https://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_callback_url("https://10.0.0.8/hook").is_err());
    }
}
