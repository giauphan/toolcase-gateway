//! Built-in AI Film Director & Continuity `SKILL.md` pack and automatic first-use
//! account skill bootstrap persisted in SQLite (`mod_muse_ai__account_skill`).

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub const BUILTIN_SKILL_PACK_VERSION: &str = "1.0.0";

const DIRECTOR_DRAMATURGY_SKILL_MD: &str = r#"---
name: director-dramaturgy
version: 1.0.0
stage: direction
description: Enforces 2-beat 10s temporal pacing, single motivated camera move, physical lens anchors, and clean subtitle-free frames.
---
# Director Dramaturgy & Cinematography Rules
1. Temporal Beat Split (10s clip): 0-4s establishes subject action and spatial geometry; 4-10s delivers the emotional turn or physical consequence and holds the final image.
2. One Move + One Action Law: Execute at most ONE motivated camera movement and ONE primary subject action per clip to prevent morphing artifacts.
3. Physical Lens Anchor: Bind aesthetics to concrete optics (35mm cinema prime lens, shallow depth of field, subtle handheld breath-like float) instead of vague adjectives.
4. Clean Frame Contract: Reserve titles and captions for post-production; enforce no subtitles, no captions, no on-screen text, no watermarks.
"#;

const CONTINUITY_I2V_DELTA_SKILL_MD: &str = r#"---
name: continuity-i2v-delta
version: 1.0.0
stage: continuity
description: Locks Character & Style Bible across multi-scene sequences using I2V Motion Delta and State Monotonicity across pooled account failovers.
---
# Multi-Scene Continuity & I2V Motion Delta Rules
1. Character Identity & Imperfection Lock: Keep character wardrobe, silhouette, and two distinctive texture/imperfection anchors word-for-word identical across scenes.
2. I2V Motion Delta Law (Scenes 2..N): When starting from an attached continuity frame, describe ONLY what moves, changes expression, or shifts lighting; do not re-describe static background geometry already present in the first frame.
3. State Monotonicity: Prop and environment states advance monotonically shot-by-shot (accumulated wear, carried burden, opened doors, dusk progression) and never reset mid-sequence.
"#;

const AUDIO_DIALOGUE_ISOLATION_SKILL_MD: &str = r#"---
name: audio-dialogue-isolation
version: 1.0.0
stage: audio
description: Isolates per-scene spoken lines for accurate lip-sync and enforces clean diegetic production audio without unrequested music bleed.
---
# Audio & Dialogue Isolation Rules
1. Per-Scene Dialogue Isolation: Speak only the current scene's assigned line (concise phrasing under 12-16 words per 10s clip using colon-quoted speaker syntax) with zero bleed from adjacent scenes.
2. Diegetic Production Audio: Prioritize realistic room tone, footsteps, foley, and environmental ambience matching the visual action; avoid unrequested loud music stings that drown voiceover.
"#;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VideoSkill {
    pub id: String,
    pub name: String,
    pub version: String,
    pub stage: String,
    pub builtin: bool,
    pub description: String,
    pub content: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccountSkillStatus {
    pub account_id: String,
    pub skill_pack_version: String,
    pub active_skills: Vec<String>,
    pub last_vm_id: String,
    pub bootstrapped_at: u64,
    pub newly_bootstrapped: bool,
}

fn sanitize_sql_prefix(prefix: &str) -> String {
    let cleaned: String = prefix
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "mod_muse_ai__".to_string()
    } else {
        cleaned
    }
}

pub(crate) fn resolve_sqlite_db_and_prefix() -> (PathBuf, String) {
    let gw_state = std::env::var("GW_STATE_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let base_dir = std::env::var("MODULE_DATA_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("MUSE_AI_BASE_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| gw_state.as_ref().map(|s| s.join("modules/muse-ai")))
        .unwrap_or_else(|| PathBuf::from(".gw_state/modules/muse-ai"));

    let db_path = std::env::var("GW_MODULE_DB_PATH")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            gw_state
                .as_ref()
                .map(|s| s.join("gateway.db"))
                .filter(|p| p.is_file())
        })
        .unwrap_or_else(|| base_dir.join("data").join("muse_ai.db"));
    let prefix =
        std::env::var("GW_MODULE_DB_PREFIX").unwrap_or_else(|_| "mod_muse_ai__".to_string());
    (db_path, sanitize_sql_prefix(&prefix))
}

