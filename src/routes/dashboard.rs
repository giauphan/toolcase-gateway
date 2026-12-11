//! Dashboard and configuration route dispatcher.

use crate::config::ConfigStore;
use crate::http::write_error;
use std::io::{self, Write};
use std::net::TcpStream;

pub fn dispatch_dashboard_route(
    client: &mut TcpStream,
    request: &crate::http::Request,
    store: &ConfigStore,
    clean_path: &str,
) -> io::Result<Option<u16>> {
    if clean_path.starts_with("/gateway-ui/") {
        if !request.method.eq_ignore_ascii_case("get")
            && !request.method.eq_ignore_ascii_case("head")
        {
            write_error(
                client,
                405,
                "Method Not Allowed",
                "gateway UI assets only support GET and HEAD",
            )?;
            return Ok(Some(405));
        }
        if crate::features::dashboard::handle_dashboard_asset(
            client,
            clean_path,
            request.method.eq_ignore_ascii_case("get"),
        )? {
            return Ok(Some(200));
        }
        return Ok(None);
    }
    match clean_path {
        "" | "/" | "/gateway-config/dashboard" => {
            if request.method.eq_ignore_ascii_case("get")
                || request.method.eq_ignore_ascii_case("head")
            {
                let response = "HTTP/1.1 302 Found\r\nLocation: /dashboard\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                client.write_all(response.as_bytes())?;
                client.flush()?;
                Ok(Some(302))
            } else {
                write_error(
                    client,
                    405,
                    "Method Not Allowed",
                    "root endpoint only supports GET and HEAD",
                )?;
                Ok(Some(405))
            }
        }
        "/sw.js" => {
            let has_omni_context = request.path.contains('?')
                || crate::http::header_value(&request.headers, "referer")
                    .is_some_and(|r| r.contains("/omniroute") || r.contains("/ominroute"))
                || crate::http::header_value(&request.headers, "cookie")
                    .is_some_and(|c| c.contains("omniroute") || c.contains("ominroute"));

            if has_omni_context {
                let omni_enabled = store
                    .module_registry()
                    .read()
                    .ok()
                    .and_then(|reg| reg.get_module("omniroute").map(|m| m.status))
                    .is_some_and(|status| status == crate::gateway::modules::ModuleStatus::Enabled);

                if omni_enabled {
                    let snapshot = store.snapshot();
                    let status = crate::routes::modules::dispatch_builtin_omniroute(
                        client, request, &snapshot, "/sw.js",
                    )?;
                    return Ok(Some(status));
                }
            }

            let response = "HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            client.write_all(response.as_bytes())?;
            client.flush()?;
            Ok(Some(200))
        }
        "/dashboard" => handle_get(
            client,
            request,
            "dashboard",
            crate::features::dashboard::handle_dashboard_page,
        ),
        "/api/v1/dashboard/overview" => handle_get(client, request, "dashboard overview", |c| {
            crate::features::dashboard::handle_dashboard_overview(c, store)
        }),
        "/api/v1/dashboard/modules/upgrade/queue" | "/api/v1/dashboard/modules/upgrade/status" => {
            handle_get(client, request, "dashboard modules/upgrade/queue", |c| {
                crate::features::dashboard::handle_get_upgrade_queue_status(c)
            })
        }
        "/api/v1/dashboard/accounts" => {
            handle_post(client, request, "dashboard accounts", |c, b| {
                crate::features::dashboard::handle_save_provider_settings(c, b, store)
            })
        }
        "/api/v1/dashboard/config" => handle_post(client, request, "dashboard config", |c, b| {
            crate::features::dashboard::handle_update_gateway_config(c, b, store)
        }),
        "/api/v1/dashboard/muse-config" => {
            handle_post(client, request, "dashboard muse-config", |c, b| {
                crate::features::dashboard::handle_update_muse_config(c, b, store)
            })
        }
        "/api/v1/dashboard/muse/cleanup" | "/api/v1/dashboard/muse-config/cleanup" => {
            handle_post(client, request, "dashboard muse cleanup", |c, b| {
                crate::features::dashboard::handle_muse_manual_cleanup(c, b, store)
            })
        }
        "/api/v1/dashboard/muse/accounts" => {
            if request.method.eq_ignore_ascii_case("get") {
                handle_get(client, request, "dashboard muse accounts", |c| {
                    crate::features::dashboard::handle_list_muse_accounts(c, store)
                })
            } else {
                handle_post(client, request, "dashboard muse accounts", |c, b| {
                    crate::features::dashboard::handle_upsert_muse_accounts(c, b, store)
                })
            }
        }
        "/api/v1/dashboard/muse/accounts/remove" => {
            handle_post(client, request, "dashboard muse accounts/remove", |c, b| {
                crate::features::dashboard::handle_remove_muse_account(c, b, store)
            })
        }
        "/api/v1/dashboard/muse/accounts/update" => {
            handle_post(client, request, "dashboard muse accounts/update", |c, b| {
                crate::features::dashboard::handle_update_muse_account(c, b, store)
            })
        }
        "/api/v1/dashboard/muse/accounts/toggle" => {
            handle_post(client, request, "dashboard muse accounts/toggle", |c, b| {
                crate::features::dashboard::handle_toggle_muse_account(c, b, store)
            })
        }
        "/api/v1/dashboard/muse/accounts/reset-cooldown" => handle_post(
            client,
            request,
            "dashboard muse accounts/reset-cooldown",
            |c, b| crate::features::dashboard::handle_reset_muse_cooldown(c, b, store),
        ),
        "/api/v1/dashboard/jev-config" => {
            handle_post(client, request, "dashboard jev-config", |c, b| {
                crate::features::dashboard::handle_update_jev_config(c, b, store)
            })
        }
        "/api/v1/dashboard/modules/state"
        | "/api/v1/dashboard/modules/toggle"
        | "/api/v1/modules/toggle"
        | "/api/v1/modules/state" => {
            handle_post(client, request, "dashboard modules/state", |c, b| {
                crate::features::dashboard::handle_set_module_state(c, b, store)
            })
        }
        "/api/v1/dashboard/modules/install" => {
            handle_post(client, request, "dashboard modules/install", |c, b| {
                crate::features::dashboard::handle_install_personal_module(c, b, store)
            })
        }
        "/api/v1/dashboard/modules/validate" => {
            handle_post(client, request, "dashboard modules/validate", |c, b| {
                crate::features::dashboard::handle_validate_module_config(c, b, store)
            })
        }
        "/api/v1/dashboard/modules/upgrade" | "/api/v1/dashboard/modules/update" => {
            handle_post(client, request, "dashboard modules/upgrade", |c, b| {
                crate::features::dashboard::handle_upgrade_personal_module(c, b, store)
            })
        }
        "/api/v1/dashboard/modules/upgrade/all" | "/api/v1/dashboard/modules/update/all" => {
            if request.method.eq_ignore_ascii_case("get") {
                handle_get(client, request, "dashboard modules/upgrade/all", |c| {
                    crate::features::dashboard::handle_upgrade_all_modules(c, &[], store)
                })
            } else {
                handle_post(client, request, "dashboard modules/upgrade/all", |c, b| {
                    crate::features::dashboard::handle_upgrade_all_modules(c, b, store)
                })
            }
        }
        "/api/v1/dashboard/modules/remove" | "/api/v1/dashboard/modules/uninstall" => {
            handle_post(client, request, "dashboard modules/remove", |c, b| {
                crate::features::dashboard::handle_remove_personal_module(c, b, store)
            })
        }
        "/api/v1/dashboard/modules/test" | "/api/v1/dashboard/modules/check" => {
            handle_post(client, request, "dashboard modules/test", |c, b| {
                crate::features::dashboard::handle_test_personal_module(c, b, store)
            })
        }
        "/api/v1/dashboard/modules/position" => {
            handle_post(client, request, "dashboard modules/position", |c, b| {
                crate::features::dashboard::handle_set_module_position(c, b, store)
            })
        }
        "/api/v1/dashboard/modules/config" => {
            if request.method.eq_ignore_ascii_case("get") {
                crate::features::dashboard::handle_get_module_config(client, &request.path, store)
                    .map(|_| Some(200))
            } else {
                handle_post(client, request, "dashboard modules/config", |c, b| {
                    crate::features::dashboard::handle_update_module_config(c, b, store)
                })
            }
        }
        "/api/v1/dashboard/modules/doc" | "/api/v1/dashboard/modules/docs" => {
            handle_get(client, request, "dashboard modules/doc", |c| {
                crate::features::dashboard::handle_get_module_doc(c, &request.path, store)
            })
        }
        "/api/v1/dashboard/module-db/tables" => {
            if request.method.eq_ignore_ascii_case("get") {
                handle_get(client, request, "dashboard module-db/tables", |c| {
                    crate::features::dashboard::handle_list_module_tables(c, &request.path, store)
                })
            } else {
                handle_post(client, request, "dashboard module-db/tables", |c, b| {
                    crate::features::dashboard::handle_create_module_table(c, b, store)
                })
            }
        }
        "/api/v1/dashboard/module-db/rows" => {
            if request.method.eq_ignore_ascii_case("get") {
                handle_get(client, request, "dashboard module-db/rows", |c| {
                    crate::features::dashboard::handle_query_module_rows(c, &request.path, store)
                })
            } else if request.method.eq_ignore_ascii_case("delete") {
                if let Some(err_status) = validate_dashboard_mutation_request(client, request)? {
                    return Ok(Some(err_status));
                }
                crate::features::dashboard::handle_delete_module_rows(client, &request.body, store)
                    .map(|_| Some(200))
            } else {
                handle_post(client, request, "dashboard module-db/rows", |c, b| {
                    crate::features::dashboard::handle_upsert_module_row(c, b, store)
                })
            }
        }
        p if (p.starts_with("/modules/")
            && (p.ends_with("/doc")
                || p.ends_with("/docs")
                || p.ends_with("/documentation")
                || p.ends_with("/doc.html"))) =>
        {
            if request.headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("accept")
                    && v.to_ascii_lowercase().contains("application/json")
            }) {
                handle_get(client, request, "module doc json", |c| {
                    crate::features::dashboard::handle_get_module_doc(c, &request.path, store)
                })
            } else {
                handle_get(client, request, "module doc page", |c| {
                    crate::features::dashboard::handle_module_doc_page(c, &request.path, store)
                })
            }
        }
        p if p == "/tiktok-config"
            || (p.starts_with("/modules/")
                && (p.ends_with("/config")
                    || p.ends_with("/settings")
                    || p.ends_with("/config-page"))) =>
        {
            handle_get(
                client,
                request,
                "module config page",
                crate::features::dashboard::handle_module_config_page,
            )
        }
        p if p.starts_with("/modules/") && p.ends_with("/ui") => {
            redirect_module_ui_route(client, request, store, p)
        }
        _ => Ok(None),
    }
}

