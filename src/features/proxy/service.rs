use crate::config::Config;
use crate::http::Request;
use crate::providers::omniroute::OmniRouteAdapter;
use crate::rewrite::json_string_value;
use std::io::{self, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

static RR_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct UpstreamAttempt<'a> {
    model: &'a str,
    index: usize,
    last: bool,
    has_explicit_model: bool,
    prefix: Option<&'a str>,
    path_override: Option<&'a str>,
}

pub struct ProxyService;

impl ProxyService {
    #[allow(clippy::too_many_arguments)]
    fn forward_muse(
        client: &mut TcpStream,
        request: &Request,
        req_path: &str,
        config: &Config,
        store: Option<&crate::config::ConfigStore>,
        index: usize,
        last: bool,
    ) -> io::Result<Option<u16>> {
        if let Some(st) = store {
            let muse_disabled = st
                .module_registry()
                .read()
                .ok()
                .and_then(|reg| {
                    reg.get_module("muse").map(|m| {
                        m.status == crate::gateway::modules::ModuleStatus::Disabled
                            || m.providers.as_ref().is_some_and(|ps| {
                                ps.iter().any(|p| {
                                    p.id == "chat"
                                        && p.status
                                            == crate::gateway::modules::ModuleStatus::Disabled
                                })
                            })
                    })
                })
                .unwrap_or(false);
            if muse_disabled {
                if !last {
                    return Ok(None);
                }
                crate::http::write_error(
                    client,
                    503,
                    "Service Unavailable",
                    "Module 'muse' is currently disabled",
                )?;
                return Ok(Some(503));
            }
        }
        let pool = store
            .map(crate::config::ConfigStore::muse_pool)
            .or_else(crate::providers::museai::threads::active_cleanup_account_pool);
        match crate::museai::request_museai_chat_completion_with_pool(
            &request.body,
            config,
            crate::museai::chat::ArtifactWait::None,
            pool.as_deref(),
        ) {
            Ok(response) => {
                crate::runtime::logger::log_message(
                    "INFO",
                    "gateway_proxy",
                    &format!("Model 'muse' completed chat completion for path {req_path}"),
                );
                crate::museai::write_chat_completion(client, &response)?;
                Ok(Some(200))
            }
            Err(_error) if !last => {
                let delay = crate::omniroute::calculate_retry_delay(
                    index,
                    config.retry_base_delay_ms,
                    config.max_retry_delay_ms,
                    None,
                );
                crate::runtime::logger::log_message(
                    "WARN",
                    "gateway_proxy",
                    &format!(
                        "Model 'muse' failed ({_error}); failing over to next candidate (retry in {}ms)",
                        delay.as_millis()
                    ),
                );
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                Ok(None)
            }
            Err(error) => {
                crate::runtime::logger::log_message(
                    "ERROR",
                    "gateway_proxy",
                    &format!("All upstream models exhausted; model 'muse' failed ({error})"),
                );
                crate::http::write_error(
                    client,
                    502,
                    "Bad Gateway",
                    &format!("toolcase-gateway: all upstream models exhausted; model \"muse\" failed ({error})"),
                )?;
                Ok(Some(502))
            }
        }
    }

    fn forward_upstream(
        client: &mut TcpStream,
        request: &Request,
        config: &Config,
        attempt: UpstreamAttempt<'_>,
        last_status: &mut Option<u16>,
    ) -> io::Result<Option<u16>> {
        let UpstreamAttempt {
            model,
            index,
            last,
            has_explicit_model,
            prefix,
            path_override,
        } = attempt;
        let req_path = path_override.unwrap_or(&request.path);
        let mut upstream = match OmniRouteAdapter::open_upstream_with_path(
            client,
            request,
            path_override,
            config,
            model,
        ) {
            Ok(u) => u,
            Err(e) => {
                return handle_upstream_error(client, req_path, model, "connection", last, &e)
            }
        };

        let mut head = match crate::http::read_response_head(&mut upstream) {
            Ok(h) => h,
            Err(e) => return handle_upstream_error(client, req_path, model, "read head", last, &e),
        };

        *last_status = Some(head.status);
        let model_not_found_failover = head.status == 404 && has_explicit_model && !last;
        if crate::gateway::retry::is_safe_to_retry(head.status) || model_not_found_failover {
            return handle_retryable_status(client, &head, model, index, last, config);
        }

        crate::runtime::logger::log_message(
            "INFO",
            "gateway_proxy",
            &format!(
                "Upstream model '{model}' responded with HTTP {} {} for path {req_path}",
                head.status, head.reason
            ),
        );

        let allowed_scope = resolve_allowed_service_worker_scope(request, req_path, prefix);

        if let Some(pfx) = prefix {
            if (300..=399).contains(&head.status) {
                for (name, val) in &mut head.headers {
                    if name.eq_ignore_ascii_case("location") {
                        *val = rewrite_location_header(
                            val,
                            pfx,
                            &config.target_host,
                            config.target_port,
                        );
                    }
                }
            }
        }

        if head.status == 304 || head.status == 204 || (100..=199).contains(&head.status) {
            let status = head.status;
            handle_empty_body_forward(client, &head, allowed_scope.as_deref(), false)?;
            return Ok(Some(status));
        }

        if request.method.eq_ignore_ascii_case("head") {
            let status = head.status;
            let keep_cl = !(prefix.is_some() && super::prefix_rewrite::is_rewritable(&head));
            handle_empty_body_forward(client, &head, allowed_scope.as_deref(), keep_cl)?;
            return Ok(Some(status));
        }

        if let Some(pfx) = prefix {
            if let Some(status) =
                handle_prefix_rewrite(client, &mut upstream, &head, pfx, allowed_scope.as_deref())?
            {
                return Ok(Some(status));
            }
        }
        let status = head.status;
        crate::http::stream_response(client, &mut upstream, head, &request.body)?;
        Ok(Some(status))
    }