pub(crate) fn open_prefixed_wal_db(
    table_suffix: &str,
    columns_ddl: &str,
) -> io::Result<(Connection, String)> {
    let (db_path, prefix) = resolve_sqlite_db_and_prefix();
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(&db_path)
        .map_err(|e| io::Error::other(format!("{table_suffix} sqlite open failed: {e}")))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| io::Error::other(format!("{table_suffix} sqlite busy_timeout failed: {e}")))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;",
    )
    .map_err(|e| io::Error::other(format!("{table_suffix} sqlite pragma init failed: {e}")))?;
    let table = format!("{prefix}{table_suffix}");
    let ddl = format!("CREATE TABLE IF NOT EXISTS \"{table}\" ({columns_ddl})");
    conn.execute(&ddl, [])
        .map_err(|e| io::Error::other(format!("{table_suffix} schema init failed: {e}")))?;
    Ok((conn, table))
}

fn resolve_skills_dir() -> PathBuf {
    for var in ["MODULE_DATA_DIR", "MUSE_AI_BASE_DIR"] {
        if let Ok(mod_dir) = std::env::var(var) {
            if !mod_dir.trim().is_empty() {
                return PathBuf::from(mod_dir).join("skills");
            }
        }
    }
    if let Ok(state_dir) = std::env::var("GW_STATE_DIR") {
        if !state_dir.trim().is_empty() {
            return PathBuf::from(state_dir).join("modules/muse-ai/skills");
        }
    }
    PathBuf::from(".gw_state/modules/muse-ai/skills")
}

fn open_skill_db() -> io::Result<(Connection, String)> {
    open_prefixed_wal_db(
        "account_skill",
        "account_id TEXT PRIMARY KEY NOT NULL,
         skill_pack_version TEXT NOT NULL,
         active_skills_json TEXT NOT NULL,
         last_vm_id TEXT NOT NULL DEFAULT '',
         bootstrapped_at INTEGER NOT NULL",
    )
}

fn make_builtin_skill(
    id: &str,
    name: &str,
    stage: &str,
    description: &str,
    raw_md: &str,
) -> VideoSkill {
    VideoSkill {
        id: id.to_string(),
        name: name.to_string(),
        version: BUILTIN_SKILL_PACK_VERSION.to_string(),
        stage: stage.to_string(),
        builtin: true,
        description: description.to_string(),
        content: raw_md.trim().to_string(),
    }
}

pub fn builtin_video_skills() -> Vec<VideoSkill> {
    vec![
        make_builtin_skill(
            "director-dramaturgy",
            "Director Dramaturgy & Cinematography",
            "direction",
            "Enforces 2-beat 10s temporal pacing, single motivated camera move, physical lens anchors, and clean subtitle-free frames.",
            DIRECTOR_DRAMATURGY_SKILL_MD,
        ),
        make_builtin_skill(
            "continuity-i2v-delta",
            "Multi-Scene Continuity & I2V Motion Delta",
            "continuity",
            "Locks Character & Style Bible across scenes using I2V Motion Delta and State Monotonicity across account pool failovers.",
            CONTINUITY_I2V_DELTA_SKILL_MD,
        ),
        make_builtin_skill(
            "audio-dialogue-isolation",
            "Audio & Dialogue Isolation",
            "audio",
            "Isolates per-scene dialogue under 12-16 words for lip-sync stability and enforces clean diegetic production audio.",
            AUDIO_DIALOGUE_ISOLATION_SKILL_MD,
        ),
    ]
}

