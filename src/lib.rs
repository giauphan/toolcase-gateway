//! Tool-name casing gateway + failover retry library.
#![forbid(unsafe_code)]

use std::io::{self, ErrorKind};
use std::net::TcpListener;
use std::time::Duration;

pub mod api;
pub mod codecs;
pub mod config;
pub mod features;
pub mod gateway;
pub mod har_config;
pub mod http;
pub mod http_provider;
pub mod jev;
pub mod modules;
pub mod museai;
pub mod omniroute;
pub mod providers;
pub mod rewrite;
pub mod routes;
pub mod runtime;
pub mod storage;
pub mod test_helpers;
pub mod video_template;

pub use config::*;
pub use http::*;
pub use routes::*;
pub use storage::*;

/// Reads an environment variable, treating unset or whitespace-only values as empty.
fn non_blank_env(key: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_default()
}

pub fn run() -> io::Result<()> {
    let env_file = crate::config::resolve_env_file();
    match crate::config::load_env_file_resilient(&env_file) {
        Ok(true) => {}
        Ok(false) => {
            eprintln!(
                "warning: env file {:?} contained non-standard quoting; loaded valid entries via resilient fallback",
                env_file
            );
        }
        Err(_) => {
            eprintln!(
                "warning: cannot load env file {:?}; continuing with process environment",
                env_file
            );
        }
    }

    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("Toolcase Gateway / OmniRoute");
        println!();
        println!("Usage: omniroute [OPTIONS]");
        println!("       toolcase-gateway [OPTIONS]");
        println!();
        println!("Options:");
        println!("  --mcp, --mcp-stdio    Run Model Context Protocol (MCP) in stdio mode for IDE integration");
        println!("  --module <ID>         Scope --mcp stdio server strictly to one module ID (or 'core')");
        println!("  --mode <MODE>         Runtime mode: development or production");
        println!("  -h, --help            Print help information");
        println!("  -V, --version         Print version information");
        return Ok(());
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let runtime_mode = crate::config::RuntimeMode::resolve(&args)
        .map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))?;
    runtime_mode.apply();
    // SECURITY: production must not persist plaintext credentials; startup
    // fails closed without a master key, and legacy plaintext rows are
    // re-encrypted by the storage adapter before serving traffic.
    crate::config::enforce_production_secret_policy(runtime_mode, &env_or("GW_ENCRYPTION_KEY", ""))
        .map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))?;

    let listen_host = env_or("GW_LISTEN_HOST", "127.0.0.1");
    let listen_port = env_or("GW_LISTEN_PORT", "28130").parse().unwrap_or(28130);
    let max_connections: usize = env_or("GW_MAX_CONNECTIONS", "1024").parse().unwrap_or(1024);
    let timeout_secs: u64 = env_or("GW_IO_TIMEOUT_SECS", "120").parse().unwrap_or(120);
    let config = Config {
        target_host: env_or("GW_TARGET_HOST", "127.0.0.1"),
        target_port: env_or("GW_TARGET_PORT", "20128").parse().unwrap_or(20128),
        fallbacks: env_or("GW_FALLBACK_MODELS", "fail-try")
            .split(',')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .collect(),
        io_timeout: (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs)),
        retry_base_delay_ms: env_or_duration_ms("GW_RETRY_BASE_DELAY_MS", 100),
        max_retry_delay_ms: env_or_duration_ms("GW_MAX_RETRY_DELAY_MS", 5000),
        default_model: env_or("GW_DEFAULT_MODEL", ""),
        museai_base_url: env_or("GW_MUSEAI_BASE_URL", "https://muse.ai"),
        museai_cookie: env_or("GW_MUSEAI_COOKIE", ""),
        museai_ws_url: env_or("GW_MUSEAI_WS_URL", "wss://hatch.metaaivm.com/v1/noise"),
        museai_access_token: env_or("GW_MUSEAI_ACCESS_TOKEN", ""),
        museai_notary_token: env_or("GW_MUSEAI_NOTARY_TOKEN", ""),
        museai_vm_id: env_or("GW_MUSEAI_VM_ID", ""),
        museai_auto_cleanup_threads: env_or("GW_MUSEAI_AUTO_CLEANUP_THREADS", "true")
            .parse()
            .unwrap_or(true),
        museai_thread_retention_secs: env_or("GW_MUSEAI_THREAD_RETENTION_SECS", "172800")
            .parse()
            .unwrap_or(172800),
        museai_cleanup_interval_secs: env_or("GW_MUSEAI_CLEANUP_INTERVAL_SECS", "300")
            .parse()
            .unwrap_or(300),
        museai_accounts: crate::providers::museai::accounts::parse_muse_accounts_env(
            &env_or("GW_MUSEAI_ACCOUNTS", ""),
            &env_or("GW_MUSEAI_COOKIES", ""),
        ),
        museai_max_concurrent_per_account: env_or("GW_MUSEAI_MAX_CONCURRENT_PER_ACCOUNT", "2")
            .parse()
            .unwrap_or(2),
        museai_account_cooldown_secs: env_or("GW_MUSEAI_ACCOUNT_COOLDOWN_SECS", "120")
            .parse()
            .unwrap_or(120),
        museai_session_cache_ttl_secs: env_or("GW_MUSEAI_SESSION_CACHE_TTL_SECS", "300")
            .parse()
            .unwrap_or(300),
        museai_queue_workers: env_or("GW_MUSEAI_QUEUE_WORKERS", "32")
            .parse()
            .unwrap_or(32),
        museai_max_queue_depth: env_or("GW_MUSEAI_MAX_QUEUE_DEPTH", "2000")
            .parse()
            .unwrap_or(2000),
        museai_round_robin_enabled: !env_or("GW_MUSEAI_ROUND_ROBIN_ENABLED", "true")
            .eq_ignore_ascii_case("false"),
        museai_rotation_strategy: crate::providers::museai::accounts::RotationStrategy::parse(
            &env_or("GW_MUSEAI_ROTATION_STRATEGY", "least_loaded_round_robin"),
        )
        .unwrap_or_default()
        .as_str()
        .to_string(),
        museai_pool_wait_timeout_secs: env_or("GW_MUSEAI_POOL_WAIT_TIMEOUT_SECS", "180")
            .parse()
            .unwrap_or(180),
        museai_proxy_url: env_or("GW_MUSEAI_PROXY_URL", ""),
        jev_api_keys: crate::config::parse_jev_api_keys(&env_or("GW_JEV_API_KEYS", "")),
        jev_base_url: env_or("GW_JEV_BASE_URL", "https://jev-ai.org"),
        jev_openrouter_base_url: env_or("GW_JEV_OPENROUTER_BASE_URL", "https://openrouter.ai"),
        jev_openrouter_api_key: env_or("GW_JEV_OPENROUTER_API_KEY", ""),
        jev_openrouter_cookie: env_or("GW_JEV_OPENROUTER_COOKIE", ""),
        jev_openrouter_model: env_or("GW_JEV_OPENROUTER_MODEL", "typesafe/jev-1.13"),
        jev_openrouter_fallback_models: env_or("GW_JEV_OPENROUTER_FALLBACK_MODELS", "")
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        jev_openrouter_enabled: env_or("GW_JEV_OPENROUTER_ENABLED", "true")
            .eq_ignore_ascii_case("true"),
        jev_credit_cooldown_secs: env_or("GW_JEV_CREDIT_COOLDOWN_SECS", "300")
            .parse()
            .unwrap_or(300),
        jev_openrouter_accounts: {
            let mut or_accs = Vec::new();
            let keys_raw = env_or("GW_JEV_OPENROUTER_API_KEYS", "");
            for k in crate::config::parse_openrouter_api_keys(&keys_raw) {
                let (lbl, key) = crate::providers::jev::accounts::parse_entry_label(&k, None);
                let label = lbl.unwrap_or_else(|| "openrouter-key".into());
                or_accs.push(crate::providers::jev::accounts::OpenRouterAccount {
                    api_key: key,
                    cookie: String::new(),
                    label,
                });
            }
            let cookies_raw = env_or("GW_JEV_OPENROUTER_COOKIES", "");
            for c in cookies_raw
                .split(['\r', '\n'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let (lbl, cookie) = crate::providers::jev::accounts::parse_entry_label(c, None);
                let label = lbl.unwrap_or_else(|| "openrouter-cookie".into());
                or_accs.push(crate::providers::jev::accounts::OpenRouterAccount {
                    api_key: String::new(),
                    cookie,
                    label,
                });
            }
            or_accs
        },
        routing_mode: match env_or("GW_ROUTING_MODE", "existing").as_str() {
            "existing" => crate::config::RoutingMode::Existing,
            "round_robin" => crate::config::RoutingMode::RoundRobin,
            "rules" => crate::config::RoutingMode::Rules,
            "jev" => crate::config::RoutingMode::Jev,
            _ => crate::config::RoutingMode::Existing,
        },
        jev_enabled: env_or("GW_JEV_ENABLED", "false").eq_ignore_ascii_case("true"),
        jev_shadow_mode: env_or("GW_JEV_SHADOW_MODE", "true").eq_ignore_ascii_case("true"),
        default_tier: match env_or("GW_DEFAULT_TIER", "strong").as_str() {
            "fast" => crate::config::ModelTier::Fast,
            "strong" => crate::config::ModelTier::Strong,
            _ => crate::config::ModelTier::Strong,
        },
        muse_approval: {
            let mode =
                crate::config::parse_muse_approval_mode(&env_or("GW_MUSE_APPROVAL_MODE", "off"));
            let allowed_types = env_or("GW_MUSE_APPROVAL_ALLOWED_TYPES", "network")
                .split(',')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .collect();
            let allowed_destinations = env_or("GW_MUSE_APPROVAL_ALLOWED_DESTINATIONS", "")
                .split(',')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .collect();
            let prefer_allow_once =
                env_or("GW_MUSE_APPROVAL_PREFER_ALLOW_ONCE", "true").eq_ignore_ascii_case("true");
            let allow_always =
                env_or("GW_MUSE_APPROVAL_ALLOW_ALWAYS", "false").eq_ignore_ascii_case("true");
            let max_decisions = env_or("GW_MUSE_APPROVAL_MAX_DECISIONS", "3")
                .parse()
                .unwrap_or(3);
            let timeout_secs = env_or("GW_MUSE_APPROVAL_TIMEOUT_SECS", "30")
                .parse()
                .unwrap_or(30);

            crate::config::MuseApprovalConfig {
                mode,
                allowed_types,
                allowed_destinations,
                prefer_allow_once,
                allow_always,
                max_decisions_per_job: max_decisions,
                approval_timeout_secs: timeout_secs,
            }
        },
        default_video_prompt: env_or(
            "MUSE_LIVE_VIDEO_PROMPT",
            "A colorful butterfly landing gently on a blooming sunflower, macro video",
        ),
        // Populated by apply_to when persistent labeled accounts exist.
        jev_labeled_accounts: vec![],
        ui_auth_enabled: !env_or("GW_UI_AUTH_ENABLED", "true").eq_ignore_ascii_case("false"),
        ui_auth_username: env_or("GW_UI_USERNAME", "admin"),
        ui_auth_password_hash: crate::features::auth::derive_env_password_hash(
            &non_blank_env("GW_UI_PASSWORD_HASH"),
            &non_blank_env("GW_UI_PASSWORD"),
        )?,
        ui_session_ttl_secs: env_or("GW_UI_SESSION_TTL_SECS", "86400")
            .parse::<u64>()
            .unwrap_or(86_400)
            .max(60),
        ui_cookie_secure: env_or("GW_UI_COOKIE_SECURE", "false").eq_ignore_ascii_case("true"),
        ui_trust_proxy_headers: env_or("GW_UI_TRUST_PROXY_HEADERS", "false")
            .eq_ignore_ascii_case("true"),
    };
    let mut config = config;
    let config_file = crate::config::resolve_config_file();
    if let Some(persistent) = crate::config::load_persistent_config(&config_file) {
        persistent.apply_to(&mut config);
    }
    let max_in_flight_bytes: usize = env_or(
        "GW_MAX_IN_FLIGHT_BYTES",
        &crate::runtime::admission::DEFAULT_MAX_IN_FLIGHT_BYTES.to_string(),
    )
    .parse()
    .unwrap_or(crate::runtime::admission::DEFAULT_MAX_IN_FLIGHT_BYTES)
    .max(1024 * 1024);
    let rate_limiter = std::sync::Arc::new(crate::runtime::rate_limit::TrafficRateLimiter::new(
        crate::runtime::rate_limit::RateLimitConfig::from_env(),
    ));
    let api_key_guard = std::sync::Arc::new(crate::features::auth::ApiKeyGuard::from_env());
    let store = ConfigStore::new_with_limits_and_config_file(
        config,
        resolve_env_file(),
        config_file,
        max_connections,
        max_in_flight_bytes,
    )
    .with_rate_limiter(rate_limiter)
    .with_api_key_guard(api_key_guard);
    if let Some(scope_res) = crate::api::mcp::parse_stdio_mcp_scope(&args) {
        let scope = scope_res.map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?;
        return crate::api::mcp::run_stdio_transport_scoped(&store, &scope);
    }
    let listener = TcpListener::bind((listen_host.as_str(), listen_port))?;
    let config = store.snapshot();
    crate::runtime::logger::log_message(
        "INFO",
        "toolcase-gateway",
        &format!(
            "{listen_host}:{listen_port} -> {}:{}",
            config.target_host, config.target_port
        ),
    );
    if listen_host != "127.0.0.1" && listen_host != "::1" && listen_host != "localhost" {
        crate::runtime::logger::log_message(
            "WARN",
            "toolcase-gateway",
            &format!(
                "listening on {listen_host} exposes an unauthenticated proxy; put it behind an authenticating front end"
            ),
        );
    }
    crate::museai::start_cleanup_worker_with_store(store.clone());
    let admission = store.admission();
    let warm_workers: usize = env_or(
        "GW_WARM_WORKERS",
        &max_connections.clamp(32, 128).to_string(),
    )
    .parse()
    .unwrap_or_else(|_| max_connections.clamp(32, 128))
    .clamp(1, 512);
    let worker_pool = crate::runtime::WorkerPool::new(warm_workers);
    for stream in listener.incoming() {
        let Ok(client) = stream else { continue };
        let Some(conn_guard) = admission.acquire_connection() else {
            let mut client = client;
            let _ = write_error(
                &mut client,
                503,
                "Service Unavailable",
                "too many connections",
            );
            continue;
        };
        if let Some(timeout) = config.io_timeout {
            let _ = client.set_read_timeout(Some(timeout));
            let _ = client.set_write_timeout(Some(timeout));
        }
        let store = store.clone();
        worker_pool.execute(move || {
            let _guard = conn_guard;
            if let Err(error) = route_request(client, &store) {
                if !matches!(
                    error.kind(),
                    ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof
                ) {
                    crate::runtime::logger::log_message(
                        "ERROR",
                        "toolcase-gateway",
                        &format!("request failed: {}", error.kind()),
                    );
                }
            }
        });
    }
    crate::runtime::logger::shutdown_logger();
    Ok(())
}
