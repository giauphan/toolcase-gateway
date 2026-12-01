//! Module-scoped SQLite table registry and dynamic CRUD helpers inside `gateway.db`.
//!
//! Enforces strict SQL identifier allowlisting so installed personal modules can
//! declare/create dedicated tables (`mod_<module_id>__<table_name>`) and persist data
//! in Toolcase Gateway's SQLite database without touching core gateway tables.

use super::{SqliteStorage, StorageError};
use crate::gateway::modules::{ModuleTableColumn, ModuleTableDefinition, PersonalManifest};
use base64::Engine;
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{params, params_from_iter, Connection};
use serde::{Deserialize, Serialize};

/// Metadata & live row count for a module-owned table registered in `gateway.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleTableInfo {
    pub module_id: String,
    pub table_name: String,
    pub physical_table: String,
    pub columns: Vec<ModuleTableColumn>,
    pub row_count: usize,
    pub created_at: String,
}

const RESERVED_CORE_TABLES: &[&str] = &[
    "settings",
    "accounts",
    "modules",
    "uninstalled_modules",
    "module_tables",
];

fn sanitize_module_prefix(module_id: &str) -> Result<String, StorageError> {
    let trimmed = module_id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(StorageError::Database(format!(
            "Invalid module_id '{module_id}' for gateway table namespace"
        )));
    }
    Ok(trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect())
}

fn validate_sql_ident(ident: &str, kind: &str) -> Result<String, StorageError> {
    let trimmed = ident.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 48
        && trimmed
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase())
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if !valid {
        return Err(StorageError::Database(format!(
            "Invalid {kind} identifier '{ident}': must match ^[a-z][a-z0-9_]{{0,47}}$"
        )));
    }
    Ok(trimmed.to_string())
}

fn normalize_col_type(raw: &str) -> Result<&'static str, StorageError> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "" | "TEXT" | "VARCHAR" | "STRING" => Ok("TEXT"),
        "INTEGER" | "INT" | "BIGINT" | "BOOLEAN" | "BOOL" => Ok("INTEGER"),
        "REAL" | "FLOAT" | "DOUBLE" => Ok("REAL"),
        "BLOB" => Ok("BLOB"),
        other => Err(StorageError::Database(format!(
            "Unsupported column type '{other}'; expected TEXT, INTEGER, REAL, or BLOB"
        ))),
    }
}

/// Computes the deterministic physical SQLite table name (`mod_<module>__<table>`).
pub fn physical_module_table_name(
    module_id: &str,
    table_name: &str,
) -> Result<String, StorageError> {
    let mod_slug = sanitize_module_prefix(module_id)?;
    let tbl_slug = validate_sql_ident(table_name, "table")?;
    if RESERVED_CORE_TABLES.contains(&tbl_slug.as_str()) && mod_slug.is_empty() {
        return Err(StorageError::Database("Reserved core table name".into()));
    }
    Ok(format!("mod_{mod_slug}__{tbl_slug}"))
}

/// Initializes the `module_tables` registry metadata table in `gateway.db`.
pub(super) fn init_module_tables_schema(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS module_tables (
            module_id TEXT NOT NULL,
            table_name TEXT NOT NULL,
            physical_table TEXT NOT NULL UNIQUE,
            columns_json TEXT NOT NULL,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (module_id, table_name)
        );
        CREATE INDEX IF NOT EXISTS idx_module_tables_module ON module_tables(module_id);",
    )?;
    Ok(())
}

