//! Append-only audit journal. Paths are recorded (the user's own machine, needed for recovery);
//! file contents and credentials never are.

use anyhow::Result;
use rusqlite::{params, Connection};
use serde::Serialize;

pub fn log(conn: &Connection, actor: &str, op: &str, path: Option<&str>, artifact: Option<&str>, detail: serde_json::Value) -> Result<()> {
    conn.execute(
        "INSERT INTO journal(ts, actor, op, path, artifact_id, detail) VALUES(?1,?2,?3,?4,?5,?6)",
        params![crate::util::now(), actor, op, path, artifact, detail.to_string()],
    )?;
    Ok(())
}

/// Operations that change how many bytes sit under the managed roots: after one, the cached
/// managed-usage measurement is stale (agents would otherwise see an old budget state).
pub const MOVES_BYTES: &[&str] = &["restored", "restored_copy", "evict_quarantined", "purged", "cleaned", "cleanup_purged", "cleanup_undone"];

pub fn bytes_moved(conn: &Connection, op: &str) {
    if MOVES_BYTES.contains(&op) {
        let _ = conn.execute("DELETE FROM kv WHERE key='managed_usage'", []);
    }
}

#[derive(Debug, Serialize)]
pub struct Entry {
    pub id: i64,
    pub ts: i64,
    pub actor: String,
    pub op: String,
    pub path: Option<String>,
    pub artifact_id: Option<String>,
    pub detail: serde_json::Value,
}

pub fn recent(conn: &Connection, limit: i64, actor_prefix: Option<&str>) -> Result<Vec<Entry>> {
    let like = format!("{}%", actor_prefix.unwrap_or(""));
    let mut st = conn.prepare("SELECT id, ts, actor, op, path, artifact_id, detail FROM journal WHERE actor LIKE ?1 ORDER BY id DESC LIMIT ?2")?;
    let rows = st.query_map(params![like, limit], |r| {
        let d: Option<String> = r.get(6)?;
        Ok(Entry {
            id: r.get(0)?,
            ts: r.get(1)?,
            actor: r.get(2)?,
            op: r.get(3)?,
            path: r.get(4)?,
            artifact_id: r.get(5)?,
            detail: d.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(serde_json::Value::Null),
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}
