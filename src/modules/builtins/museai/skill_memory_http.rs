//! Built-in HTTP handlers for `/muse-ai/v1/skills`, `/muse-ai/v1/accounts/{id}/bootstrap-skills`,
//! and `/muse-ai/v1/memories[/{key}]`.

use super::accounts::MuseAccountPool;
use super::memory::{
    delete_video_memory, list_video_memories, memory_table_name, recall_video_memory,
    save_video_memory, VideoMemoryRecord,
};
use super::skills::{
    ensure_account_skills_bootstrapped, list_bootstrapped_accounts, list_video_skills,
    upsert_custom_skill, BUILTIN_SKILL_PACK_VERSION,
};
use crate::http::{write_error, write_json_ok, Request};
use serde_json::{json, Value};
use std::io::{self, Write};
use std::net::TcpStream;

fn send_json(client: &mut TcpStream, val: &Value) -> io::Result<()> {
    let encoded =
        serde_json::to_string(val).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_json_ok(client, &encoded)?;
    client.flush()
}

fn parse_body_json(body: &[u8]) -> Result<Value, String> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|e| format!("Invalid JSON body: {e}"))
}

pub fn parse_memory_from_json(key_override: Option<&str>, body: &Value) -> VideoMemoryRecord {
    let memory_key = key_override
        .map(str::to_string)
        .or_else(|| {
            body.get("memory_key")
                .or_else(|| body.get("key"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let prop_state_json = match body
        .get("prop_state")
        .or_else(|| body.get("prop_state_json"))
    {
        Some(Value::String(s)) => s.clone(),
        Some(other) if !other.is_null() => other.to_string(),
        _ => "{}".to_string(),
    };
    VideoMemoryRecord {
        memory_key,
        scope: body
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("series")
            .to_string(),
        character_bible: body
            .get("character_bible")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        style_grade: body
            .get("style_grade")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        camera_lens_anchor: body
            .get("camera_lens_anchor")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        voice_profile: body
            .get("voice_profile")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        prop_state_json,
        last_frame_path: body
            .get("last_frame_path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        last_scene_index: body
            .get("last_scene_index")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
        last_account_id: body
            .get("last_account_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        updated_at: 0,
    }
}

pub fn handle_muse_skills_http(client: &mut TcpStream, req: &Request) -> io::Result<()> {
    if req.method.eq_ignore_ascii_case("get") {
        let skills = list_video_skills();
        let bootstrapped = list_bootstrapped_accounts().unwrap_or_default();
        return send_json(
            client,
            &json!({
                "object": "list",
                "pack_version": BUILTIN_SKILL_PACK_VERSION,
                "count": skills.len(),
                "skills": skills,
                "bootstrapped_accounts": bootstrapped,
            }),
        );
    }
    if req.method.eq_ignore_ascii_case("post") {
        let body = match parse_body_json(&req.body) {
            Ok(b) => b,
            Err(msg) => return write_error(client, 400, "Bad Request", &msg),
        };
        let id = body.get("id").and_then(Value::as_str).unwrap_or("");
        let name = body.get("name").and_then(Value::as_str);
        let desc = body.get("description").and_then(Value::as_str);
        let content = body
            .get("content")
            .or_else(|| body.get("markdown"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return match upsert_custom_skill(id, name, desc, content) {
            Ok(skill) => send_json(client, &json!({ "status": "upserted", "skill": skill })),
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                write_error(client, 400, "Bad Request", &e.to_string())
            }
            Err(e) => write_error(client, 500, "Internal Server Error", &e.to_string()),
        };
    }
    write_error(
        client,
        405,
        "Method Not Allowed",
        "skills route only supports GET and POST",
    )
}

pub fn handle_muse_account_bootstrap_http(
    client: &mut TcpStream,
    req: &Request,
    account_id: &str,
    pool: Option<&MuseAccountPool>,
) -> io::Result<()> {
    if !req.method.eq_ignore_ascii_case("post") {
        return write_error(
            client,
            405,
            "Method Not Allowed",
            "bootstrap-skills route only supports POST",
        );
    }
    let body = parse_body_json(&req.body).unwrap_or_else(|_| json!({}));
    let explicit_vm = body
        .get("vm_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let pool_vm = pool
        .and_then(|p| p.accounts().into_iter().find(|a| a.id == account_id))
        .map(|a| a.vm_id);
    let vm_id = explicit_vm.or(pool_vm).unwrap_or_default();
    match ensure_account_skills_bootstrapped(account_id, &vm_id) {
        Ok(st) => send_json(client, &json!({ "status": "bootstrapped", "account": st })),
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
            write_error(client, 400, "Bad Request", &e.to_string())
        }
        Err(e) => write_error(client, 500, "Internal Server Error", &e.to_string()),
    }
}

pub fn handle_muse_memories_http(client: &mut TcpStream, req: &Request) -> io::Result<()> {
    if req.method.eq_ignore_ascii_case("get") {
        return match list_video_memories(50) {
            Ok(items) => send_json(
                client,
                &json!({
                    "object": "list",
                    "table": memory_table_name(),
                    "count": items.len(),
                    "memories": items,
                }),
            ),
            Err(e) => write_error(client, 500, "Internal Server Error", &e.to_string()),
        };
    }
    if req.method.eq_ignore_ascii_case("post") {
        let body = match parse_body_json(&req.body) {
            Ok(b) => b,
            Err(msg) => return write_error(client, 400, "Bad Request", &msg),
        };
        let rec = parse_memory_from_json(None, &body);
        return match save_video_memory(&rec) {
            Ok(saved) => send_json(client, &json!({ "status": "saved", "memory": saved })),
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                write_error(client, 400, "Bad Request", &e.to_string())
            }
            Err(e) => write_error(client, 500, "Internal Server Error", &e.to_string()),
        };
    }
    write_error(
        client,
        405,
        "Method Not Allowed",
        "memories collection only supports GET and POST",
    )
}

pub fn handle_muse_memory_item_http(
    client: &mut TcpStream,
    req: &Request,
    raw_key: &str,
) -> io::Result<()> {
    let key = raw_key.trim_matches('/');
    if req.method.eq_ignore_ascii_case("get") {
        return match recall_video_memory(key) {
            Ok(Some(mem)) => send_json(client, &json!({ "found": true, "memory": mem })),
            Ok(None) => write_error(client, 404, "Not Found", "memory key not found"),
            Err(e) => write_error(client, 500, "Internal Server Error", &e.to_string()),
        };
    }
    if req.method.eq_ignore_ascii_case("put") || req.method.eq_ignore_ascii_case("patch") {
        let body = match parse_body_json(&req.body) {
            Ok(b) => b,
            Err(msg) => return write_error(client, 400, "Bad Request", &msg),
        };
        let rec = parse_memory_from_json(Some(key), &body);
        return match save_video_memory(&rec) {
            Ok(saved) => send_json(client, &json!({ "status": "saved", "memory": saved })),
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                write_error(client, 400, "Bad Request", &e.to_string())
            }
            Err(e) => write_error(client, 500, "Internal Server Error", &e.to_string()),
        };
    }
    if req.method.eq_ignore_ascii_case("delete") {
        return match delete_video_memory(key) {
            Ok(true) => send_json(client, &json!({ "memory_key": key, "deleted": true })),
            Ok(false) => write_error(client, 404, "Not Found", "memory key not found"),
            Err(e) => write_error(client, 500, "Internal Server Error", &e.to_string()),
        };
    }
    write_error(
        client,
        405,
        "Method Not Allowed",
        "memory item only supports GET, PUT, PATCH, and DELETE",
    )
}