fn redirect_module_ui_route(
    client: &mut TcpStream,
    request: &crate::http::Request,
    store: &ConfigStore,
    clean_path: &str,
) -> io::Result<Option<u16>> {
    if !request.method.eq_ignore_ascii_case("get") {
        write_error(
            client,
            405,
            "Method Not Allowed",
            "module ui redirect only supports GET",
        )?;
        return Ok(Some(405));
    }
    let Some(raw_id) = clean_path
        .strip_prefix("/modules/")
        .and_then(|rest| rest.strip_suffix("/ui"))
        .filter(|id| !id.is_empty() && !id.contains('/'))
    else {
        return Ok(None);
    };

    let reg = store.module_registry();
    let target_location = reg.read().ok().and_then(|guard| {
        let resolved_id = guard
            .resolve_module_id(raw_id)
            .unwrap_or_else(|| raw_id.to_string());
        let desc = guard.get_module(&resolved_id)?;
        if desc.status != crate::gateway::modules::ModuleStatus::Enabled {
            return None;
        }
        let ns = desc.namespace.trim_end_matches('/');
        if ns.is_empty() || ns == "/" {
            return None;
        }
        Some(format!("{ns}/ui"))
    });

    if let Some(location) = target_location {
        use std::io::Write;
        write!(
            client,
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nCache-Control: no-cache\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )?;
        client.flush()?;
        return Ok(Some(302));
    }

    Ok(None)
}

