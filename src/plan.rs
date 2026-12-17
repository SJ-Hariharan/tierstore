//! Dry-run optimisation plan and its explicit, item-by-item execution.

use crate::engine::Engine;
use crate::util::now;
use anyhow::{Context, Result};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Summary {
    pub files_considered: u64,
    pub reclaimable_bytes: u64,
    pub archive_bytes: u64,
    pub clean_bytes: u64,
    pub dedupe_bytes: u64,
    pub transfer_bytes: u64,
    pub duplicate_upload_bytes_avoided: u64,
    pub est_transfer_seconds: f64,
    pub throughput_bps: u64,
    pub throughput_source: String,
    pub cloud_required_bytes: u64,
    pub cloud_free_bytes: Option<u64>,
    pub cloud_available: bool,
    pub protected_count: u64,
    pub review_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub id: u32,
    /// archive_evict | clean | dedupe
    pub action: String,
    pub path: String,
    pub size: u64,
    pub alloc_size: u64,
    pub category: String,
    pub reason: String,
    pub risk: Option<String>,
    pub keep_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Excluded {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub id: String,
    pub created_at: i64,
    pub summary: Summary,
    pub items: Vec<Item>,
    pub excluded: Vec<Excluded>,
    pub risks: Vec<String>,
}

struct FRow {
    path: String,
    kind: String,
    size: u64,
    alloc: u64,
    nlink: i64,
    category: String,
    action: String,
    reason: String,
    mtime: i64,
    project_activity: Option<i64>,
}

pub fn build(e: &Engine, with_dedupe: bool) -> Result<Plan> {
    let rows: Vec<FRow> = {
        let db = e.db();
        let mut st = db.prepare(
            "SELECT f.path, f.kind, f.size, f.alloc_size, f.nlink, f.category, f.action, f.reason, f.mtime, p.last_activity
             FROM files f LEFT JOIN projects p ON p.id = f.project_id
             WHERE f.action IN ('archive','regenerate','protected','review') ORDER BY f.size DESC",
        )?;
        let v = st
            .query_map([], |r| {
                Ok(FRow {
                    path: r.get(0)?,
                    kind: r.get(1)?,
                    size: r.get::<_, i64>(2)? as u64,
                    alloc: r.get::<_, i64>(3)? as u64,
                    nlink: r.get(4)?,
                    category: r.get(5)?,
                    action: r.get(6)?,
                    reason: r.get(7)?,
                    mtime: r.get(8)?,
                    project_activity: r.get(9)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        v
    };
    let total: i64 = e.db().query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?;
    let mut s = Summary { files_considered: total as u64, ..Default::default() };
    let mut items = vec![];
    let mut excluded = vec![];
    let mut risks = vec![];
    let t = now();
    let clean_cut = t - e.cfg.archive.clean_inactive_days as i64 * 86_400;
    let mut archive_paths: HashSet<String> = HashSet::new();
    for r in rows {
        let held = crate::archive::is_held(&e.db(), &r.path, None)?;
        match r.action.as_str() {
            "protected" => {
                s.protected_count += 1;
                if excluded.len() < 200 {
                    excluded.push(Excluded { path: r.path, reason: r.reason });
                }
            }
            "review" => {
                s.review_count += 1;
                if excluded.len() < 200 {
                    excluded.push(Excluded { path: r.path, reason: format!("manual review: {}", r.reason) });
                }
            }
            _ if held => excluded.push(Excluded { path: r.path, reason: "pinned or leased".into() }),
            "archive" if r.kind == "file" => {
                let already: i64 = e.db().query_row(
                    "SELECT COUNT(*) FROM artifacts WHERE path=?1 AND state IN ('queued','uploading','remote_verified','archived','evicting','quarantined','evicted')",
                    [&r.path],
                    |x| x.get(0),
                )?;
                if already > 0 {
                    // Archived and verified but still local: offer eviction (no transfer needed).
                    // `archive::evict` re-validates identity, Git state, holds and the remote copy.
                    let evictable: i64 = e.db().query_row(
                        "SELECT COUNT(*) FROM artifacts WHERE path=?1 AND state IN ('archived','restored') AND size=?2",
                        rusqlite::params![&r.path, r.size as i64],
                        |x| x.get(0),
                    )?;
                    if evictable > 0 && r.nlink == 1 {
                        s.reclaimable_bytes += r.alloc;
                        items.push(Item {
                            id: items.len() as u32,
                            action: "evict".into(),
                            path: r.path,
                            size: r.size,
                            alloc_size: r.alloc,
                            category: r.category,
                            reason: format!("{}; already archived and verified", r.reason),
                            risk: None,
                            keep_path: None,
                        });
                    }
                    continue;
                }
                let (reclaim, risk) =
                    if r.nlink > 1 { (0, Some(format!("{} hard links: no space freed unless all links are removed", r.nlink))) } else { (r.alloc, None) };
                s.archive_bytes += r.size;
                s.reclaimable_bytes += reclaim;
                archive_paths.insert(r.path.clone());
                items.push(Item {
                    id: items.len() as u32,
                    action: "archive_evict".into(),
                    path: r.path,
                    size: r.size,
                    alloc_size: r.alloc,
                    category: r.category,
                    reason: r.reason,
                    risk,
                    keep_path: None,
                });
            }
            "regenerate" if r.kind == "dir" => {
                let last = r.project_activity.unwrap_or(r.mtime);
                if last > clean_cut {
                    excluded.push(Excluded { path: r.path, reason: format!("project active within {} days", e.cfg.archive.clean_inactive_days) });
                    continue;
                }
                s.clean_bytes += r.alloc;
                s.reclaimable_bytes += r.alloc;
                items.push(Item {
                    id: items.len() as u32,
                    action: "clean".into(),
                    path: r.path,
                    size: r.size,
                    alloc_size: r.alloc,
                    category: r.category,
                    reason: r.reason,
                    risk: Some("must be regenerated (install/build) before the project is used again".into()),
                    keep_path: None,
                });
            }
            _ => {}
        }
    }
    // Duplicates: in the archive set they upload once (content addressed); elsewhere, offer
    // APFS clone replacement (macOS) which keeps every path and frees the duplicate blocks.
    let mut dup_avoided = 0u64;
    if with_dedupe {
        for g in crate::scan::find_duplicates(e)? {
            let in_archive: Vec<&String> = g.paths.iter().filter(|p| archive_paths.contains(*p)).collect();
            if in_archive.len() > 1 {
                dup_avoided += g.size * (in_archive.len() as u64 - 1);
            }
            if !cfg!(target_os = "macos") {
                continue;
            }
            let rest: Vec<&String> = g.paths.iter().filter(|p| !archive_paths.contains(*p)).collect();
            if rest.len() < 2 {
                continue;
            }
            let keep = rest[0].clone();
            let kdev = std::fs::symlink_metadata(&keep).map(|m| std::os::unix::fs::MetadataExt::dev(&m)).ok();
            for d in &rest[1..] {
                let Ok(m) = std::fs::symlink_metadata(d) else {
                    continue;
                };
                use std::os::unix::fs::MetadataExt;
                if Some(m.dev()) != kdev || m.nlink() > 1 || e.guard.is_protected(Path::new(d.as_str())) {
                    continue;
                }
                let alloc = m.blocks() * 512;
                s.dedupe_bytes += alloc;
                s.reclaimable_bytes += alloc;
                items.push(Item {
                    id: items.len() as u32,
                    action: "dedupe".into(),
                    path: (*d).clone(),
                    size: g.size,
                    alloc_size: alloc,
                    category: "duplicate".into(),
                    reason: format!("identical to {keep} (BLAKE3 {})", &g.content_id[..12]),
                    risk: Some("becomes an APFS clone: both files stay independent and editable; space is shared until one changes".into()),
                    keep_path: Some(keep.clone()),
                });
            }
        }
    }
    // Content already in the cloud is not transferred again.
    let known: u64 = {
        let db = e.db();
        let mut st = db.prepare("SELECT f.size FROM files f JOIN objects o ON o.content_id = f.content_id WHERE f.action='archive'")?;
        let v: Vec<i64> = st.query_map([], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
        v.into_iter().map(|x| x as u64).sum()
    };
    s.duplicate_upload_bytes_avoided = dup_avoided + known;
    s.transfer_bytes = s.archive_bytes.saturating_sub(s.duplicate_upload_bytes_avoided);
    s.cloud_required_bytes = s.transfer_bytes;
    let measured = crate::db::kv_get(&e.db(), "upload_bps")?.and_then(|x| x.parse::<u64>().ok());
    (s.throughput_bps, s.throughput_source) = match measured {
        Some(b) if b > 0 => (b, "measured (recent uploads)".into()),
        _ => (e.cfg.transfers.assumed_upload_bps, "assumed (no uploads measured yet; set transfers.assumed_upload_bps)".into()),
    };
    s.est_transfer_seconds = s.transfer_bytes as f64 / s.throughput_bps.max(1) as f64;
    match e.backend.as_ref() {
        None => risks.push("no cloud backend configured: archive items cannot run until one is set up".into()),
        Some(b) => match b.capacity() {
            Ok(c) => {
                s.cloud_available = true;
                s.cloud_free_bytes = c.free;
                if let Some(f) = c.free {
                    if f < s.cloud_required_bytes {
                        risks.push(format!(
                            "cloud free space {} is less than the {} to upload; uploads will stop when full (local files are kept)",
                            crate::util::human_bytes(f),
                            crate::util::human_bytes(s.cloud_required_bytes)
                        ));
                    }
                }
            }
            Err(err) => risks.push(format!("cloud backend unavailable: {err:#}")),
        },
    }
    if e.cfg.budgets.cloud_budget_bytes > 0 {
        let used: i64 = e.db().query_row("SELECT COALESCE(SUM(size),0) FROM objects", [], |r| r.get(0))?;
        if used as u64 + s.cloud_required_bytes > e.cfg.budgets.cloud_budget_bytes {
            risks.push("configured cloud budget would be exceeded; some archive items will be refused".into());
        }
    }
    if s.transfer_bytes > 700 * (1 << 30) {
        risks.push("Google Drive limits uploads to 750 GB per user per day; this plan will take multiple days".into());
    }
    risks.push("freed space can be lower than estimated: APFS clones share blocks, and local snapshots keep deleted blocks until they expire".into());
    risks.push("cloud archival is not a backup: an evicted file exists only in the cloud".into());
    let plan = Plan { id: crate::util::rand_id(), created_at: t, summary: s, items, excluded, risks };
    e.db().execute("INSERT INTO plans(id, created_at, body) VALUES(?1,?2,?3)", params![plan.id, plan.created_at, serde_json::to_string(&plan)?])?;
    e.log("plan_created", None, None, serde_json::json!({"plan": plan.id, "items": plan.items.len(), "reclaimable": plan.summary.reclaimable_bytes}));
    Ok(plan)
}

pub fn load(e: &Engine, id: Option<&str>) -> Result<Plan> {
    let body: String = match id {
        Some(i) => e.db().query_row("SELECT body FROM plans WHERE id=?1", [i], |r| r.get(0)).context("no such plan")?,
        None => {
            e.db().query_row("SELECT body FROM plans ORDER BY created_at DESC, rowid DESC LIMIT 1", [], |r| r.get(0)).context("no plan yet: run `tier plan`")?
        }
    };
    Ok(serde_json::from_str(&body)?)
}

#[derive(Debug, Serialize, Default)]
pub struct ExecReport {
    pub queued: u64,
    pub evicted: u64,
    pub cleaned: u64,
    pub deduped: u64,
    pub reclaimed_now_bytes: u64,
    pub skipped: Vec<Excluded>,
}

/// Execute selected plan items. Every item is re-validated at execution time.
pub fn execute(e: &Engine, plan_id: &str, item_ids: Option<&[u32]>, exclude: &[String]) -> Result<ExecReport> {
    let plan = load(e, Some(plan_id))?;
    anyhow::ensure!(now() - plan.created_at < 7 * 86_400, "plan is older than 7 days; create a new one");
    let sel: Option<HashSet<u32>> = item_ids.map(|v| v.iter().copied().collect());
    let mut rep = ExecReport::default();
    e.log("plan_execute", None, None, serde_json::json!({"plan": plan_id, "selected": item_ids.map(|v| v.len()), "excluded": exclude.len()}));
    for it in plan.items {
        if let Some(s) = &sel {
            if !s.contains(&it.id) {
                continue;
            }
        }
        if exclude.iter().any(|x| it.path == *x || it.path.starts_with(&format!("{}/", x.trim_end_matches('/')))) {
            rep.skipped.push(Excluded { path: it.path, reason: "excluded by user".into() });
            continue;
        }
        let r: Result<()> = match it.action.as_str() {
            "archive_evict" => crate::archive::queue_archive(e, Path::new(&it.path), true).map(|_| rep.queued += 1),
            "evict" => {
                let a = crate::archive::resolve(&e.db(), &it.path, None);
                a.and_then(|a| crate::archive::evict(e, &a.id)).map(|_| rep.evicted += 1)
            }
            "clean" => crate::archive::clean_dir(e, Path::new(&it.path)).map(|_| {
                rep.cleaned += 1;
            }),
            "dedupe" => crate::archive::dedupe_replace(e, Path::new(it.keep_path.as_deref().unwrap_or("")), Path::new(&it.path)).map(|b| {
                rep.deduped += 1;
                rep.reclaimed_now_bytes += b;
            }),
            other => Err(anyhow::anyhow!("unknown action {other}")),
        };
        if let Err(err) = r {
            rep.skipped.push(Excluded { path: it.path, reason: format!("{err:#}") });
        }
    }
    Ok(rep)
}
