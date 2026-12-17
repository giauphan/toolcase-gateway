//! Persistent Cross-Account Video Continuity Memory (`mod_muse_ai__memory`) and
//! Skill-guided I2V Motion Delta prompt compiler for single-clip and multi-scene renders.

use super::skills::{open_prefixed_wal_db, resolve_sqlite_db_and_prefix};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

const MEMORY_COLS: &str = "memory_key, scope, character_bible, style_grade, camera_lens_anchor, \
    voice_profile, prop_state_json, last_frame_path, last_scene_index, last_account_id, updated_at";

thread_local! {
    static LAST_LEASED_ACCOUNT_ID: RefCell<Option<String>> = const { RefCell::new(None) };
}

pub fn record_thread_last_leased_account(account_id: Option<&str>) {
    LAST_LEASED_ACCOUNT_ID.with(|slot| {
        *slot.borrow_mut() = account_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    });
}

pub fn take_thread_last_leased_account() -> Option<String> {
    LAST_LEASED_ACCOUNT_ID.with(|slot| slot.borrow().clone())
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VideoMemoryRecord {
    pub memory_key: String,
    pub scope: String,
    pub character_bible: String,
    pub style_grade: String,
    pub camera_lens_anchor: String,
    pub voice_profile: String,
    pub prop_state_json: String,
    pub last_frame_path: String,
    pub last_scene_index: usize,
    pub last_account_id: String,
    pub updated_at: u64,
}

fn open_memory_db() -> io::Result<(Connection, String)> {
    open_prefixed_wal_db(
        "memory",
        "memory_key TEXT PRIMARY KEY NOT NULL,
         scope TEXT NOT NULL DEFAULT 'series',
         character_bible TEXT NOT NULL DEFAULT '',
         style_grade TEXT NOT NULL DEFAULT '',
         camera_lens_anchor TEXT NOT NULL DEFAULT '',
         voice_profile TEXT NOT NULL DEFAULT '',
         prop_state_json TEXT NOT NULL DEFAULT '{}',
         last_frame_path TEXT NOT NULL DEFAULT '',
         last_scene_index INTEGER NOT NULL DEFAULT 0,
         last_account_id TEXT NOT NULL DEFAULT '',
         updated_at INTEGER NOT NULL",
    )
}

fn decode_memory_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<VideoMemoryRecord> {
    Ok(VideoMemoryRecord {
        memory_key: row.get(0)?,
        scope: row.get(1)?,
        character_bible: row.get(2)?,
        style_grade: row.get(3)?,
        camera_lens_anchor: row.get(4)?,
        voice_profile: row.get(5)?,
        prop_state_json: row.get(6)?,
        last_frame_path: row.get(7)?,
        last_scene_index: row.get::<_, i64>(8)?.max(0) as usize,
        last_account_id: row.get(9)?,
        updated_at: row.get::<_, i64>(10)?.max(0) as u64,
    })
}

pub fn memory_table_name() -> String {
    let (_, prefix) = resolve_sqlite_db_and_prefix();
    format!("{prefix}memory")
}

pub fn sanitize_memory_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return None;
    }
    let cleaned: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let collapsed = cleaned.trim_matches('-').to_string();
    (!collapsed.is_empty()).then_some(collapsed)
}

pub fn derive_video_memory_key(
    explicit_key: Option<&str>,
    thread_id: Option<&str>,
    prompt: &str,
) -> String {
    if let Some(k) = explicit_key.and_then(sanitize_memory_key) {
        return k;
    }
    if let Some(tid) = thread_id.and_then(sanitize_memory_key) {
        return format!("thread:{tid}");
    }
    let first_line = prompt
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("untitled");
    let slug_raw: String = first_line
        .chars()
        .take(40)
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug_raw
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let mut hasher = Sha256::new();
    hasher.update(first_line.as_bytes());
    let digest = hasher.finalize();
    let short_hex = format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    );
    if slug.is_empty() {
        format!("series:{short_hex}")
    } else {
        format!("series:{slug}-{short_hex}")
    }
}