fn handle_get<F>(
    client: &mut TcpStream,
    request: &crate::http::Request,
    route_name: &str,
    handler: F,
) -> io::Result<Option<u16>>
where
    F: FnOnce(&mut TcpStream) -> io::Result<()>,
{
    if !request.method.eq_ignore_ascii_case("get") {
        write_error(
            client,
            405,
            "Method Not Allowed",
            &format!("{route_name} only supports GET"),
        )?;
        return Ok(Some(405));
    }
    handler(client)?;
    Ok(Some(200))
}

fn handle_post<F>(
    client: &mut TcpStream,
    request: &crate::http::Request,
    route_name: &str,
    handler: F,
) -> io::Result<Option<u16>>
where
    F: FnOnce(&mut TcpStream, &[u8]) -> io::Result<()>,
{
    if !request.method.eq_ignore_ascii_case("post") {
        write_error(
            client,
            405,
            "Method Not Allowed",
            &format!("{route_name} only supports POST"),
        )?;
        return Ok(Some(405));
    }
    if let Some(err_status) = validate_dashboard_mutation_request(client, request)? {
        return Ok(Some(err_status));
    }
    handler(client, &request.body)?;
    Ok(Some(200))
}

fn validate_loopback_origin_only(
    client: &mut TcpStream,
    request: &crate::http::Request,
) -> io::Result<Option<u16>> {
    if let Some((_, origin)) = request
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("origin"))
    {
        if !crate::http::is_loopback_origin(origin) {
            write_error(
                client,
                403,
                "Forbidden",
                "Cross-origin requests from untrusted origins are prohibited",
            )?;
            return Ok(Some(403));
        }
    }
    Ok(None)
}

