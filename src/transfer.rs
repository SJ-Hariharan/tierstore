//! Persistent transfer queue. Rows are claimed atomically (`UPDATE … WHERE state='queued'`), so
//! any number of processes can run workers without double-processing. Retries use exponential
//! backoff with jitter; pause/cancel are requested through the row and honoured within ~1 s.
//! An interrupted transfer restarts from byte zero (we never claim byte-level resume).

use crate::backend::{self, Ctl, ErrKind};
use crate::engine::Engine;
use crate::util::now;
use anyhow::Result;
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Instant;

#[derive(Debug, Serialize)]
pub struct Transfer {
    pub id: String,
    pub kind: String,
    pub artifact_id: String,
    pub path: String,
    pub bytes_total: u64,
    pub bytes_done: u64,
    pub state: String,
    pub attempts: i64,
    pub next_attempt_at: i64,
    pub error: Option<String>,
    pub dedup: bool,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
    pub throughput_bps: Option<u64>,
}

pub fn list(e: &Engine, state: Option<&str>, limit: i64) -> Result<Vec<Transfer>> {
    let db = e.db();
    let mut st = db.prepare(
        "SELECT id,kind,artifact_id,path,bytes_total,bytes_done,state,attempts,next_attempt_at,error,dedup,created_at,started_at,updated_at,finished_at
         FROM transfers WHERE (?1 IS NULL OR state=?1) ORDER BY CASE state WHEN 'running' THEN 0 WHEN 'queued' THEN 1 WHEN 'paused' THEN 2 ELSE 3 END, updated_at DESC LIMIT ?2",
    )?;
    let v = st
        .query_map(params![state, limit], |r| {
            let started: Option<i64> = r.get(12)?;
            let updated: i64 = r.get(13)?;
            let done: i64 = r.get(5)?;
            let finished: Option<i64> = r.get(14)?;
            let end = finished.unwrap_or(updated);
            let thr = started.and_then(|s| if end > s && done > 0 { Some((done / (end - s)) as u64) } else { None });
            Ok(Transfer {
                id: r.get(0)?,
                kind: r.get(1)?,
                artifact_id: r.get(2)?,
                path: r.get(3)?,
                bytes_total: r.get::<_, i64>(4)? as u64,
                bytes_done: done as u64,
                state: r.get(6)?,
                attempts: r.get(7)?,
                next_attempt_at: r.get(8)?,
                error: r.get(9)?,
                dedup: r.get::<_, i64>(10)? != 0,
                created_at: r.get(11)?,
                started_at: started,
                updated_at: updated,
                finished_at: finished,
                throughput_bps: thr,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(v)
}

pub fn cloud_block_info(e: &Engine) -> Option<serde_json::Value> {
    crate::db::kv_get(&e.db(), "cloud_blocked").ok().flatten().and_then(|s| serde_json::from_str(&s).ok())
}

pub fn is_cloud_blocked(e: &Engine) -> bool {
    cloud_block_info(e).is_some()
}

pub fn clear_cloud_block(e: &Engine) -> Result<bool> {
    let prev_kind = cloud_block_info(e).and_then(|v| v["kind"].as_str().map(String::from));
    let had = {
        let db = e.db();
        let n = db.execute("DELETE FROM kv WHERE key='cloud_blocked'", [])?;
        if n > 0 {
            db.execute("UPDATE transfers SET next_attempt_at=0 WHERE kind='upload' AND state='queued'", [])?;
        }
        n > 0
    };
    match prev_kind.as_deref() {
        Some("auth") => {
            let _ = crate::alerts::resolve(e, "cloud_auth");
        }
        Some("quota") => {
            let _ = crate::alerts::resolve(e, "cloud_quota");
        }
        _ => {
            let _ = crate::alerts::resolve(e, "cloud_auth");
            let _ = crate::alerts::resolve(e, "cloud_quota");
        }
    }
    if had {
        e.log("cloud_block_cleared", None, None, serde_json::json!({"kind": prev_kind}));
    }
    Ok(had)
}

/// Probe cloud health appropriate to the active block kind and clear only when verified healthy.
/// An `auth` block checks `backend.check()`; a `quota` block requires `backend.capacity()`
/// to confirm free space above `budgets.cloud_min_free_bytes`.
pub fn probe_and_clear_cloud_block(e: &Engine) -> Result<bool> {
    let Some(info) = cloud_block_info(e) else {
        return Ok(false);
    };
    let Some(b) = e.backend.as_ref() else {
        return Ok(false);
    };
    match info["kind"].as_str() {
        Some("auth") => {
            if b.check().is_ok() {
                return clear_cloud_block(e);
            }
        }
        Some("quota") => {
            // Quota blocks can come from storage exhaustion OR daily upload limits (where `about`
            // still reports free space). Enforce a 1-hour cooldown before auto-probing, and
            // require `capacity()` to confirm free space above `budgets.cloud_min_free_bytes`.
            let since = info["since"].as_i64().unwrap_or_else(now);
            if now().saturating_sub(since) >= 3600 {
                if let Ok(cap) = b.capacity() {
                    if cap.free.map(|free| free > e.cfg.budgets.cloud_min_free_bytes).unwrap_or(false) {
                        return clear_cloud_block(e);
                    }
                }
            }
        }
        _ => {
            if b.check().is_ok() {
                return clear_cloud_block(e);
            }
        }
    }
    Ok(false)
}

pub fn global_paused(e: &Engine) -> bool {
    crate::db::kv_get(&e.db(), "transfers_paused").ok().flatten().as_deref() == Some("1")
}

pub fn set_global_pause(e: &Engine, paused: bool) -> Result<()> {
    crate::db::kv_set(&e.db(), "transfers_paused", if paused { "1" } else { "0" })?;
    e.log(if paused { "transfers_paused" } else { "transfers_resumed" }, None, None, serde_json::json!({}));
    Ok(())
}

/// pause | resume | cancel | retry one transfer.
pub fn control(e: &Engine, id: &str, op: &str) -> Result<String> {
    if op == "retry" {
        let _ = probe_and_clear_cloud_block(e);
    }
    let db = e.db();
    let (st, aid): (String, String) = db.query_row("SELECT state, artifact_id FROM transfers WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let t = now();
    let new = match (op, st.as_str()) {
        ("pause", "queued") => {
            db.execute("UPDATE transfers SET state='paused', updated_at=?1 WHERE id=?2", params![t, id])?;
            "paused"
        }
        ("pause", "running") => {
            db.execute("UPDATE transfers SET control='pause', updated_at=?1 WHERE id=?2", params![t, id])?;
            "pausing"
        }
        // A queued transfer waiting out its backoff (e.g. the network was down): retry = due now.
        ("resume", "paused") | ("retry", "failed") | ("retry", "queued") => {
            db.execute("UPDATE transfers SET state='queued', next_attempt_at=0, control=NULL, error=NULL, updated_at=?1 WHERE id=?2", params![t, id])?;
            db.execute(
                "UPDATE artifacts SET state='queued', error=NULL, updated_at=?1 WHERE id=?2 AND state IN ('failed','uploading','queued')",
                params![t, aid],
            )?;
            "queued"
        }
        ("cancel", "queued") | ("cancel", "paused") | ("cancel", "failed") => {
            db.execute("UPDATE transfers SET state='cancelled', finished_at=?1, updated_at=?1 WHERE id=?2", params![t, id])?;
            db.execute("UPDATE artifacts SET state='cancelled', updated_at=?1 WHERE id=?2 AND state IN ('queued','uploading','failed')", params![t, aid])?;
            "cancelled"
        }
        ("cancel", "running") => {
            db.execute("UPDATE transfers SET control='cancel', updated_at=?1 WHERE id=?2", params![t, id])?;
            "cancelling"
        }
        _ => anyhow::bail!("cannot {op} a {st} transfer"),
    };
    crate::journal::log(&db, &e.actor, &format!("transfer_{op}"), None, Some(&aid), serde_json::json!({"transfer": id}))?;
    Ok(new.into())
}

/// Claim the next due upload. Returns its id.
fn claim(e: &Engine) -> Result<Option<String>> {
    if global_paused(e) || is_cloud_blocked(e) {
        return Ok(None);
    }
    let db = e.db();
    let t = now();
    let id: Option<String> = db
        .query_row(
            "UPDATE transfers SET state='running', worker_pid=?1, attempts=attempts+1, started_at=?2, updated_at=?2, bytes_done=0, control=NULL
             WHERE id = (SELECT id FROM transfers WHERE kind='upload' AND state='queued' AND next_attempt_at <= ?2 ORDER BY next_attempt_at, created_at LIMIT 1)
             AND state='queued' RETURNING id",
            params![std::process::id() as i64, t],
            |r| r.get(0),
        )
        .optional()?;
    Ok(id)
}

fn backoff_secs(attempts: i64) -> i64 {
    let base = 5i64.saturating_mul(1i64 << attempts.clamp(0, 10));
    let mut j = [0u8; 2];
    let _ = getrandom::getrandom(&mut j);
    base.min(3600) + (u16::from_le_bytes(j) % 10) as i64
}

/// Run one claimed upload to completion or failure, updating the row.
fn run_one(e: &Engine, id: &str) -> Result<()> {
    let cancel = AtomicBool::new(false);
    let last = Mutex::new((Instant::now(), 0u64));
    let progress = |n: u64| {
        let mut g = last.lock().unwrap_or_else(|p| p.into_inner());
        if g.0.elapsed().as_millis() < 500 {
            g.1 = n;
            return;
        }
        g.0 = Instant::now();
        g.1 = n;
        let db = e.db();
        let _ = db.execute("UPDATE transfers SET bytes_done=?1, updated_at=?2 WHERE id=?3", params![n as i64, now(), id]);
        let c: Option<String> = db.query_row("SELECT control FROM transfers WHERE id=?1", [id], |r| r.get(0)).optional().ok().flatten().flatten();
        if c.is_some() || crate::db::kv_get(&db, "transfers_paused").ok().flatten().as_deref() == Some("1") {
            cancel.store(true, Ordering::Relaxed);
        }
    };
    let ctl = Ctl { progress: &progress, cancel: &cancel, bwlimit_bps: e.cfg.transfers.upload_kbps * 1024 };
    let t0 = Instant::now();
    let res = crate::archive::process_upload(e, id, &ctl);
    settle(e, id, res, t0)
}

/// Run one claimed bundle (several member transfers) and settle every member's row.
fn run_bundle(e: &Engine, ids: &[String]) -> Result<()> {
    let cancel = AtomicBool::new(false);
    let last = Mutex::new(Instant::now());
    let first = ids[0].clone();
    let progress = |n: u64| {
        let mut g = last.lock().unwrap_or_else(|p| p.into_inner());
        if g.elapsed().as_millis() < 500 {
            return;
        }
        *g = Instant::now();
        let db = e.db();
        let _ = db.execute("UPDATE transfers SET bytes_done=?1, updated_at=?2 WHERE id=?3", params![n as i64, now(), first]);
        let ctl_set = ids.iter().any(|id| {
            db.query_row("SELECT control FROM transfers WHERE id=?1", [id], |r| r.get::<_, Option<String>>(0)).optional().ok().flatten().flatten().is_some()
        });
        if ctl_set || crate::db::kv_get(&db, "transfers_paused").ok().flatten().as_deref() == Some("1") {
            cancel.store(true, Ordering::Relaxed);
        }
    };
    let ctl = Ctl { progress: &progress, cancel: &cancel, bwlimit_bps: e.cfg.transfers.upload_kbps * 1024 };
    let t0 = Instant::now();
    let mut first_err: Option<anyhow::Error> = None;
    for (id, res) in crate::bundle::process(e, ids, &ctl) {
        if let Err(err) = settle(e, &id, res, t0) {
            if first_err.is_none() {
                first_err = Some(err);
            }
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

/// Record the outcome of one upload transfer: done, or back to the queue with backoff, or failed.
fn settle(e: &Engine, id: &str, res: Result<()>, t0: Instant) -> Result<()> {
    let db = e.db();
    let t = now();
    match res {
        Ok(()) => {
            db.execute(
                "UPDATE transfers SET state='done', bytes_done=CASE WHEN dedup=1 THEN 0 ELSE bytes_total END, finished_at=?1, updated_at=?1, error=NULL, control=NULL WHERE id=?2",
                params![t, id],
            )?;
            crate::failpoint::hit("transfer.after_done")?;
            let (bytes, dedup): (i64, i64) = db.query_row("SELECT bytes_total, dedup FROM transfers WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let secs = t0.elapsed().as_secs_f64();
            if dedup == 0 && bytes > 4 << 20 && secs > 0.5 {
                let bps = (bytes as f64 / secs) as u64;
                let prev = crate::db::kv_get(&db, "upload_bps").ok().flatten().and_then(|s| s.parse::<u64>().ok()).unwrap_or(bps);
                crate::db::kv_set(&db, "upload_bps", &((prev * 7 + bps * 3) / 10).to_string())?;
            }
        }
        Err(err) => {
            let kind = backend::kind_of(&err);
            let control: Option<String> = db.query_row("SELECT control FROM transfers WHERE id=?1", [id], |r| r.get(0)).optional()?.flatten();
            let (attempts, aid): (i64, String) =
                db.query_row("SELECT attempts, artifact_id FROM transfers WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let msg = format!("{err:#}");
            if kind == Some(ErrKind::Cancelled) {
                let st = match control.as_deref() {
                    Some("cancel") => "cancelled",
                    Some("pause") => "paused",
                    _ => "queued", // global pause: back to the queue
                };
                db.execute("UPDATE transfers SET state=?1, control=NULL, updated_at=?2, attempts=MAX(attempts-1,0) WHERE id=?3", params![st, t, id])?;
                let ast = if st == "cancelled" { "cancelled" } else { "queued" };
                db.execute("UPDATE artifacts SET state=?1, updated_at=?2 WHERE id=?3 AND state IN ('uploading','queued')", params![ast, t, aid])?;
            } else if matches!(kind, Some(ErrKind::Auth) | Some(ErrKind::Quota)) {
                let (alert_kind, block_kind, next_action) = if kind == Some(ErrKind::Auth) {
                    (
                        "cloud_auth",
                        "auth",
                        "cloud authentication expired or was revoked; run `rclone config reconnect <remote>:`, then run `tier resume` or wait for automatic probe",
                    )
                } else {
                    ("cloud_quota", "quota", "cloud storage or daily upload quota exhausted; free space or wait for reset, then run `tier transfers retry`")
                };
                // Circuit-breaker: stop retrying until resolved, preserve attempts, raise deduplicated alert.
                let next = t + 3600;
                db.execute(
                    "UPDATE transfers SET state='queued', attempts=MAX(attempts-1,0), error=?1, next_attempt_at=?2, updated_at=?3 WHERE id=?4",
                    params![msg, next, t, id],
                )?;
                db.execute("UPDATE artifacts SET state='queued', error=?1, updated_at=?2 WHERE id=?3 AND state='uploading'", params![msg, t, aid])?;
                let block = serde_json::json!({"kind": block_kind, "message": msg, "since": t, "next_action": next_action});
                let _ = crate::db::kv_set(&db, "cloud_blocked", &block.to_string());
                drop(db);
                let _ = crate::alerts::raise(e, alert_kind, "critical", &msg, next_action, Some(&aid));
                let db = e.db();
                crate::journal::log(
                    &db,
                    &e.actor,
                    "transfer_error",
                    None,
                    Some(&aid),
                    serde_json::json!({"transfer": id, "kind": format!("{kind:?}"), "circuit_breaker": true, "error": msg}),
                )?;
                return Ok(());
            } else if kind == Some(ErrKind::Fatal) || attempts >= e.cfg.transfers.max_attempts as i64 {
                db.execute("UPDATE transfers SET state='failed', error=?1, finished_at=?2, updated_at=?2 WHERE id=?3", params![msg, t, id])?;
                db.execute(
                    "UPDATE artifacts SET state=CASE WHEN state IN ('uploading','queued') THEN 'failed' ELSE state END, error=?1, updated_at=?2 WHERE id=?3",
                    params![msg, t, aid],
                )?;
            } else {
                let next = t + backoff_secs(attempts);
                db.execute("UPDATE transfers SET state='queued', error=?1, next_attempt_at=?2, updated_at=?3 WHERE id=?4", params![msg, next, t, id])?;
                db.execute("UPDATE artifacts SET state='queued', error=?1, updated_at=?2 WHERE id=?3 AND state='uploading'", params![msg, t, aid])?;
            }
            crate::journal::log(
                &db,
                &e.actor,
                "transfer_error",
                None,
                Some(&aid),
                serde_json::json!({"transfer": id, "kind": format!("{kind:?}"), "error": msg}),
            )?;
        }
    }
    Ok(())
}

/// Process due uploads until none are left (or `stop` is set). Returns how many ran.
pub fn drain(e: &Engine, stop: &AtomicBool) -> Result<u64> {
    let mut n = 0;
    while !stop.load(Ordering::Relaxed) {
        let batch = crate::bundle::claim(e)?;
        if !batch.is_empty() {
            if batch.len() as u64 >= e.cfg.archive.bundle_min_files.max(2) {
                run_bundle(e, &batch)?;
            } else {
                for id in &batch {
                    run_one(e, id)?;
                }
            }
            n += batch.len() as u64;
            continue;
        }
        match claim(e)? {
            Some(id) => {
                run_one(e, &id)?;
                n += 1;
            }
            None => break,
        }
    }
    Ok(n)
}

/// Run `concurrency` workers until the queue has nothing due.
pub fn drain_parallel(e: &Engine, concurrency: usize, stop: &AtomicBool) -> Result<u64> {
    let total = std::sync::atomic::AtomicU64::new(0);
    std::thread::scope(|s| {
        for _ in 0..concurrency.max(1) {
            s.spawn(|| {
                if let Ok(n) = drain(e, stop) {
                    total.fetch_add(n, Ordering::Relaxed);
                }
            });
        }
    });
    Ok(total.load(Ordering::Relaxed))
}

/// Seconds until the next queued transfer is due (None if the queue is empty).
pub fn next_due_in(e: &Engine) -> Result<Option<i64>> {
    let v: Option<i64> = e.db().query_row("SELECT MIN(next_attempt_at) FROM transfers WHERE kind='upload' AND state='queued'", [], |r| r.get(0))?;
    Ok(v.map(|t| (t - now()).max(0)))
}
