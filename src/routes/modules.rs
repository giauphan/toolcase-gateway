//! Platform module dispatcher for built-in providers, personal modules, and module groups.

use crate::config::{Config, ConfigStore};
use crate::gateway::modules::{ModuleKind, ModuleStatus, PersonalManifest};
use crate::http::write_error;
use crate::omniroute::handle_omniroute_proxy_with_store;
use std::io::{self, Write};
use std::net::TcpStream;

pub(crate) fn dispatch_builtin_omniroute(
    client: &mut TcpStream,
    request: &crate::http::Request,
    config: &Config,
    subpath: &str,
) -> io::Result<u16> {
    dispatch_builtin_omniroute_with_store(client, request, config, subpath, None)
}

pub(crate) fn dispatch_builtin_omniroute_with_store(
    client: &mut TcpStream,
    request: &crate::http::Request,
    config: &Config,
    subpath: &str,
    store: Option<&ConfigStore>,
) -> io::Result<u16> {
    let clean_req = request.path.split('?').next().unwrap_or(&request.path);
    if clean_req.starts_with("/v1/") {
        return handle_omniroute_proxy_with_store(
            client,
            request,
            Some(&request.path),
            config,
            None,
            store,
        );
    }

    let clean_sub = subpath.trim_matches('/');
    // OmniRoute supports canonical "/omniroute" as well as the alias "/ominroute".
    // Default to canonical "/omniroute" for root paths like /sw.js.
    let prefix = if request.path.starts_with("/ominroute") {
        "/ominroute"
    } else {
        "/omniroute"
    };

    if request.method.eq_ignore_ascii_case("get")
        && (clean_sub.is_empty() || clean_sub == "dashbard" || clean_sub == "home")
    {
        let query_suffix = match request.path.split_once('?') {
            Some((_, q)) => format!("?{q}"),
            None => String::new(),
        };
        let location = format!("{prefix}/dashboard{query_suffix}");
        client.write_all(
            format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )?;
        client.flush()?;
        return Ok(302);
    }

    let base = if subpath.is_empty() { "/" } else { subpath };
    let target_path = match request.path.split_once('?') {
        Some((_, q)) => format!("{base}?{q}"),
        None => base.to_string(),
    };
    handle_omniroute_proxy_with_store(
        client,
        request,
        Some(&target_path),
        config,
        Some(prefix),
        store,
    )
}

fn dispatch_builtin_muse(
    client: &mut TcpStream,
    request: &crate::http::Request,
    store: &ConfigStore,
    config: &Config,
    clean_path: &str,
) -> io::Result<Option<u16>> {
    let pool = store.muse_pool();
    let video_queue = store.muse_queue();
    let image_queue = store.muse_image_queue();
    if let Some(code) = crate::routes::muse::dispatch_catalog_route(client, request, clean_path)? {
        return Ok(Some(code));
    }
    if let Some(code) = crate::routes::muse::dispatch_muse_chat_route_with_pool(
        client,
        request,
        config,
        Some(pool.as_ref()),
        clean_path,
    )? {
        return Ok(Some(code));
    }
    if let Some(code) = crate::routes::muse::dispatch_muse_image_route_with_pool(
        client,
        request,
        config,
        Some(pool.clone()),
        Some(image_queue.as_ref()),
        clean_path,
    )? {
        return Ok(Some(code));
    }
    if let Some(code) = crate::routes::muse::dispatch_muse_video_route_with_pool(
        client,
        request,
        config,
        Some(pool),
        Some(video_queue.as_ref()),
        clean_path,
    )? {
        return Ok(Some(code));
    }
    if let Some(code) =
        crate::routes::muse::dispatch_video_provider_route(client, request, clean_path)?
    {
        return Ok(Some(code));
    }
    Ok(None)
}

fn dispatch_builtin_jev(
    client: &mut TcpStream,
    request: &crate::http::Request,
    store: &ConfigStore,
    config: &Config,
    clean_path: &str,
) -> io::Result<Option<u16>> {
    crate::routes::jev::dispatch_jev_route(client, request, config, &store.jev_pool(), clean_path)
}

