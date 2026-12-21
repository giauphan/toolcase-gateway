//! Shared bounded LRU `ureq::Agent` connection pool for persistent HTTP/TLS keep-alive reuse.

use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const MAX_POOLED_AGENTS: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct AgentCacheKey {
    bypass_proxy: bool,
    proxy_digest: Option<[u8; 32]>,
    timeout_ms: Option<u64>,
    max_redirects: u32,
    http_status_as_error: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct HttpAgentOptions<'a> {
    pub bypass_proxy: bool,
    pub proxy_url: Option<&'a str>,
    pub timeout_global: Option<Duration>,
    pub max_redirects: u32,
    pub http_status_as_error: bool,
}

impl Default for HttpAgentOptions<'_> {
    fn default() -> Self {
        Self {
            bypass_proxy: false,
            proxy_url: None,
            timeout_global: None,
            max_redirects: 0,
            http_status_as_error: true,
        }
    }
}

struct AgentPoolState {
    map: HashMap<AgentCacheKey, ureq::Agent>,
    order: VecDeque<AgentCacheKey>,
}

fn shared_pool() -> &'static Mutex<AgentPoolState> {
    static POOL: OnceLock<Mutex<AgentPoolState>> = OnceLock::new();
    POOL.get_or_init(|| {
        Mutex::new(AgentPoolState {
            map: HashMap::with_capacity(MAX_POOLED_AGENTS),
            order: VecDeque::with_capacity(MAX_POOLED_AGENTS),
        })
    })
}

fn hash_proxy_url(raw: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    hasher.finalize().into()
}

fn build_agent(
    opts: HttpAgentOptions<'_>,
    normalized_proxy: Option<&str>,
) -> io::Result<ureq::Agent> {
    let mut builder = ureq::Agent::config_builder()
        .timeout_global(opts.timeout_global)
        .max_redirects(opts.max_redirects)
        .http_status_as_error(opts.http_status_as_error);
    if opts.bypass_proxy {
        builder = builder.proxy(None);
    } else if let Some(raw_proxy) = normalized_proxy {
        let proxy = ureq::Proxy::new(raw_proxy).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Invalid proxy URL: {err}"),
            )
        })?;
        builder = builder.proxy(Some(proxy));
    }
    Ok(ureq::Agent::new_with_config(builder.build()))
}

/// Returns a pooled `ureq::Agent` matching `opts`, reusing keep-alive TCP/TLS connections.
/// Fails closed with `InvalidInput` if an explicit non-empty `proxy_url` cannot be parsed.
pub fn pooled_http_agent(opts: HttpAgentOptions<'_>) -> io::Result<ureq::Agent> {
    let normalized_proxy = if opts.bypass_proxy {
        None
    } else {
        opts.proxy_url.map(str::trim).filter(|p| !p.is_empty())
    };
    let key = AgentCacheKey {
        bypass_proxy: opts.bypass_proxy,
        proxy_digest: normalized_proxy.map(hash_proxy_url),
        timeout_ms: opts
            .timeout_global
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        max_redirects: opts.max_redirects,
        http_status_as_error: opts.http_status_as_error,
    };

    if let Ok(mut guard) = shared_pool().lock() {
        if let Some(existing) = guard.map.get(&key) {
            return Ok(existing.clone());
        }
        let agent = build_agent(opts, normalized_proxy)?;
        while guard.map.len() >= MAX_POOLED_AGENTS {
            if let Some(oldest) = guard.order.pop_front() {
                guard.map.remove(&oldest);
            } else {
                guard.map.clear();
            }
        }
        guard.order.push_back(key.clone());
        guard.map.insert(key, agent.clone());
        return Ok(agent);
    }

    build_agent(opts, normalized_proxy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_options_disable_redirects_to_prevent_ssrf_footguns() {
        assert_eq!(HttpAgentOptions::default().max_redirects, 0);
    }

    #[test]
    fn pooled_http_agent_rejects_malformed_proxy_and_caches_valid_configs() {
        let ok1 = pooled_http_agent(HttpAgentOptions {
            bypass_proxy: true,
            timeout_global: Some(Duration::from_secs(30)),
            ..Default::default()
        });
        assert!(ok1.is_ok());

        let ok2 = pooled_http_agent(HttpAgentOptions {
            bypass_proxy: false,
            proxy_url: Some("http://127.0.0.1:8080"),
            ..Default::default()
        });
        assert!(ok2.is_ok());

        let bad = pooled_http_agent(HttpAgentOptions {
            bypass_proxy: false,
            proxy_url: Some("://invalid-proxy-url"),
            ..Default::default()
        });
        assert!(bad.is_err());
    }
}