    pub fn forward(client: &mut TcpStream, request: &Request, config: &Config) -> io::Result<u16> {
        Self::forward_with_prefix(client, request, config, None)
    }

    pub fn forward_with_prefix(
        client: &mut TcpStream,
        request: &Request,
        config: &Config,
        prefix: Option<&str>,
    ) -> io::Result<u16> {
        Self::forward_with_prefix_and_path(client, request, None, config, prefix)
    }

    pub fn forward_with_prefix_and_path(
        client: &mut TcpStream,
        request: &Request,
        path_override: Option<&str>,
        config: &Config,
        prefix: Option<&str>,
    ) -> io::Result<u16> {
        Self::forward_with_prefix_path_and_store(
            client,
            request,
            path_override,
            config,
            prefix,
            None,
        )
    }

    pub fn forward_with_prefix_path_and_store(
        client: &mut TcpStream,
        request: &Request,
        path_override: Option<&str>,
        config: &Config,
        prefix: Option<&str>,
        store: Option<&crate::config::ConfigStore>,
    ) -> io::Result<u16> {
        let req_path = path_override.unwrap_or(&request.path);
        let rotation = RR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidates = crate::gateway::candidates::plan_candidates(
            &request.body,
            &config.fallbacks,
            rotation,
            &config.default_model,
        );
        let parsed_body_model = std::str::from_utf8(&request.body)
            .ok()
            .and_then(|body| json_string_value(body, "model"));
        let has_explicit_model = request.method.eq_ignore_ascii_case("post")
            && parsed_body_model
                .as_deref()
                .is_some_and(|m| !m.trim().is_empty());
        let requested_model =
            parsed_body_model.unwrap_or_else(|| candidates.first().cloned().unwrap_or_default());
        let has_tools = std::str::from_utf8(&request.body)
            .map(|body| body.contains("\"tools\""))
            .unwrap_or(false);
        let decision = crate::gateway::policy::evaluate_routing_policy(
            &requested_model,
            candidates,
            config,
            has_tools,
        );
        if let Some(shadow) = decision.shadow_recommendation.as_deref() {
            eprintln!(
                "[toolcase-gateway] routing_shadow mode={:?} requested={} recommended={} reason={}",
                decision.strategy, requested_model, shadow, decision.reason
            );
        }
        let candidates = decision.candidates;

        crate::runtime::logger::log_message(
            "INFO",
            "gateway_proxy",
            &format!(
                "Routing request {req_path} to model '{}' (candidates: {})",
                requested_model,
                candidates.join(", ")
            ),
        );

        let mut last_status: Option<u16> = None;

        for (index, model) in candidates.iter().enumerate() {
            let last = index + 1 == candidates.len();

            if model == "muse" {
                if let Some(status) =
                    Self::forward_muse(client, request, req_path, config, store, index, last)?
                {
                    return Ok(status);
                }
                continue;
            }

            crate::runtime::logger::log_message(
                "INFO",
                "gateway_proxy",
                &format!(
                    "Forwarding request {req_path} to upstream {}:{} with model '{}' (attempt {}/{})",
                    config.target_host,
                    config.target_port,
                    model,
                    index + 1,
                    candidates.len()
                ),
            );

            let attempt = UpstreamAttempt {
                model,
                index,
                last,
                has_explicit_model,
                prefix,
                path_override,
            };
            if let Some(status) =
                Self::forward_upstream(client, request, config, attempt, &mut last_status)?
            {
                return Ok(status);
            }
        }

        let final_status = last_status.unwrap_or(502);
        crate::runtime::logger::log_message(
            "ERROR",
            "gateway_proxy",
            &format!(
                "All upstream models exhausted for path {req_path}; returning HTTP {final_status}"
            ),
        );
        crate::http::write_error(
            client,
            final_status,
            "Bad Gateway",
            "toolcase-gateway: all upstream models exhausted",
        )?;
        Ok(final_status)
    }
}

