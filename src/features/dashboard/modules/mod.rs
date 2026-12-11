//! Dashboard personal module management handlers and route dispatchers.

mod docs;
mod queue;
mod source;
mod synthesis;
mod testing;
mod upgrade;
mod validation;

pub use docs::{handle_get_module_doc, handle_module_doc_page};
pub use queue::{clear_all_upgrade_locks, try_acquire_upgrade, try_acquire_upgrade_with_ttl};
pub(crate) use source::resolve_upgrade_source_candidate;
pub use synthesis::{generate_module_adapter_script, parse_or_synthesize_manifest, InstallPayload};
pub use testing::handle_test_personal_module;
pub use upgrade::{
    handle_get_upgrade_queue_status, handle_upgrade_all_modules, handle_upgrade_personal_module,
};
pub use validation::handle_validate_module_config;

use crate::config::ConfigStore;
use crate::gateway::installer::{
    cleanup_module_files, get_state_dir, install_module, InstallOptions, InstallSource,
};
use crate::gateway::modules::ModuleStatus;
use crate::http::write_error;
use std::io::{self, Write};
use std::net::TcpStream;
use std::path::Path;

pub fn handle_set_module_state(
    client: &mut TcpStream,
    body: &[u8],
    store: &ConfigStore,
) -> io::Result<()> {
    #[derive(serde::Deserialize)]
    struct StatePayload {
        id: String,
        enabled: bool,
    }
    let payload: StatePayload = match serde_json::from_slice(body) {
        Ok(p) => p,
        Err(e) => {
            return write_error(client, 400, "Bad Request", &format!("Invalid JSON: {e}"));
        }
    };
    let status = if payload.enabled {
        ModuleStatus::Enabled
    } else {
        ModuleStatus::Disabled
    };

    let reg = store.module_registry();
    let mut guard = match reg.write() {
        Ok(g) => g,
        Err(e) => return write_error(client, 500, "Internal Error", &e.to_string()),
    };
    let resolved_id = guard
        .resolve_module_id(payload.id.trim())
        .unwrap_or_else(|| payload.id.trim().to_string());
    if let Err(e) = guard.set_module_status(&resolved_id, status) {
        return write_error(client, 400, "Bad Request", &e.to_string());
    }
    let personal_manifest = guard.get_personal_manifest(&resolved_id).cloned();
    drop(guard);

    // Persist to authoritative SQLite modules table
    if let Err(e) = store
        .storage
        .set_module_enabled(&resolved_id, payload.enabled)
    {
        if let Some(manifest) = personal_manifest {
            let _ = store
                .storage
                .save_module_with_status(&manifest, payload.enabled);
        } else {
            eprintln!(
                "info: module '{}' not found in database modules table: {e}",
                resolved_id
            );
        }
    }

    if let Err(e) = store.save_to_persistent_file() {
        return write_error(
            client,
            500,
            "Internal Error",
            &format!("Module state changed but persistence failed: {e}"),
        );
    }

    let resp = serde_json::json!({
        "ok": true,
        "id": resolved_id,
        "status": status
    });
    let resp_bytes = serde_json::to_vec(&resp).unwrap_or_default();
    write!(
        client,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp_bytes.len()
    )?;
    client.write_all(&resp_bytes)?;
    client.flush()
}