fn dispatch_personal(
    client: &mut TcpStream,
    request: &crate::http::Request,
    manifest: &PersonalManifest,
    subpath: &str,
    sub_provider_id: Option<&str>,
) -> io::Result<u16> {
    crate::providers::personal::handle_personal_module_request_with_provider(
        client,
        request,
        manifest,
        subpath,
        sub_provider_id,
    )
}

type MatchedModuleRoute = (
    crate::gateway::modules::ModuleDescriptor,
    String,
    Option<crate::gateway::modules::SubProviderDescriptor>,
    Option<PersonalManifest>,
);

fn match_module_route(
    client: &mut TcpStream,
    store: &ConfigStore,
    clean_path: &str,
) -> io::Result<Result<Option<MatchedModuleRoute>, u16>> {
    let reg = store.module_registry();
    let reg_guard = match reg.read() {
        Ok(g) => g,
        Err(e) => {
            write_error(client, 500, "Internal Error", &e.to_string())?;
            return Ok(Err(500));
        }
    };

    let matched = reg_guard
        .match_path_with_provider(clean_path)
        .map(|(d, s, p)| {
            (
                d.clone(),
                s.to_string(),
                p.cloned(),
                reg_guard.get_personal_manifest(&d.id).cloned(),
            )
        });
    Ok(Ok(matched))
}

pub fn dispatch_module_route(
    client: &mut TcpStream,
    request: &crate::http::Request,
    store: &ConfigStore,
    config: &Config,
    clean_path: &str,
) -> io::Result<Option<u16>> {
    let matched = match match_module_route(client, store, clean_path)? {
        Ok(Some(m)) => Some(m),
        Ok(None) => {
            let new_addons = store.rescan_addons();
            if !new_addons.is_empty() {
                match match_module_route(client, store, clean_path)? {
                    Ok(m) => m,
                    Err(err_status) => return Ok(Some(err_status)),
                }
            } else {
                None
            }
        }
        Err(err_status) => return Ok(Some(err_status)),
    };

    let Some((desc, subpath, sub_prov, personal_manifest)) = matched else {
        return Ok(None);
    };

    if desc.status == ModuleStatus::Disabled {
        write_error(
            client,
            503,
            "Service Unavailable",
            &format!("Module '{}' is currently disabled", desc.id),
        )?;
        return Ok(Some(503));
    }

    if let Some(ref p) = sub_prov {
        if p.status == ModuleStatus::Disabled {
            write_error(
                client,
                503,
                "Service Unavailable",
                &format!(
                    "Sub-provider '{}' in module '{}' is currently disabled",
                    p.id, desc.id
                ),
            )?;
            return Ok(Some(503));
        }
    }

    match desc.kind {
        ModuleKind::Personal => {
            if let Some(manifest) = personal_manifest.as_ref() {
                let sub_id = sub_prov.as_ref().map(|p| p.id.as_str());
                let status = dispatch_personal(client, request, manifest, &subpath, sub_id)?;
                if request.method.eq_ignore_ascii_case("post")
                    && (200..300).contains(&status)
                    && subpath.contains("config")
                {
                    if let Ok(mut guard) = store.module_registry().write() {
                        guard.sync_module_config_from_disk(&desc.id);
                    }
                    let _ = store.save_to_persistent_file();
                }
                return Ok(Some(status));
            }
            Ok(None)
        }
        ModuleKind::BuiltIn => {
            if desc.id == "omniroute" {
                let status = dispatch_builtin_omniroute_with_store(
                    client,
                    request,
                    config,
                    &subpath,
                    Some(store),
                )?;
                return Ok(Some(status));
            }
            if desc.id == "muse" {
                return dispatch_builtin_muse(client, request, store, config, clean_path);
            }
            if desc.id == "jev" {
                return dispatch_builtin_jev(client, request, store, config, clean_path);
            }
            Ok(None)
        }
    }
}