pub fn infer_bible_and_style_from_prompt(prompt: &str) -> (String, String) {
    let mut bible = String::new();
    let mut style = String::new();
    for line in prompt.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let lower = line.to_ascii_lowercase();
        if bible.is_empty()
            && (lower.contains("character")
                || lower.contains("protagonist")
                || lower.contains("nhân vật")
                || lower.contains("fox")
                || lower.contains("wearing")
                || lower.contains("anthropomorphic"))
        {
            bible = line.chars().take(280).collect();
        }
        if style.is_empty()
            && (lower.contains("style")
                || lower.contains("pixar")
                || lower.contains("cinematic")
                || lower.contains("35mm")
                || lower.contains("lighting")
                || lower.contains("phong cách"))
        {
            style = line.chars().take(220).collect();
        }
    }
    if bible.is_empty() {
        bible = prompt
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .chars()
            .take(240)
            .collect();
    }
    if style.is_empty() {
        style = "Cinematic 35mm lens, consistent warm-natural color grade, shallow depth of field"
            .to_string();
    }
    (bible, style)
}

pub fn recall_video_memory(memory_key: &str) -> io::Result<Option<VideoMemoryRecord>> {
    let Some(clean_key) = sanitize_memory_key(memory_key) else {
        return Ok(None);
    };
    let (conn, table) = open_memory_db()?;
    conn.query_row(
        &format!("SELECT {MEMORY_COLS} FROM \"{table}\" WHERE memory_key = ?1"),
        params![clean_key],
        decode_memory_row,
    )
    .optional()
    .map_err(|e| io::Error::other(format!("query recall_video_memory: {e}")))
}

pub fn save_video_memory(record: &VideoMemoryRecord) -> io::Result<VideoMemoryRecord> {
    let clean_key = sanitize_memory_key(&record.memory_key).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid memory_key: must be 1..=128 ASCII identifier characters",
        )
    })?;
    let (conn, table) = open_memory_db()?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let scope = if record.scope.trim().is_empty() {
        "series".to_string()
    } else {
        record.scope.trim().to_string()
    };
    let camera_anchor = if record.camera_lens_anchor.trim().is_empty() {
        "35mm cinema prime lens, subtle handheld breath-like float".to_string()
    } else {
        record.camera_lens_anchor.trim().to_string()
    };
    let prop_json = if record.prop_state_json.trim().is_empty() {
        "{}".to_string()
    } else {
        record.prop_state_json.trim().to_string()
    };

    conn.execute(
        &format!(
            "INSERT INTO \"{table}\" ({MEMORY_COLS})
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            ON CONFLICT(memory_key) DO UPDATE SET
                scope = excluded.scope,
                character_bible = CASE WHEN excluded.character_bible = '' THEN character_bible ELSE excluded.character_bible END,
                style_grade = CASE WHEN excluded.style_grade = '' THEN style_grade ELSE excluded.style_grade END,
                camera_lens_anchor = CASE WHEN excluded.camera_lens_anchor = '' THEN camera_lens_anchor ELSE excluded.camera_lens_anchor END,
                voice_profile = CASE WHEN excluded.voice_profile = '' THEN voice_profile ELSE excluded.voice_profile END,
                prop_state_json = excluded.prop_state_json,
                last_frame_path = CASE WHEN excluded.last_frame_path = '' THEN last_frame_path ELSE excluded.last_frame_path END,
                last_scene_index = excluded.last_scene_index,
                last_account_id = CASE WHEN excluded.last_account_id = '' THEN last_account_id ELSE excluded.last_account_id END,
                updated_at = excluded.updated_at"
        ),
        params![
            clean_key,
            scope,
            record.character_bible.trim(),
            record.style_grade.trim(),
            camera_anchor,
            record.voice_profile.trim(),
            prop_json,
            record.last_frame_path.trim(),
            record.last_scene_index as i64,
            record.last_account_id.trim(),
            now as i64,
        ],
    )
    .map_err(|e| io::Error::other(format!("save_video_memory upsert failed: {e}")))?;

    recall_video_memory(&clean_key)?.ok_or_else(|| io::Error::other("saved memory record missing"))
}

