//! Persistent SQLite 7-day rolling video clip ledger (`mod_muse_ai__video_clip_ledger`)
//! and durable capability-scoped quota state (`mod_muse_ai__account_quota_state`).

use super::cooldown::{current_unix_secs, CooldownResetScope, PersistedQuotaRow};
use crate::providers::museai::skills::resolve_sqlite_db_and_prefix;
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;

/// Meta Muse sliding video generation window (7 days = 168 hours = 604,800 seconds).
pub const ROLLING_VIDEO_WINDOW_SECS: u64 = 7 * 86_400;
/// Minimum video cooldown applied when an account hits the 7-day video limit (6 hours).
pub const MIN_7D_ROLLING_COOLDOWN_SECS: u64 = 6 * 3_600;
/// Fallback video cooldown when an account hits the 7-day cap with no prior local ledger rows (12 hours).
pub const DEFAULT_7D_FALLBACK_COOLDOWN_SECS: u64 = 12 * 3_600;
/// Retention horizon for pruning historical ledger rows (14 days).
pub const LEDGER_RETENTION_SECS: u64 = 14 * 86_400;

/// Rolling 7-day video generation telemetry for a single pooled Muse account.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AccountVideoWindowStats {
    pub clips_7d: u32,
    pub seconds_7d: u32,
    pub oldest_clip_at: Option<u64>,
    pub next_video_slot_at: Option<u64>,
}

impl AccountVideoWindowStats {
    pub fn from_raw(clips_7d: u32, seconds_7d: u32, oldest_clip_at: Option<u64>) -> Self {
        let next_video_slot_at =
            oldest_clip_at.map(|ts| ts.saturating_add(ROLLING_VIDEO_WINDOW_SECS));
        Self {
            clips_7d,
            seconds_7d,
            oldest_clip_at,
            next_video_slot_at,
        }
    }
}