fn validate_dashboard_mutation_request(
    client: &mut TcpStream,
    request: &crate::http::Request,
) -> io::Result<Option<u16>> {
    let has_origin = request
        .headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("origin"));
    if let Some(status) = validate_loopback_origin_only(client, request)? {
        return Ok(Some(status));
    }
    if has_origin {
        let ct_ok = request
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .is_some_and(|(_, ct)| ct.to_ascii_lowercase().starts_with("application/json"));
        if !ct_ok {
            write_error(
                client,
                415,
                "Unsupported Media Type",
                "Endpoint expects Content-Type: application/json",
            )?;
            return Ok(Some(415));
        }
    } else if let Some((_, ct)) = request
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
    {
        if !ct.to_ascii_lowercase().starts_with("application/json") {
            write_error(
                client,
                415,
                "Unsupported Media Type",
                "Endpoint expects Content-Type: application/json",
            )?;
            return Ok(Some(415));
        }
    }

    Ok(None)
}

pub fn dispatch_muse_config_route(
    client: &mut TcpStream,
    request: &crate::http::Request,
    store: &ConfigStore,
    clean_path: &str,
) -> io::Result<Option<u16>> {
    match clean_path {
        "/muse-config" => {
            if request.method.eq_ignore_ascii_case("get") {
                crate::video_template::handle_muse_config_page(client)?;
                Ok(Some(200))
            } else {
                write_error(
                    client,
                    405,
                    "Method Not Allowed",
                    "muse config only supports GET",
                )?;
                Ok(Some(405))
            }
        }
        "/muse-accounts" => {
            if request.method.eq_ignore_ascii_case("get") {
                crate::video_template::handle_muse_accounts_page(client)?;
                Ok(Some(200))
            } else {
                write_error(
                    client,
                    405,
                    "Method Not Allowed",
                    "muse accounts page only supports GET",
                )?;
                Ok(Some(405))
            }
        }
        "/muse-ai/v1/config/har" | "/api/v1/muse-config/har" => {
            if request.method.eq_ignore_ascii_case("post") {
                if let Some(err_status) = validate_loopback_origin_only(client, request)? {
                    return Ok(Some(err_status));
                }
                crate::features::har::apply_har_config_for_path(
                    client,
                    &request.path,
                    &request.body,
                    store,
                )?;
                Ok(Some(200))
            } else {
                write_error(
                    client,
                    405,
                    "Method Not Allowed",
                    "muse config HAR ingestion only supports POST",
                )?;
                Ok(Some(405))
            }
        }
        "/muse-ai/v1/config" | "/api/v1/muse-config/current" => {
            if request.method.eq_ignore_ascii_case("get") {
                crate::features::har::write_current_config(client, &store.snapshot())?;
                Ok(Some(200))
            } else {
                write_error(
                    client,
                    405,
                    "Method Not Allowed",
                    "muse config read only supports GET",
                )?;
                Ok(Some(405))
            }
        }
        _ => Ok(None),
    }
}