pub fn list_video_memories(limit: usize) -> io::Result<Vec<VideoMemoryRecord>> {
    let (conn, table) = open_memory_db()?;
    let cap = limit.clamp(1, 200) as i64;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {MEMORY_COLS} FROM \"{table}\" ORDER BY updated_at DESC LIMIT ?1"
        ))
        .map_err(|e| io::Error::other(format!("prepare list_video_memories: {e}")))?;
    let rows = stmt
        .query_map(params![cap], decode_memory_row)
        .map_err(|e| io::Error::other(format!("query list_video_memories: {e}")))?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(|e| io::Error::other(format!("decode memory row: {e}")))?);
    }
    Ok(out)
}

pub fn delete_video_memory(memory_key: &str) -> io::Result<bool> {
    let Some(clean_key) = sanitize_memory_key(memory_key) else {
        return Ok(false);
    };
    let (conn, table) = open_memory_db()?;
    let affected = conn
        .execute(
            &format!("DELETE FROM \"{table}\" WHERE memory_key = ?1"),
            params![clean_key],
        )
        .map_err(|e| io::Error::other(format!("delete_video_memory failed: {e}")))?;
    Ok(affected > 0)
}

pub fn compile_scene_prompt_with_memory(
    scene_prompt: &str,
    scene_index: usize,
    total_scenes: usize,
    has_continuity_frame: bool,
    memory: Option<&VideoMemoryRecord>,
) -> String {
    let mut sections = Vec::new();

    if let Some(mem) = memory {
        let mut lock_parts = Vec::new();
        if !mem.character_bible.trim().is_empty() {
            lock_parts.push(format!("Character Bible: {}", mem.character_bible.trim()));
        }
        if !mem.style_grade.trim().is_empty() {
            lock_parts.push(format!("Style & Grade Lock: {}", mem.style_grade.trim()));
        }
        if !mem.camera_lens_anchor.trim().is_empty() {
            lock_parts.push(format!("Optics: {}", mem.camera_lens_anchor.trim()));
        }
        if !mem.voice_profile.trim().is_empty() {
            lock_parts.push(format!("Voice Profile: {}", mem.voice_profile.trim()));
        }
        if scene_index > 1
            && !mem.prop_state_json.trim().is_empty()
            && mem.prop_state_json.trim() != "{}"
        {
            lock_parts.push(format!(
                "Prior Monotonic State (Scene {}): {}",
                mem.last_scene_index,
                mem.prop_state_json.trim()
            ));
        }
        if !lock_parts.is_empty() {
            sections.push(format!("[Continuity Memory — {}]", lock_parts.join(" | ")));
        }
    }

    if has_continuity_frame && scene_index > 1 {
        sections.push(format!(
            "[I2V Motion Delta — Scene {scene_index}/{total_scenes}]: Continue seamlessly from the attached final frame of the previous scene (Scene {}), preserving character anatomy, posture, outfit, and monotonic prop progression while immediately executing ONLY this new scene action, lighting progression, and isolated scene audio (one motivated camera move, without freezing on the prior pose or repeating previous dialogue, no on-screen subtitles/text): {}",
            scene_index - 1,
            scene_prompt.trim()
        ));
    } else {
        sections.push(format!(
            "{} [Director Guard: one primary camera move, clean frame with no subtitles or on-screen text, diegetic production audio]",
            scene_prompt.trim()
        ));
    }

    sections.join(" ")
}

pub fn build_monotonic_prop_snapshot(
    scene_index: usize,
    total_scenes: usize,
    scene_title: Option<&str>,
    scene_prompt: &str,
) -> String {
    let summary: String = scene_prompt.trim().chars().take(160).collect();
    json!({
        "completed_scene": scene_index,
        "total_scenes": total_scenes,
        "scene_title": scene_title.unwrap_or(""),
        "last_action_anchor": summary,
    })
    .to_string()
}
