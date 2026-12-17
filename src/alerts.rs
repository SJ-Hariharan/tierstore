//! Operational alerts with deduplication and rate-limited macOS notifications.
//!
//! Used when an error needs human intervention (expired cloud OAuth token, exhausted quota,
//! persistent pressure target shortfall) rather than silent retries.

use crate::engine::Engine;
use crate::util::now;
use anyhow::Result;
use rusqlite::{params, OptionalExtension};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct Alert {
    pub id: String,
    pub kind: String,
    pub severity: String,
    pub message: String,
    pub next_action: String,
    pub detail: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub resolved_at: Option<i64>,
}

/// Raise or refresh an active alert of `kind`. Deduplicates unresolved alerts of the same kind
/// and rate-limits macOS notifications to at most once every 6 hours per kind.
pub fn raise(e: &Engine, kind: &str, severity: &str, message: &str, next_action: &str, detail: Option<&str>) -> Result<String> {
    let t = now();
    let id = {
        let mut db = e.db();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing: Option<String> =
            tx.query_row("SELECT id FROM alerts WHERE kind=?1 AND resolved_at IS NULL ORDER BY created_at DESC LIMIT 1", [kind], |r| r.get(0)).optional()?;
        let id = if let Some(id) = existing {
            tx.execute(
                "UPDATE alerts SET severity=?1, message=?2, next_action=?3, detail=COALESCE(?4, detail), updated_at=?5 WHERE id=?6",
                params![severity, message, next_action, detail, t, id],
            )?;
            id
        } else {
            let id = crate::util::rand_id();
            tx.execute(
                "INSERT INTO alerts(id, kind, severity, message, next_action, detail, created_at, updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?7)",
                params![id, kind, severity, message, next_action, detail, t],
            )?;
            crate::journal::log(
                &tx,
                &e.actor,
                "alert_raised",
                None,
                None,
                serde_json::json!({"alert_id": id, "kind": kind, "severity": severity, "message": message}),
            )?;
            id
        };
        tx.commit()?;
        id
    };
    maybe_notify(e, kind, severity, message);
    Ok(id)
}

/// Resolve all active alerts of `kind`. Returns the number of alerts resolved.
pub fn resolve(e: &Engine, kind: &str) -> Result<u64> {
    let t = now();
    let n = {
        let db = e.db();
        let n = db.execute("UPDATE alerts SET resolved_at=?1, updated_at=?1 WHERE kind=?2 AND resolved_at IS NULL", params![t, kind])? as u64;
        if n > 0 {
            crate::journal::log(&db, &e.actor, "alert_resolved", None, None, serde_json::json!({"kind": kind, "count": n}))?;
        }
        n
    };
    Ok(n)
}

pub fn active(e: &Engine) -> Result<Vec<Alert>> {
    list(e, false, 50)
}

pub fn list(e: &Engine, include_resolved: bool, limit: i64) -> Result<Vec<Alert>> {
    let db = e.db();
    let sql = if include_resolved {
        "SELECT id,kind,severity,message,next_action,detail,created_at,updated_at,resolved_at FROM alerts ORDER BY (resolved_at IS NOT NULL) ASC, updated_at DESC LIMIT ?1"
    } else {
        "SELECT id,kind,severity,message,next_action,detail,created_at,updated_at,resolved_at FROM alerts WHERE resolved_at IS NULL ORDER BY updated_at DESC LIMIT ?1"
    };
    let mut st = db.prepare(sql)?;
    let v = st
        .query_map([limit], |r| {
            Ok(Alert {
                id: r.get(0)?,
                kind: r.get(1)?,
                severity: r.get(2)?,
                message: r.get(3)?,
                next_action: r.get(4)?,
                detail: r.get(5)?,
                created_at: r.get(6)?,
                updated_at: r.get(7)?,
                resolved_at: r.get(8)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(v)
}

fn maybe_notify(e: &Engine, kind: &str, severity: &str, message: &str) {
    if !e.cfg.approvals.notify || !cfg!(target_os = "macos") {
        return;
    }
    let key = format!("alert_notified_{kind}");
    let t = now();
    let should = {
        let db = e.db();
        let last = crate::db::kv_get(&db, &key).ok().flatten().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
        if t - last >= 6 * 3600 {
            let _ = crate::db::kv_set(&db, &key, &t.to_string());
            true
        } else {
            false
        }
    };
    if !should {
        return;
    }
    let clean: String = message.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | ':' | '-' | '_' | '.' | '/' | '(' | ')')).take(140).collect();
    let title: String =
        format!("Tierstore ({severity}): {kind}").chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | ':' | '-' | '_' | '(' | ')')).collect();
    let script = format!("display notification \"{}\" with title \"{}\"", clean.replace(['"', '\\'], ""), title.replace(['"', '\\'], ""));
    let _ = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}