fn seed_builtin_skill_files_on_disk() -> io::Result<()> {
    let root = resolve_skills_dir();
    fs::create_dir_all(&root)?;
    for skill in builtin_video_skills() {
        let dir = root.join(&skill.id);
        fs::create_dir_all(&dir)?;
        let md_path = dir.join("SKILL.md");
        if !md_path.exists() {
            fs::write(&md_path, format!("{}\n", skill.content))?;
        }
    }
    Ok(())
}

fn is_safe_skill_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub fn list_video_skills() -> Vec<VideoSkill> {
    let _ = seed_builtin_skill_files_on_disk();
    let mut map: HashMap<String, VideoSkill> = builtin_video_skills()
        .into_iter()
        .map(|s| (s.id.clone(), s))
        .collect();

    let root = resolve_skills_dir();
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(id) = path.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            if !is_safe_skill_id(id) {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(path.join("SKILL.md")) {
                let trimmed = raw.trim().to_string();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(existing) = map.get_mut(id) {
                    existing.content = trimmed;
                } else {
                    map.insert(
                        id.to_string(),
                        VideoSkill {
                            id: id.to_string(),
                            name: id.replace('-', " "),
                            version: "custom".to_string(),
                            stage: "custom".to_string(),
                            builtin: false,
                            description: "Custom user-defined video generation skill".to_string(),
                            content: trimmed,
                        },
                    );
                }
            }
        }
    }

    let mut out: Vec<VideoSkill> = map.into_values().collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

pub fn upsert_custom_skill(
    id: &str,
    name: Option<&str>,
    description: Option<&str>,
    content: &str,
) -> io::Result<VideoSkill> {
    let clean_id = id.trim();
    if !is_safe_skill_id(clean_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid skill id: use 1..=64 ASCII alphanumeric, '-', or '_' characters",
        ));
    }
    if content.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "skill content cannot be empty",
        ));
    }
    let dir = resolve_skills_dir().join(clean_id);
    fs::create_dir_all(&dir)?;
    let skill_name = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(clean_id)
        .to_string();
    let skill_desc = description
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Custom video production skill")
        .to_string();
    let body = if content.trim_start().starts_with("---") {
        content.trim().to_string()
    } else {
        format!(
            "---\nname: {clean_id}\ndescription: {skill_desc}\n---\n{}",
            content.trim()
        )
    };
    fs::write(dir.join("SKILL.md"), format!("{body}\n"))?;
    Ok(VideoSkill {
        id: clean_id.to_string(),
        name: skill_name,
        version: "custom".to_string(),
        stage: "custom".to_string(),
        builtin: false,
        description: skill_desc,
        content: body,
    })
}

fn bootstrap_cache() -> &'static RwLock<HashMap<String, AccountSkillStatus>> {
    static CACHE: OnceLock<RwLock<HashMap<String, AccountSkillStatus>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn cache_key_for_db(account_id: &str) -> String {
    let (db_path, _) = resolve_sqlite_db_and_prefix();
    format!("{}::{account_id}", db_path.to_string_lossy())
}

fn decode_skill_status_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AccountSkillStatus> {
    let raw_json: String = row.get(2)?;
    let active_skills: Vec<String> = serde_json::from_str(&raw_json).unwrap_or_default();
    Ok(AccountSkillStatus {
        account_id: row.get(0)?,
        skill_pack_version: row.get(1)?,
        active_skills,
        last_vm_id: row.get(3)?,
        bootstrapped_at: row.get::<_, i64>(4)?.max(0) as u64,
        newly_bootstrapped: false,
    })
}

