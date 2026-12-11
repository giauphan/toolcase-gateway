//! Dashboard REST API handlers for Module Database Tables in `gateway.db`.

use crate::config::ConfigStore;
use crate::features::auth::policy::url_decode_component;
use crate::gateway::modules::{ModuleTableColumn, ModuleTableDefinition};
use crate::http::write_error;
use serde::Deserialize;
use std::io::{self, Write};
use std::net::TcpStream;

fn write_json(
    client: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &serde_json::Value,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(body).unwrap_or_default();
    write!(
        client,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    )?;
    client.write_all(&bytes)?;
    client.flush()
}

fn query_param(path: &str, key: &str) -> Option<String> {
    let (_, query) = path.split_once('?')?;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if url_decode_component(k) == key && !v.trim().is_empty() {
                let decoded = url_decode_component(v.trim());
                let trimmed = decoded.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

pub fn handle_list_module_tables(
    client: &mut TcpStream,
    path: &str,
    store: &ConfigStore,
) -> io::Result<()> {
    let module_id = query_param(path, "module_id");
    match store.storage.list_module_tables(module_id.as_deref()) {
        Ok(tables) => write_json(
            client,
            200,
            "OK",
            &serde_json::json!({
                "ok": true,
                "count": tables.len(),
                "tables": tables,
            }),
        ),
        Err(e) => write_error(client, 500, "Internal Error", &e.to_string()),
    }
}

pub fn handle_create_module_table(
    client: &mut TcpStream,
    body: &[u8],
    store: &ConfigStore,
) -> io::Result<()> {
    #[derive(Deserialize)]
    struct CreateTablePayload {
        module_id: String,
        #[serde(alias = "table_name")]
        table: String,
        #[serde(default)]
        columns: Vec<ModuleTableColumn>,
    }

    let payload: CreateTablePayload = match serde_json::from_slice(body) {
        Ok(p) => p,
        Err(e) => return write_error(client, 400, "Bad Request", &format!("Invalid JSON: {e}")),
    };
    let def = ModuleTableDefinition {
        name: payload.table.clone(),
        columns: payload.columns,
    };
    match store.storage.ensure_module_table(&payload.module_id, &def) {
        Ok(physical_table) => write_json(
            client,
            200,
            "OK",
            &serde_json::json!({
                "ok": true,
                "module_id": payload.module_id.trim(),
                "table": payload.table.trim(),
                "physical_table": physical_table,
            }),
        ),
        Err(e) => write_error(client, 400, "Bad Request", &e.to_string()),
    }
}

pub fn handle_query_module_rows(
    client: &mut TcpStream,
    path: &str,
    store: &ConfigStore,
) -> io::Result<()> {
    let Some(module_id) = query_param(path, "module_id") else {
        return write_error(
            client,
            400,
            "Bad Request",
            "Missing 'module_id' query param",
        );
    };
    let Some(table) = query_param(path, "table") else {
        return write_error(client, 400, "Bad Request", "Missing 'table' query param");
    };
    let limit = match query_param(path, "limit") {
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if n > 0 => n.min(1000),
            _ => return write_error(client, 400, "Bad Request", "Invalid 'limit' query param"),
        },
        None => 50,
    };

    match store.storage.query_module_rows(&module_id, &table, limit) {
        Ok(rows) => write_json(
            client,
            200,
            "OK",
            &serde_json::json!({
                "ok": true,
                "module_id": module_id,
                "table": table,
                "count": rows.len(),
                "rows": rows,
            }),
        ),
        Err(e) => write_error(client, 404, "Not Found", &e.to_string()),
    }
}

pub fn handle_upsert_module_row(
    client: &mut TcpStream,
    body: &[u8],
    store: &ConfigStore,
) -> io::Result<()> {
    #[derive(Deserialize)]
    struct UpsertPayload {
        module_id: String,
        #[serde(alias = "table_name")]
        table: String,
        row: serde_json::Value,
    }

    let payload: UpsertPayload = match serde_json::from_slice(body) {
        Ok(p) => p,
        Err(e) => return write_error(client, 400, "Bad Request", &format!("Invalid JSON: {e}")),
    };
    match store
        .storage
        .upsert_module_row(&payload.module_id, &payload.table, &payload.row)
    {
        Ok(()) => write_json(
            client,
            200,
            "OK",
            &serde_json::json!({
                "ok": true,
                "module_id": payload.module_id.trim(),
                "table": payload.table.trim(),
            }),
        ),
        Err(e) => write_error(client, 400, "Bad Request", &e.to_string()),
    }
}

pub fn handle_delete_module_rows(
    client: &mut TcpStream,
    body: &[u8],
    store: &ConfigStore,
) -> io::Result<()> {
    #[derive(Deserialize)]
    struct DeletePayload {
        module_id: String,
        #[serde(alias = "table_name")]
        table: String,
        #[serde(default)]
        key_col: Option<String>,
        #[serde(default)]
        key_val: Option<String>,
    }

    let payload: DeletePayload = match serde_json::from_slice(body) {
        Ok(p) => p,
        Err(e) => return write_error(client, 400, "Bad Request", &format!("Invalid JSON: {e}")),
    };
    match store.storage.delete_module_rows(
        &payload.module_id,
        &payload.table,
        payload.key_col.as_deref(),
        payload.key_val.as_deref(),
    ) {
        Ok(deleted) => write_json(
            client,
            200,
            "OK",
            &serde_json::json!({
                "ok": true,
                "deleted": deleted,
            }),
        ),
        Err(e) => write_error(client, 400, "Bad Request", &e.to_string()),
    }
}