pub fn handle_install_personal_module(
    client: &mut TcpStream,
    body: &[u8],
    store: &ConfigStore,
) -> io::Result<()> {
    if !body.iter().all(u8::is_ascii_whitespace)
        && serde_json::from_slice::<serde_json::Value>(body).is_err()
    {
        return write_error(client, 400, "Bad Request", "Invalid JSON payload");
    }
    let payload = serde_json::from_slice::<InstallPayload>(body).unwrap_or_default();
    let clean_source = payload
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let clean_zip = payload
        .zip_base64
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let has_direct_source = clean_source.is_some() || clean_zip.is_some();
    let (manifest, installed_from_source) = if has_direct_source {
        let source = if let Some(s) = clean_source {
            crate::gateway::installer::resolve_source(s)
        } else if let Some(b64) = clean_zip {
            match crate::gateway::installer::decode_base64(b64) {
                Ok(bytes) => InstallSource::ZipBytes(bytes),
                Err(e) => return write_error(client, 400, "Bad Request", &e),
            }
        } else {
            return write_error(client, 400, "Bad Request", "Missing installation source");
        };

        let opts = InstallOptions {
            id: payload.id,
            name: payload.name,
            namespace: payload.namespace,
            entrypoint: payload.entrypoint,
            protocol: payload.protocol,
            branch: payload.branch,
        };
        let state_dir = get_state_dir();
        match install_module(source, opts, &state_dir) {
            Ok(m) => (m, true),
            Err(e) => return write_error(client, 400, "Bad Request", &e.to_string()),
        }
    } else {
        match parse_or_synthesize_manifest(body, &payload) {
            Ok(res) => res,
            Err(e) => return write_error(client, 400, "Bad Request", &e),
        }
    };

    let id = manifest.id.clone();
    let reg = store.module_registry();
    let mut guard = match reg.write() {
        Ok(g) => g,
        Err(e) => return write_error(client, 500, "Internal Error", &e.to_string()),
    };
    if let Err(e) = guard.register_personal_module(manifest.clone()) {
        drop(guard);
        if installed_from_source {
            cleanup_module_files(&id, &get_state_dir());
        }
        return write_error(client, 400, "Bad Request", &e.to_string());
    }
    drop(guard);

    if !installed_from_source {
        let target_dir = get_state_dir().join("modules").join(&id);
        let _ = std::fs::create_dir_all(&target_dir);
        let is_http = manifest.protocol == "local-http" || manifest.protocol == "http";
        if !is_http
            && !Path::new(&manifest.entrypoint).is_file()
            && !target_dir.join("run.sh").is_file()
        {
            let _ = generate_module_adapter_script(&target_dir);
        }
        let _ = std::fs::write(
            target_dir.join("module.json"),
            serde_json::to_string_pretty(&manifest).unwrap_or_default(),
        );
    }
    let _ = store.storage.save_module_with_status(&manifest, true);
    if let Err(e) = store.save_to_persistent_file() {
        return write_error(
            client,
            500,
            "Internal Error",
            &format!("Module state changed but persistence failed: {e}"),
        );
    }

    let resp = serde_json::json!({
        "ok": true,
        "id": id,
        "message": "Personal module installed successfully"
    });
    let resp_bytes = serde_json::to_vec(&resp).unwrap_or_default();
    write!(
        client,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp_bytes.len()
    )?;
    client.write_all(&resp_bytes)?;
    client.flush()
}

pub fn handle_remove_personal_module(
    client: &mut TcpStream,
    body: &[u8],
    store: &ConfigStore,
) -> io::Result<()> {
    #[derive(serde::Deserialize)]
    struct RemovePayload {
        id: String,
    }
    let payload: RemovePayload = match serde_json::from_slice(body) {
        Ok(p) => p,
        Err(e) => return write_error(client, 400, "Bad Request", &format!("Invalid JSON: {e}")),
    };
    let reg = store.module_registry();
    let mut guard = match reg.write() {
        Ok(g) => g,
        Err(e) => return write_error(client, 500, "Internal Error", &e.to_string()),
    };
    let resolved_id = guard
        .resolve_module_id(payload.id.trim())
        .unwrap_or_else(|| payload.id.trim().to_string());
    if let Err(e) = guard.unregister_personal_module(&resolved_id) {
        return write_error(client, 400, "Bad Request", &e.to_string());
    }
    drop(guard);
    let state_dir = get_state_dir();
    cleanup_module_files(&resolved_id, &state_dir);
    match store.storage.remove_module(&resolved_id) {
        Ok(()) | Err(crate::storage::StorageError::NotFound(_)) => {}
        Err(e) => {
            eprintln!(
                "warning: failed to remove module '{}' from storage: {e:?}",
                resolved_id
            );
        }
    }
    if let Err(e) = store.save_to_persistent_file() {
        return write_error(
            client,
            500,
            "Internal Error",
            &format!("Module removed but persistence failed: {e}"),
        );
    }
    let resp = serde_json::json!({
        "ok": true,
        "id": resolved_id,
        "message": "Personal module removed successfully"
    });
    let resp_bytes = serde_json::to_vec(&resp).unwrap_or_default();
    write!(
        client,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp_bytes.len()
    )?;
    client.write_all(&resp_bytes)?;
    client.flush()
}