fn sanitize_prefix(prefix: &str) -> String {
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

/// Thread-safe WAL SQLite store for 7-day rolling video clip counts and durable account quota state.
#[derive(Clone, Debug)]
pub struct MuseVideoLedger {
    db_path: PathBuf,
    ledger_table: String,
    quota_table: String,
}

impl MuseVideoLedger {
    pub fn open(db_path: PathBuf, table_prefix: &str) -> io::Result<Self> {
        if db_path.as_os_str() != ":memory:" {
            if let Some(parent) = db_path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
        }
        let prefix = sanitize_prefix(table_prefix);
        let ledger = Self {
            db_path,
            ledger_table: format!("{prefix}video_clip_ledger"),
            quota_table: format!("{prefix}account_quota_state"),
        };
        ledger.init_schema()?;
        Ok(ledger)
    }

    pub fn open_from_env() -> io::Result<Self> {
        let (db_path, prefix) = resolve_sqlite_db_and_prefix();
        Self::open(db_path, &prefix)
    }

    fn connect(&self) -> io::Result<Connection> {
        let conn = Connection::open(&self.db_path)
            .map_err(|e| io::Error::other(format!("muse ledger sqlite open failed: {e}")))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| io::Error::other(format!("muse ledger busy_timeout failed: {e}")))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;",
        )
        .map_err(|e| io::Error::other(format!("muse ledger pragma init failed: {e}")))?;
        Ok(conn)
    }

    fn init_schema(&self) -> io::Result<()> {
        let conn = self.connect()?;
        let ddl = format!(
            "CREATE TABLE IF NOT EXISTS \"{ledger}\" (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                account_id TEXT NOT NULL,
                job_id TEXT NOT NULL,
                scene_index INTEGER NOT NULL DEFAULT 1,
                duration_secs INTEGER NOT NULL DEFAULT 10,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS \"idx_{ledger}_acc_ts\"
                ON \"{ledger}\" (account_id, created_at);
            CREATE TABLE IF NOT EXISTS \"{quota}\" (
                account_id TEXT PRIMARY KEY NOT NULL,
                global_cooldown_until INTEGER NOT NULL DEFAULT 0,
                video_cooldown_until INTEGER NOT NULL DEFAULT 0,
                video_region_blocked INTEGER NOT NULL DEFAULT 0,
                last_global_error TEXT NOT NULL DEFAULT '',
                last_video_error TEXT NOT NULL DEFAULT '',
                updated_at INTEGER NOT NULL
            );",
            ledger = self.ledger_table,
            quota = self.quota_table,
        );
        conn.execute_batch(&ddl)
            .map_err(|e| io::Error::other(format!("muse ledger schema init failed: {e}")))?;
        Ok(())
    }

    pub fn record_clip(
        &self,
        account_id: &str,
        job_id: &str,
        scene_index: usize,
        duration_secs: u64,
        now_epoch: u64,
    ) -> io::Result<AccountVideoWindowStats> {
        let conn = self.connect()?;
        let ins = format!(
            "INSERT INTO \"{}\" (account_id, job_id, scene_index, duration_secs, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            self.ledger_table
        );
        conn.execute(
            &ins,
            params![
                account_id,
                job_id,
                i64::try_from(scene_index).unwrap_or(1),
                i64::try_from(duration_secs.max(1)).unwrap_or(10),
                i64::try_from(now_epoch).unwrap_or(0),
            ],
        )
        .map_err(|e| io::Error::other(format!("muse ledger insert failed: {e}")))?;
        Ok(self.window_stats_for_with_conn(&conn, account_id, now_epoch))
    }

    fn window_stats_for_with_conn(
        &self,
        conn: &Connection,
        account_id: &str,
        now_epoch: u64,
    ) -> AccountVideoWindowStats {
        let cutoff =
            i64::try_from(now_epoch.saturating_sub(ROLLING_VIDEO_WINDOW_SECS)).unwrap_or(0);
        let sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(duration_secs), 0), MIN(created_at)
             FROM \"{}\" WHERE account_id = ?1 AND created_at > ?2",
            self.ledger_table
        );
        conn.query_row(&sql, params![account_id, cutoff], |row| {
            let clips = u32::try_from(row.get::<_, i64>(0)?.max(0)).unwrap_or(0);
            let secs = u32::try_from(row.get::<_, i64>(1)?.max(0)).unwrap_or(0);
            let oldest = row
                .get::<_, Option<i64>>(2)?
                .and_then(|v| u64::try_from(v).ok());
            Ok(AccountVideoWindowStats::from_raw(clips, secs, oldest))
        })
        .unwrap_or_default()
    }

    pub fn window_stats_for(&self, account_id: &str, now_epoch: u64) -> AccountVideoWindowStats {
        let Ok(conn) = self.connect() else {
            return AccountVideoWindowStats::default();
        };
        self.window_stats_for_with_conn(&conn, account_id, now_epoch)
    }

    pub fn window_stats_all(&self, now_epoch: u64) -> HashMap<String, AccountVideoWindowStats> {
        let mut out = HashMap::new();
        let Ok(conn) = self.connect() else {
            return out;
        };
        let cutoff =
            i64::try_from(now_epoch.saturating_sub(ROLLING_VIDEO_WINDOW_SECS)).unwrap_or(0);
        let sql = format!(
            "SELECT account_id, COUNT(*), COALESCE(SUM(duration_secs), 0), MIN(created_at)
             FROM \"{}\" WHERE created_at > ?1 GROUP BY account_id",
            self.ledger_table
        );
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return out;
        };
        let Ok(rows) = stmt.query_map(params![cutoff], |row| {
            let id: String = row.get(0)?;
            let clips = u32::try_from(row.get::<_, i64>(1)?.max(0)).unwrap_or(0);
            let secs = u32::try_from(row.get::<_, i64>(2)?.max(0)).unwrap_or(0);
            let oldest = row
                .get::<_, Option<i64>>(3)?
                .and_then(|v| u64::try_from(v).ok());
            Ok((id, AccountVideoWindowStats::from_raw(clips, secs, oldest)))
        }) else {
            return out;
        };
        for item in rows.flatten() {
            out.insert(item.0, item.1);
        }
        out
    }

    pub fn recommended_7d_cooldown_secs(&self, account_id: &str, now_epoch: u64) -> u64 {
        let stats = self.window_stats_for(account_id, now_epoch);
        compute_7d_cooldown_from_oldest(stats.oldest_clip_at, now_epoch)
    }

    pub fn load_quota_states(&self) -> HashMap<String, PersistedQuotaRow> {
        let mut out = HashMap::new();
        let Ok(conn) = self.connect() else {
            return out;
        };
        let sql = format!(
            "SELECT account_id, global_cooldown_until, video_cooldown_until, video_region_blocked,
                    last_global_error, last_video_error
             FROM \"{}\"",
            self.quota_table
        );
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return out;
        };
        let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                PersistedQuotaRow {
                    global_cooldown_until: u64::try_from(row.get::<_, i64>(1)?.max(0)).unwrap_or(0),
                    video_cooldown_until: u64::try_from(row.get::<_, i64>(2)?.max(0)).unwrap_or(0),
                    video_region_blocked: row.get::<_, i64>(3)? != 0,
                    last_global_error: row.get(4)?,
                    last_video_error: row.get(5)?,
                },
            ))
        }) else {
            return out;
        };
        for item in rows.flatten() {
            out.insert(item.0, item.1);
        }
        out
    }

    pub fn save_quota_state(&self, account_id: &str, row: &PersistedQuotaRow) {
        let Ok(conn) = self.connect() else {
            return;
        };
        let now = i64::try_from(current_unix_secs()).unwrap_or(0);
        let sql = format!(
            "INSERT INTO \"{t}\" (
                account_id, global_cooldown_until, video_cooldown_until, video_region_blocked,
                last_global_error, last_video_error, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(account_id) DO UPDATE SET
                global_cooldown_until = excluded.global_cooldown_until,
                video_cooldown_until = excluded.video_cooldown_until,
                video_region_blocked = excluded.video_region_blocked,
                last_global_error = excluded.last_global_error,
                last_video_error = excluded.last_video_error,
                updated_at = excluded.updated_at",
            t = self.quota_table
        );
        let _ = conn.execute(
            &sql,
            params![
                account_id,
                i64::try_from(row.global_cooldown_until).unwrap_or(0),
                i64::try_from(row.video_cooldown_until).unwrap_or(0),
                i64::from(row.video_region_blocked),
                row.last_global_error,
                row.last_video_error,
                now,
            ],
        );
    }

    pub fn delete_account_state(&self, account_id: &str) {
        let Ok(conn) = self.connect() else {
            return;
        };
        let del_q = format!("DELETE FROM \"{}\" WHERE account_id = ?1", self.quota_table);
        let _ = conn.execute(&del_q, params![account_id]);
    }

    pub fn clear_quota_states(&self, account_id: Option<&str>, scope: CooldownResetScope) {
        let Ok(conn) = self.connect() else {
            return;
        };
        let now = i64::try_from(current_unix_secs()).unwrap_or(0);
        let set_clause = match scope {
            CooldownResetScope::All => {
                "global_cooldown_until = 0, video_cooldown_until = 0, video_region_blocked = 0, \
                 last_global_error = '', last_video_error = ''"
            }
            CooldownResetScope::Video => "video_cooldown_until = 0",
            CooldownResetScope::Global => "global_cooldown_until = 0, last_global_error = ''",
            CooldownResetScope::Region => "video_region_blocked = 0",
        };
        if let Some(id) = account_id {
            let sql = format!(
                "UPDATE \"{}\" SET {set_clause}, updated_at = ?1 WHERE account_id = ?2",
                self.quota_table
            );
            let _ = conn.execute(&sql, params![now, id]);
        } else {
            let sql = format!(
                "UPDATE \"{}\" SET {set_clause}, updated_at = ?1",
                self.quota_table
            );
            let _ = conn.execute(&sql, params![now]);
        }
    }

    pub fn purge_expired_clips(&self, now_epoch: u64) -> usize {
        let Ok(conn) = self.connect() else {
            return 0;
        };
        let cutoff = i64::try_from(now_epoch.saturating_sub(LEDGER_RETENTION_SECS)).unwrap_or(0);
        let sql = format!(
            "DELETE FROM \"{}\" WHERE created_at <= ?1",
            self.ledger_table
        );
        conn.execute(&sql, params![cutoff]).unwrap_or(0)
    }
}

pub fn compute_7d_cooldown_from_oldest(oldest_clip_at: Option<u64>, now_epoch: u64) -> u64 {
    match oldest_clip_at {
        Some(oldest) => oldest
            .saturating_add(ROLLING_VIDEO_WINDOW_SECS)
            .saturating_sub(now_epoch)
            .clamp(MIN_7D_ROLLING_COOLDOWN_SECS, ROLLING_VIDEO_WINDOW_SECS),
        None => DEFAULT_7D_FALLBACK_COOLDOWN_SECS,
    }
}
