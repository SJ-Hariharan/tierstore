//! Shared status snapshot used by the CLI, MCP and UI (one source of truth: the database).

use crate::engine::Engine;
use crate::util::now;
use anyhow::Result;
use serde_json::{json, Value};

/// Non-blocking read of cached cloud capacity from SQLite (`<5ms`).
/// Never performs network I/O; use `refresh_cloud_status` when an explicit live probe is requested.
pub fn cloud_status(e: &Engine, _max_age: i64) -> Value {
    let Some(b) = e.backend.as_ref() else {
        return json!({"backend": e.cfg.backend.kind, "available": false, "error": if e.cfg.backend.kind == "none" { "no backend configured" } else { "backend failed to initialise" }});
    };
    if let Ok(Some(s)) = crate::db::kv_get(&e.db(), "cloud_status") {
        if let Ok(mut v) = serde_json::from_str::<Value>(&s) {
            if v["backend"] == b.describe() {
                let age = v["checked_at"].as_i64().map(|t| (now() - t).max(0));
                v["source"] = json!("cached");
                v["age_s"] = json!(age);
                return v;
            }
        }
    }
    json!({
        "backend": b.describe(),
        "available": false,
        "stale": true,
        "error": "cloud status not fetched yet (daemon refreshes in background, or run `tier setup` / `drive_usage(refresh=true)`)",
        "caps": b.caps(),
        "source": "none",
        "age_s": Value::Null
    })
}

/// Explicitly probe the configured cloud backend and update the SQLite cache.
pub fn refresh_cloud_status(e: &Engine) -> Value {
    let Some(b) = e.backend.as_ref() else {
        return json!({"backend": e.cfg.backend.kind, "available": false, "error": if e.cfg.backend.kind == "none" { "no backend configured" } else { "backend failed to initialise" }});
    };
    let v = match b.capacity() {
        Ok(c) => {
            json!({"backend": b.describe(), "available": true, "total": c.total, "used": c.used, "free": c.free, "caps": b.caps(), "checked_at": now()})
        }
        Err(err) => {
            json!({"backend": b.describe(), "available": false, "error": crate::setup::redact(&format!("{err:#}")), "caps": b.caps(), "checked_at": now()})
        }
    };
    let _ = crate::db::kv_set(&e.db(), "cloud_status", &v.to_string());
    let mut v = v;
    v["source"] = json!("fresh");
    v["age_s"] = json!(0);
    v
}

pub fn daemon_info(e: &Engine) -> Value {
    let p = e.data_dir.join("daemon.json");
    let v: Value = std::fs::read(&p).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or(json!(null));
    let alive = v["pid"].as_i64().map(crate::fsutil::pid_alive).unwrap_or(false);
    let version = if alive { v["version"].clone() } else { Value::Null };
    // A running daemon from an older build keeps serving old code until it is restarted.
    let stale = alive && version.as_str() != Some(crate::VERSION);
    json!({"running": alive, "pid": if alive { v["pid"].clone() } else { Value::Null }, "started_at": if alive { v["started_at"].clone() } else { Value::Null },
           "ui_port": if alive { v["ui_port"].clone() } else { Value::Null }, "version": version, "stale_build": stale,
           "automation": e.cfg.automation.enabled, "pressure_eviction": e.cfg.automation.pressure_eviction})
}

/// Local and cloud budgets in one place: where each stands and how much room is left.
pub fn budgets_json(e: &Engine) -> Result<Value> {
    let vols: Vec<Value> = crate::policy::volumes(e)
        .iter()
        .map(|v| {
            json!({"roots": v.roots, "avail": v.avail, "min_free": v.min_free, "target_free": v.min_free + v.reserved + e.cfg.budgets.hysteresis_bytes,
                   "reserved_by_agents": v.reserved, "pending_purge": v.pending_purge, "under_pressure": v.under_pressure})
        })
        .collect();
    let managed = crate::policy::managed_budget(e, 600)?;
    let ours: i64 = e.db().query_row("SELECT COALESCE(SUM(size),0) FROM objects", [], |r| r.get(0))?;
    let cloud = cloud_status(e, 600);
    let budget = e.cfg.budgets.cloud_budget_bytes;
    let reserve = e.cfg.budgets.cloud_min_free_bytes;
    let by_budget = (budget > 0).then(|| budget.saturating_sub(ours as u64));
    let by_free = cloud["free"].as_u64().map(|f| f.saturating_sub(reserve));
    let headroom = match (by_budget, by_free) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    // (each DB read in its own statement: the connection guard is not re-entrant)
    let paused = crate::archive::automation_paused(e);
    let warning = crate::db::kv_get(&e.db(), "pressure_warning")?;
    Ok(json!({
        "local": {"volumes": vols, "managed_roots": managed},
        "cloud": {"tierstore_bytes": ours, "budget_bytes": budget, "keep_free_bytes": reserve, "provider_total": cloud["total"], "provider_free": cloud["free"],
                  "headroom_bytes": headroom, "over_budget": budget > 0 && ours as u64 > budget},
        "automation": {"enabled": e.cfg.automation.enabled, "pressure_eviction": e.cfg.automation.pressure_eviction,
                       "archive_cold_when_over_budget": e.cfg.automation.archive_cold_when_over_budget,
                       "paused": paused, "min_grace_hours": e.cfg.automation.min_grace_hours,
                       "warning": warning},
    }))
}