fn normalize_columns(def: &ModuleTableDefinition) -> Result<Vec<ModuleTableColumn>, StorageError> {
    if def.columns.is_empty() {
        return Ok(vec![
            ModuleTableColumn {
                name: "key".to_string(),
                col_type: "TEXT".to_string(),
                primary_key: true,
                not_null: true,
            },
            ModuleTableColumn {
                name: "value_json".to_string(),
                col_type: "TEXT".to_string(),
                primary_key: false,
                not_null: true,
            },
            ModuleTableColumn {
                name: "updated_at".to_string(),
                col_type: "TEXT".to_string(),
                primary_key: false,
                not_null: false,
            },
        ]);
    }

    let mut normalized = Vec::with_capacity(def.columns.len());
    let mut seen = std::collections::HashSet::with_capacity(def.columns.len());
    let mut pk_count = 0usize;
    for col in &def.columns {
        let name = validate_sql_ident(&col.name, "column")?;
        if !seen.insert(name.clone()) {
            return Err(StorageError::Database(format!(
                "Duplicate column '{name}' in table '{}'",
                def.name
            )));
        }
        let col_type = normalize_col_type(&col.col_type)?.to_string();
        if col.primary_key {
            pk_count += 1;
        }
        normalized.push(ModuleTableColumn {
            name,
            col_type,
            primary_key: col.primary_key,
            not_null: col.not_null,
        });
    }
    if pk_count > 1 {
        return Err(StorageError::Database(format!(
            "Table '{}' must specify at most one primary_key column",
            def.name
        )));
    }
    Ok(normalized)
}

pub(super) fn ensure_module_table_conn(
    conn: &Connection,
    module_id: &str,
    def: &ModuleTableDefinition,
) -> Result<String, StorageError> {
    let tbl_slug = validate_sql_ident(&def.name, "table")?;
    let physical = physical_module_table_name(module_id, &tbl_slug)?;
    let cols = normalize_columns(def)?;

    let mut ddl_parts = Vec::with_capacity(cols.len());
    for col in &cols {
        let mut part = format!("\"{}\" {}", col.name, col.col_type);
        if col.primary_key {
            part.push_str(" PRIMARY KEY");
        } else if col.not_null {
            part.push_str(" NOT NULL");
        }
        ddl_parts.push(part);
    }

    let create_sql = format!(
        "CREATE TABLE IF NOT EXISTS \"{}\" ({})",
        physical,
        ddl_parts.join(", ")
    );
    conn.execute_batch(&create_sql)?;

    let cols_json = serde_json::to_string(&cols)?;
    conn.execute(
        "INSERT INTO module_tables (module_id, table_name, physical_table, columns_json)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(module_id, table_name) DO UPDATE SET
            columns_json = excluded.columns_json",
        params![module_id.trim(), tbl_slug, physical, cols_json],
    )?;
    Ok(physical)
}

fn load_table_meta(
    conn: &Connection,
    module_id: &str,
    table_name: &str,
) -> Result<(String, Vec<ModuleTableColumn>), StorageError> {
    let tbl_slug = validate_sql_ident(table_name, "table")?;
    let row: Result<(String, String), _> = conn.query_row(
        "SELECT physical_table, columns_json FROM module_tables WHERE module_id = ?1 AND table_name = ?2",
        params![module_id.trim(), tbl_slug],
        |r| Ok((r.get(0)?, r.get(1)?)),
    );
    match row {
        Ok((physical, cols_json)) => {
            let cols: Vec<ModuleTableColumn> = serde_json::from_str(&cols_json)?;
            Ok((physical, cols))
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            Err(StorageError::NotFound(format!("{module_id}.{table_name}")))
        }
        Err(e) => Err(StorageError::Database(e.to_string())),
    }
}

