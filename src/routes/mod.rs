//! Inbound HTTP routing and fail-closed dispatching.

pub mod dashboard;
pub mod jev;
pub mod modules;
pub mod muse;
pub mod templates;

pub use dashboard::*;
pub use jev::*;
pub use modules::*;
pub use muse::*;
pub use templates::*;

use crate::config::{Config, ConfigStore};
use crate::http::{read_request_with_admission, write_error, write_rate_limited};
use crate::omniroute::handle_omniroute_proxy;
use crate::runtime::rate_limit::RateLimitDecision;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::Duration;

const HEADER_READ_TIMEOUT_SECS: u64 = 15;

fn write_rejection_and_drain(
    client: &mut TcpStream,
    status: u16,
    reason: &str,
    message: &str,
) -> io::Result<()> {
    write_error(client, status, reason, message)?;
    client.flush()?;
    let _ = client.shutdown(Shutdown::Write);
    let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
    let mut remaining = 64 * 1024;
    let mut buffer = [0u8; 8192];
    while remaining > 0 {
        let read_len = remaining.min(buffer.len());
        match client.read(&mut buffer[..read_len]) {
            Ok(0) | Err(_) => break,
            Ok(count) => remaining -= count,
        }
    }
    Ok(())
}

pub fn route_request(mut client: TcpStream, store: &ConfigStore) -> io::Result<()> {
    let start = std::time::Instant::now();
    let peer_addr = client.peer_addr().ok();
    let peer_ip = peer_addr
        .map(|a| a.to_string())
        .unwrap_or_else(|| "-".into());

    // Guard against slow-header (Slowloris) clients by capping the inbound request read timeout,
    // then restoring the configured I/O timeout before dispatching potentially long-lived handlers.
    let snapshot_io_timeout = store.snapshot().io_timeout;
    let header_cap = Duration::from_secs(HEADER_READ_TIMEOUT_SECS);
    let read_timeout = match snapshot_io_timeout {
        Some(configured) => Some(configured.min(header_cap)),
        None => Some(header_cap),
    };
    let _ = client.set_read_timeout(read_timeout);

    let (request, _byte_guard) = match read_request_with_admission(&mut client, &store.admission())
    {
        Ok(request) => request,
        Err(error) if error.kind() == io::ErrorKind::Other => {
            let res = write_rejection_and_drain(
                &mut client,
                503,
                "Service Unavailable",
                "too many in-flight bytes",
            );
            crate::runtime::logger::log_access_with_status(
                "UNKNOWN",
                "-",
                &peer_ip,
                503,
                start.elapsed().as_millis() as u64,
            );
            return res;
        }
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
            let res = write_rejection_and_drain(
                &mut client,
                413,
                "Payload Too Large",
                &error.to_string(),
            );
            crate::runtime::logger::log_access_with_status(
                "UNKNOWN",
                "-",
                &peer_ip,
                413,
                start.elapsed().as_millis() as u64,
            );
            return res;
        }
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            let res =
                write_rejection_and_drain(&mut client, 400, "Bad Request", &error.to_string());
            crate::runtime::logger::log_access_with_status(
                "UNKNOWN",
                "-",
                &peer_ip,
                400,
                start.elapsed().as_millis() as u64,
            );
            return res;
        }
        Err(error) => return Err(error),
    };

    let _ = client.set_read_timeout(snapshot_io_timeout);

    // Enforce per-client two-tier API rate limiting before dispatching to handlers.
    let clean_path = request
        .path
        .split('?')
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    let has_valid_api_key = store
        .api_key_guard()
        .has_valid_key_for_request(&request, store, clean_path);
    let tier = crate::runtime::rate_limit::classify_route_with_auth(
        &request.method,
        clean_path,
        has_valid_api_key,
    );
    let trust_proxy = store.snapshot().ui_trust_proxy_headers;
    let rate_limit_key = crate::runtime::rate_limit::extract_scoped_rate_limit_key(
        peer_addr,
        &request.headers,
        trust_proxy,
        has_valid_api_key,
    );
    if let RateLimitDecision::Limited {
        limit,
        retry_after_secs,
        scope,
    } = store.rate_limiter().check(&rate_limit_key, tier)
    {
        write_rate_limited(&mut client, limit, retry_after_secs, scope)?;
        client.flush()?;
        crate::runtime::logger::log_access_with_status(
            &request.method,
            &request.path,
            &peer_ip,
            429,
            start.elapsed().as_millis() as u64,
        );
        return Ok(());
    }

    let result = route_request_dispatch(&mut client, &request, store);
    let duration_ms = start.elapsed().as_millis() as u64;
    let status = match &result {
        Ok(s) => *s,
        Err(e) if is_client_disconnect(e.kind()) => 499,
        Err(_) => 500,
    };
    crate::runtime::logger::log_access_with_status(
        &request.method,
        &request.path,
        &peer_ip,
        status,
        duration_ms,
    );
    result.map(|_| ())
}