pub fn status_json(e: &Engine) -> Result<Value> {
    let roots: Vec<Value> = e.guard.roots().iter().map(|r| json!({"path": r})).collect();
    let probe = e.guard.roots().first().cloned().unwrap_or_else(|| e.data_dir.clone());
    let disk = crate::fsutil::volume_space(&probe).map(|v| json!({"total": v.total, "free": v.free, "avail": v.avail})).unwrap_or(json!(null));
    let db = e.db();
    let (files, logical, alloc): (i64, i64, i64) =
        db.query_row("SELECT COALESCE(SUM(kind='file'),0), COALESCE(SUM(size),0), COALESCE(SUM(alloc_size),0) FROM files", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    let arts: i64 = db.query_row("SELECT COUNT(DISTINCT path) FROM artifacts WHERE state NOT IN ('failed','cancelled','source_changed')", [], |r| r.get(0))?;
    let verified: i64 = db.query_row("SELECT COALESCE(SUM(size),0) FROM objects", [], |r| r.get(0))?;
    let evicted: i64 = db.query_row("SELECT COALESCE(SUM(size),0) FROM artifacts WHERE state='evicted'", [], |r| r.get(0))?;
    let quarantined: i64 =
        db.query_row("SELECT (SELECT COALESCE(SUM(size),0) FROM artifacts WHERE state='quarantined') + (SELECT COALESCE(SUM(size),0) FROM cleanups WHERE state='quarantined')", [], |r| r.get(0))?;
    let cnt = |st: &str| -> i64 { db.query_row("SELECT COUNT(*) FROM transfers WHERE state=?1", [st], |r| r.get(0)).unwrap_or(0) };
    let transfers = json!({"active": cnt("running"), "queued": cnt("queued"), "failed": cnt("failed"), "paused": cnt("paused"),
        "globally_paused": crate::db::kv_get(&db, "transfers_paused")?.as_deref() == Some("1")});
    let mut st = db.prepare("SELECT day, reclaimed_bytes FROM savings ORDER BY day DESC LIMIT 30")?;
    let mut savings: Vec<Value> =
        st.query_map([], |r| Ok(json!({"day": r.get::<_, String>(0)?, "reclaimed_bytes": r.get::<_, i64>(1)?})))?.collect::<Result<Vec<_>, _>>()?;
    savings.reverse();
    drop(st);
    let dedup_saved: i64 = db.query_row("SELECT COALESCE(SUM(bytes_total),0) FROM transfers WHERE dedup=1 AND state='done'", [], |r| r.get(0))?;
    let still_local: i64 = db.query_row("SELECT COALESCE(SUM(size),0) FROM artifacts WHERE state IN ('archived','restored')", [], |r| r.get(0))?;
    let reclaimed: i64 = db.query_row("SELECT COALESCE(SUM(reclaimed_bytes),0) FROM savings", [], |r| r.get(0))?;
    drop(db);
    let q = crate::archive::reclaim_candidates(e)?;
    let quarantine = json!({
        "items": q.len(),
        "alloc_bytes": q.iter().map(|i| i.alloc_bytes).sum::<u64>(),
        "purgeable_now_bytes": q.iter().filter(|i| i.purgeable_now).map(|i| i.alloc_bytes).sum::<u64>(),
        "next_purgeable_at": q.iter().filter(|i| !i.purgeable_now).map(|i| i.purgeable_at).min(),
        "grace_hours": e.cfg.archive.quarantine_hours,
    });
    let budgets = budgets_json(e)?;
    let alerts = crate::alerts::active(e).unwrap_or_default();
    let cloud_blocked = crate::transfer::cloud_block_info(e);
    Ok(json!({
        "disk": disk,
        "budgets": budgets,
        "alerts": alerts,
        "cloud_blocked": cloud_blocked,
        "budgets": budgets,
        "managed": {"roots": roots, "files": files, "logical_bytes": logical, "alloc_bytes": alloc},
        "archive": {"artifacts": arts, "verified_bytes": verified, "evicted_bytes": evicted, "quarantined_bytes": quarantined, "upload_bytes_avoided_by_dedup": dedup_saved},
        // The three stages of space recovery, kept separate so nothing is reported freed early:
        // uploaded (still on disk) -> quarantined (still on disk, undoable) -> reclaimed (deleted locally).
        "space": {
            "uploaded_still_local_bytes": still_local,
            "quarantine": quarantine,
            "reclaimed_bytes": reclaimed,
            "note": "reclaimed = blocks released by purges, cleanups and clone dedupe; APFS snapshots or clones can keep some of it allocated",
        },
        "cloud": cloud_status(e, 120),
        "transfers": transfers,
        "background_uploads_deferred": crate::power::upload_deferred(e),
        "daemon": daemon_info(e),
        "savings": savings,
        "data_dir": e.data_dir,
    }))
}