pub(super) fn list_module_tables_conn(
    conn: &Connection,
    module_id: Option<&str>,
) -> Result<Vec<ModuleTableInfo>, StorageError> {
    let sql = if module_id.is_some() {
        "SELECT module_id, table_name, physical_table, columns_json, created_at
         FROM module_tables WHERE module_id = ?1 ORDER BY module_id ASC, table_name ASC"
    } else {
        "SELECT module_id, table_name, physical_table, columns_json, created_at
         FROM module_tables ORDER BY module_id ASC, table_name ASC"
    };
    let mut stmt = conn.prepare(sql)?;
    let mapped = if let Some(mid) = module_id {
        stmt.query_map(params![mid.trim()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
    } else {
        stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
    };

    let mut out = Vec::with_capacity(mapped.len());
    for (mid, tname, physical, cols_json, created_at) in mapped {
        let columns: Vec<ModuleTableColumn> = serde_json::from_str(&cols_json).unwrap_or_default();
        out.push(ModuleTableInfo {
            module_id: mid,
            table_name: tname,
            physical_table: physical,
            columns,
            row_count: 0,
            created_at,
        });
    }

    // Batch row counts in a single UNION ALL query per chunk instead of N separate COUNT(*) roundtrips.
    for chunk in out.chunks_mut(32) {
        let union_sql: String = chunk
            .iter()
            .enumerate()
            .map(|(idx, info)| {
                format!(
                    "SELECT {idx} AS idx, COUNT(*) AS cnt FROM \"{}\"",
                    info.physical_table
                )
            })
            .collect::<Vec<_>>()
            .join(" UNION ALL ");
        if let Ok(mut count_stmt) = conn.prepare(&union_sql) {
            if let Ok(rows) =
                count_stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            {
                for (raw_idx, cnt) in rows.flatten() {
                    if let Ok(idx) = usize::try_from(raw_idx) {
                        if let Some(item) = chunk.get_mut(idx) {
                            item.row_count = usize::try_from(cnt.max(0)).unwrap_or(0);
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}

fn json_to_sql_value(val: &serde_json::Value) -> SqlValue {
    match val {
        serde_json::Value::Null => SqlValue::Null,
        serde_json::Value::Bool(b) => SqlValue::Integer(if *b { 1 } else { 0 }),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                SqlValue::Integer(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u)
                    .map(SqlValue::Integer)
                    .unwrap_or_else(|_| SqlValue::Text(u.to_string()))
            } else {
                SqlValue::Real(n.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(s) => SqlValue::Text(s.clone()),
        other => SqlValue::Text(other.to_string()),
    }
}

fn sql_ref_to_json(val: ValueRef<'_>) -> serde_json::Value {
    match val {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(i) => serde_json::json!(i),
        ValueRef::Real(f) => serde_json::json!(f),
        ValueRef::Text(b) => serde_json::Value::String(String::from_utf8_lossy(b).into_owned()),
        ValueRef::Blob(b) => {
            serde_json::Value::String(base64::engine::general_purpose::STANDARD.encode(b))
        }
    }
}

pub(super) fn upsert_module_row_conn(
    conn: &Connection,
    module_id: &str,
    table_name: &str,
    row: &serde_json::Value,
) -> Result<(), StorageError> {
    let obj = row.as_object().ok_or_else(|| {
        StorageError::Serialization("Module table row must be a JSON object".into())
    })?;
    if obj.is_empty() {
        return Err(StorageError::Serialization(
            "Module table row cannot be empty".into(),
        ));
    }

    let (physical, cols) = load_table_meta(conn, module_id, table_name)?;
    let valid_cols: std::collections::HashSet<&str> =
        cols.iter().map(|c| c.name.as_str()).collect();
    let pk_col = cols.iter().find(|c| c.primary_key).map(|c| c.name.as_str());

    let mut col_names = Vec::with_capacity(obj.len());
    let mut sql_vals = Vec::with_capacity(obj.len());
    let mut placeholders = Vec::with_capacity(obj.len());

    for (idx, (k, v)) in obj.iter().enumerate() {
        let ident = validate_sql_ident(k, "column")?;
        if !valid_cols.contains(ident.as_str()) {
            return Err(StorageError::Database(format!(
                "Unknown column '{ident}' on table '{module_id}.{table_name}'"
            )));
        }
        col_names.push(format!("\"{ident}\""));
        placeholders.push(format!("?{}", idx + 1));
        sql_vals.push(json_to_sql_value(v));
    }

    let sql = if let Some(pk) = pk_col.filter(|p| obj.contains_key(*p)) {
        let updates: Vec<String> = obj
            .keys()
            .filter(|k| k.as_str() != pk)
            .map(|k| format!("\"{k}\" = excluded.\"{k}\""))
            .collect();
        if updates.is_empty() {
            format!(
                "INSERT OR IGNORE INTO \"{}\" ({}) VALUES ({})",
                physical,
                col_names.join(", "),
                placeholders.join(", ")
            )
        } else {
            format!(
                "INSERT INTO \"{}\" ({}) VALUES ({}) ON CONFLICT(\"{}\") DO UPDATE SET {}",
                physical,
                col_names.join(", "),
                placeholders.join(", "),
                pk,
                updates.join(", ")
            )
        }
    } else {
        format!(
            "INSERT INTO \"{}\" ({}) VALUES ({})",
            physical,
            col_names.join(", "),
            placeholders.join(", ")
        )
    };

    conn.execute(&sql, params_from_iter(sql_vals.iter()))?;
    Ok(())
}

pub(super) fn query_module_rows_conn(
    conn: &Connection,
    module_id: &str,
    table_name: &str,
    limit: usize,
) -> Result<Vec<serde_json::Value>, StorageError> {
    let (physical, cols) = load_table_meta(conn, module_id, table_name)?;
    let bounded = limit.clamp(1, 500) as i64;
    let select_cols: Vec<String> = cols.iter().map(|c| format!("\"{}\"", c.name)).collect();
    let sql = format!(
        "SELECT {} FROM \"{}\" ORDER BY rowid DESC LIMIT ?1",
        select_cols.join(", "),
        physical
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params![bounded])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let mut map = serde_json::Map::with_capacity(cols.len());
        for (idx, col) in cols.iter().enumerate() {
            let val = row.get_ref(idx)?;
            map.insert(col.name.clone(), sql_ref_to_json(val));
        }
        out.push(serde_json::Value::Object(map));
    }
    Ok(out)
}

pub(super) fn delete_module_rows_conn(
    conn: &Connection,
    module_id: &str,
    table_name: &str,
    key_col: Option<&str>,
    key_val: Option<&str>,
) -> Result<usize, StorageError> {
    let (physical, cols) = load_table_meta(conn, module_id, table_name)?;
    let deleted = match (key_col, key_val) {
        (Some(col), Some(val)) => {
            let ident = validate_sql_ident(col, "column")?;
            if !cols.iter().any(|c| c.name == ident) {
                return Err(StorageError::Database(format!(
                    "Unknown column '{ident}' on table '{module_id}.{table_name}'"
                )));
            }
            let sql = format!("DELETE FROM \"{physical}\" WHERE \"{ident}\" = ?1");
            conn.execute(&sql, params![val])?
        }
        (None, None) => {
            let sql = format!("DELETE FROM \"{physical}\"");
            conn.execute(&sql, [])?
        }
        _ => {
            return Err(StorageError::Serialization(
                "Both key_col and key_val must be provided together".into(),
            ));
        }
    };
    Ok(deleted)
}

pub(super) fn provision_declared_tables_conn(
    conn: &Connection,
    manifest: &PersonalManifest,
) -> Result<(), StorageError> {
    let Some(ref db_schema) = manifest.database else {
        return Ok(());
    };
    for tbl in &db_schema.tables {
        ensure_module_table_conn(conn, &manifest.id, tbl)?;
    }
    Ok(())
}

impl SqliteStorage {
    /// Provisions any tables declared in `manifest.database` inside `gateway.db`.
    pub fn provision_declared_tables(
        &self,
        manifest: &PersonalManifest,
    ) -> Result<(), StorageError> {
        if manifest.database.is_none() {
            return Ok(());
        }
        let conn = self
            .conn
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))?;
        provision_declared_tables_conn(&conn, manifest)
    }
}