fn is_client_disconnect(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::UnexpectedEof
    )
}

pub fn route_request_dispatch(
    client: &mut TcpStream,
    request: &crate::http::Request,
    store: &ConfigStore,
) -> io::Result<u16> {
    let clean_path = request
        .path
        .split('?')
        .next()
        .unwrap_or("")
        .trim_end_matches('/');

    if request.method.eq_ignore_ascii_case("options") {
        handle_cors_preflight(client)?;
        return Ok(200);
    }

    // 0. UI authentication endpoints (/login, /logout, /api/v1/auth/*) & UI path auth middleware
    if let Some(code) =
        crate::features::auth::dispatch_auth_route(client, request, store, clean_path)?
    {
        return Ok(code);
    }
    if let Some(code) = crate::features::auth::enforce_ui_auth(client, request, store, clean_path)?
    {
        return Ok(code);
    }
    if let Some(code) =
        crate::features::auth::dispatch_protected_auth_route(client, request, store, clean_path)?
    {
        return Ok(code);
    }
    if let Some(code) = crate::features::auth::enforce_api_key(client, request, store, clean_path)?
    {
        return Ok(code);
    }

    // 1. System Dashboard and configuration routes
    if let Some(code) = dispatch_dashboard_route(client, request, store, clean_path)? {
        return Ok(code);
    }
    if let Some(code) = dispatch_muse_config_route(client, request, store, clean_path)? {
        return Ok(code);
    }

    // 2. Model Context Protocol (MCP) HTTP / SSE endpoints
    if let Some(code) = crate::api::mcp::handle_http_mcp(client, request, store, clean_path)? {
        return Ok(code);
    }

    // 3. System template routes
    if let Some(code) = dispatch_template_route(client, request, clean_path)? {
        return Ok(code);
    }

    let snapshot = store.snapshot();

    // 4. Unified Module & Provider Dispatcher (with MCP Origin & Protocol-Version guard on direct module /mcp routes)
    if crate::api::mcp::routing::is_direct_module_mcp_subpath(clean_path) {
        if let Err(code) =
            crate::api::mcp::enforce_mcp_origin_and_version_headers(client, request, store)?
        {
            return Ok(code);
        }
    }
    if let Some(code) = dispatch_module_route(client, request, store, &snapshot, clean_path)? {
        return Ok(code);
    }

    // 5. Fail-closed fallback: unowned paths outside enabled module namespaces return 404
    write_error(
        client,
        404,
        "Not Found",
        &format!("No enabled module registered for route '{clean_path}'"),
    )?;
    Ok(404)
}

pub fn route_request_impl(
    client: &mut TcpStream,
    request: &crate::http::Request,
    config: &Config,
    jev_pool: &crate::providers::jev::accounts::JevAccountPool,
) -> io::Result<u16> {
    let clean_path = request
        .path
        .split('?')
        .next()
        .unwrap_or("")
        .trim_end_matches('/');

    if let Some(code) = dispatch_catalog_route(client, request, clean_path)? {
        return Ok(code);
    }
    if let Some(code) = dispatch_muse_chat_route(client, request, config, clean_path)? {
        return Ok(code);
    }
    if let Some(code) = dispatch_muse_image_route(client, request, config, clean_path)? {
        return Ok(code);
    }
    if let Some(code) = dispatch_muse_video_route(client, request, config, clean_path)? {
        return Ok(code);
    }
    if let Some(code) = dispatch_jev_route(client, request, config, jev_pool, clean_path)? {
        return Ok(code);
    }
    if let Some(code) = dispatch_video_provider_route(client, request, clean_path)? {
        return Ok(code);
    }
    if let Some(code) = dispatch_template_route(client, request, clean_path)? {
        return Ok(code);
    }

    handle_omniroute_proxy(client, request, config)
}