pub use super::prefix_rewrite::rewrite_location_header;

fn handle_upstream_error(
    client: &mut TcpStream,
    path: &str,
    model: &str,
    phase: &str,
    last: bool,
    err: &io::Error,
) -> io::Result<Option<u16>> {
    crate::runtime::logger::log_message(
        "WARN",
        "gateway_proxy",
        &format!("Upstream {phase} failed for model '{model}' on path {path}: {err}"),
    );
    if !last {
        return Ok(None);
    }
    crate::runtime::logger::log_message(
        "ERROR",
        "gateway_proxy",
        &format!("All upstream models exhausted; upstream {phase} error: {err}"),
    );
    crate::http::write_error(
        client,
        502,
        "Bad Gateway",
        &format!("toolcase-gateway: upstream {phase} failed: {err}"),
    )?;
    Ok(Some(502))
}

fn handle_retryable_status(
    client: &mut TcpStream,
    head: &crate::http::ResponseHead,
    model: &str,
    index: usize,
    last: bool,
    config: &Config,
) -> io::Result<Option<u16>> {
    let delay = crate::omniroute::calculate_retry_delay(
        index,
        config.retry_base_delay_ms,
        config.max_retry_delay_ms,
        Some(&head.headers),
    );
    crate::runtime::logger::log_message(
        "WARN",
        "gateway_proxy",
        &format!(
            "Upstream model '{model}' returned HTTP {}; failing over (retry in {}ms)",
            head.status,
            delay.as_millis()
        ),
    );
    if !last {
        if !delay.is_zero() {
            thread::sleep(delay);
        }
        return Ok(None);
    }
    crate::runtime::logger::log_message(
        "ERROR",
        "gateway_proxy",
        &format!(
            "All upstream models exhausted; final model '{model}' returned HTTP {}",
            head.status
        ),
    );
    crate::http::write_error(
        client,
        head.status,
        &head.reason,
        &format!(
            "toolcase-gateway: all upstream models exhausted; model \"{model}\" returned HTTP {}",
            head.status
        ),
    )?;
    Ok(Some(head.status))
}

fn resolve_allowed_service_worker_scope(
    request: &Request,
    req_path: &str,
    prefix: Option<&str>,
) -> Option<String> {
    let is_sw = crate::http::header_value(&request.headers, "service-worker")
        .is_some_and(|v| v.eq_ignore_ascii_case("script"))
        || req_path.ends_with("/sw.js")
        || req_path.contains("/sw.js?");
    if is_sw {
        Some(match prefix {
            Some(pfx) => format!("{pfx}/"),
            None => "/".to_string(),
        })
    } else {
        None
    }
}

fn handle_empty_body_forward(
    client: &mut TcpStream,
    head: &crate::http::ResponseHead,
    allowed_scope: Option<&str>,
    preserve_content_length: bool,
) -> io::Result<()> {
    let status = head.status;
    write!(client, "HTTP/1.1 {status} {}\r\n", head.reason)?;
    for (name, val) in &head.headers {
        if (!preserve_content_length
            && (name.eq_ignore_ascii_case("content-length")
                || name.eq_ignore_ascii_case("content-encoding")))
            || name.eq_ignore_ascii_case("transfer-encoding")
            || (allowed_scope.is_some() && name.eq_ignore_ascii_case("service-worker-allowed"))
            || crate::http::HOP_BY_HOP
                .iter()
                .any(|h| name.eq_ignore_ascii_case(h))
        {
            continue;
        }
        write!(client, "{name}: {val}\r\n")?;
    }
    if let Some(scope) = allowed_scope {
        write!(client, "Service-Worker-Allowed: {scope}\r\n")?;
    }
    write!(client, "Connection: close\r\n\r\n")?;
    client.flush()
}

fn handle_prefix_rewrite(
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    head: &crate::http::ResponseHead,
    pfx: &str,
    allowed_scope: Option<&str>,
) -> io::Result<Option<u16>> {
    if super::prefix_rewrite::is_rewritable(head) {
        let body = super::prefix_rewrite::read_full_body(upstream, head)?;
        let rewritten =
            super::prefix_rewrite::rewrite_root_relative(&String::from_utf8_lossy(&body), pfx);
        let status = head.status;
        super::prefix_rewrite::write_rewritten(client, head, rewritten.as_bytes(), allowed_scope)?;
        return Ok(Some(status));
    }
    Ok(None)
}