pub fn ensure_account_skills_bootstrapped(
    account_id: &str,
    vm_id: &str,
) -> io::Result<AccountSkillStatus> {
    let clean_acc = account_id.trim();
    if clean_acc.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "account_id cannot be empty",
        ));
    }
    let clean_vm = vm_id.trim();
    let ckey = cache_key_for_db(clean_acc);

    if let Ok(guard) = bootstrap_cache().read() {
        if let Some(cached) = guard.get(&ckey) {
            if cached.skill_pack_version == BUILTIN_SKILL_PACK_VERSION
                && (clean_vm.is_empty() || cached.last_vm_id == clean_vm)
            {
                let mut hit = cached.clone();
                hit.newly_bootstrapped = false;
                return Ok(hit);
            }
        }
    }

    let _ = seed_builtin_skill_files_on_disk();
    let active_ids: Vec<String> = list_video_skills().into_iter().map(|s| s.id).collect();
    let (conn, table) = open_skill_db()?;

    let existing = conn
        .query_row(
            &format!(
                "SELECT account_id, skill_pack_version, active_skills_json, last_vm_id, bootstrapped_at
                 FROM \"{table}\" WHERE account_id = ?1"
            ),
            params![clean_acc],
            decode_skill_status_row,
        )
        .ok();

    if let Some(mut status) = existing {
        if status.skill_pack_version == BUILTIN_SKILL_PACK_VERSION
            && (clean_vm.is_empty() || status.last_vm_id == clean_vm)
        {
            if status.active_skills.is_empty() {
                status.active_skills = active_ids;
            }
            if let Ok(mut guard) = bootstrap_cache().write() {
                guard.insert(ckey, status.clone());
            }
            return Ok(status);
        }
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let skills_json = serde_json::to_string(&active_ids).unwrap_or_else(|_| "[]".to_string());
    conn.execute(
        &format!(
            "INSERT INTO \"{table}\" (account_id, skill_pack_version, active_skills_json, last_vm_id, bootstrapped_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(account_id) DO UPDATE SET
               skill_pack_version = excluded.skill_pack_version,
               active_skills_json = excluded.active_skills_json,
               last_vm_id = CASE WHEN excluded.last_vm_id = '' THEN last_vm_id ELSE excluded.last_vm_id END,
               bootstrapped_at = excluded.bootstrapped_at"
        ),
        params![
            clean_acc,
            BUILTIN_SKILL_PACK_VERSION,
            skills_json,
            clean_vm,
            now as i64
        ],
    )
    .map_err(|e| io::Error::other(format!("skill bootstrap upsert failed: {e}")))?;

    crate::runtime::logger::log_message(
        "INFO",
        "museai_skills",
        &format!(
            "Bootstrapped Muse video skill pack v{} ({} skills) for account_id={} vm_id='{}'",
            BUILTIN_SKILL_PACK_VERSION,
            active_ids.len(),
            clean_acc,
            clean_vm
        ),
    );

    let status = AccountSkillStatus {
        account_id: clean_acc.to_string(),
        skill_pack_version: BUILTIN_SKILL_PACK_VERSION.to_string(),
        active_skills: active_ids,
        last_vm_id: clean_vm.to_string(),
        bootstrapped_at: now,
        newly_bootstrapped: true,
    };
    if let Ok(mut guard) = bootstrap_cache().write() {
        guard.insert(ckey, status.clone());
    }
    Ok(status)
}

pub fn list_bootstrapped_accounts() -> io::Result<Vec<AccountSkillStatus>> {
    let (conn, table) = open_skill_db()?;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT account_id, skill_pack_version, active_skills_json, last_vm_id, bootstrapped_at
             FROM \"{table}\" ORDER BY bootstrapped_at DESC, account_id ASC"
        ))
        .map_err(|e| io::Error::other(format!("prepare list_bootstrapped_accounts: {e}")))?;
    let rows = stmt
        .query_map([], decode_skill_status_row)
        .map_err(|e| io::Error::other(format!("query list_bootstrapped_accounts: {e}")))?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(|e| io::Error::other(format!("decode skill row: {e}")))?);
    }
    Ok(out)
}

pub fn skills_health_summary(_dir: &Path) -> Value {
    let skills = list_video_skills();
    let bootstrapped_count = list_bootstrapped_accounts().map(|v| v.len()).unwrap_or(0);
    json!({
        "pack_version": BUILTIN_SKILL_PACK_VERSION,
        "installed_skills": skills.len(),
        "bootstrapped_accounts": bootstrapped_count,
    })
}
