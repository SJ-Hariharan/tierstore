//! Multi-factor storage decision engine (deterministic, zero LLM cost).
//!
//! Replaces simplistic `size * age` sorting with a weighted decision model that accounts for:
//! - Reproducibility & regeneration cost (clean into quarantine vs cloud upload)
//! - Active project status (files/builds in recently active projects are heavily protected)
//! - Restore thrashing (`restore_count` penalizes re-evicting frequently restored files)
//! - Explicit agent/user annotations (`importance`, `sensitivity`, `dependencies`)
//! - Dependency protection (inputs of active projects or held files stay local)
//! - Upload & retrieval cost (bandwidth + per-file metadata overhead)

use crate::archive;
use crate::engine::Engine;
use crate::util::now;
use anyhow::Result;
use rusqlite::params;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone, Serialize)]
pub struct DecisionFactors {
    pub size_bytes: u64,
    pub idle_days: u64,
    pub project_active: bool,
    pub project_idle_days: u64,
    pub restore_count: u64,
    pub importance: String,
    pub sensitivity: String,
    pub reproducible: bool,
    pub regen_cost_secs: u64,
    pub est_upload_secs: u64,
    pub has_active_dependents: bool,
    pub action_tier_weight: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RankedCandidate {
    pub path: String,
    pub kind: String,
    pub category: String,
    pub size: u64,
    pub idle_days: u64,
    pub score: f64,
    /// "clean" | "evict" | "archive_evict"
    pub recommended_action: String,
    pub artifact_id: Option<String>,
    pub reproducible_id: Option<String>,
    pub project: Option<String>,
    pub factors: DecisionFactors,
    pub explanation: String,
}

#[derive(Clone, Default)]
struct Ann {
    importance: Option<String>,
    sensitivity: Option<String>,
    dependencies: Vec<String>,
}

struct ProjInfo {
    path: String,
    last_activity: i64,
    active: bool,
}

fn importance_mult(imp: &str) -> f64 {
    match imp {
        "critical" => 0.0,
        "high" => 0.2,
        "low" => 1.5,
        "disposable" => 2.5,
        _ => 1.0,
    }
}

struct ContextMaps {
    t: i64,
    projects: Vec<ProjInfo>,
    annotations: HashMap<String, Ann>,
    active_dependents: HashSet<String>,
    active_leases: Vec<String>,
    pinned_paths: HashSet<String>,
    upload_bps: u64,
}

impl ContextMaps {
    fn load(e: &Engine) -> Result<Self> {
        let t = now();
        let active_cut = t - e.cfg.archive.active_project_days as i64 * 86_400;
        let db = e.db();

        let active_leases: Vec<String> = {
            let mut st = db.prepare("SELECT path FROM leases WHERE expires_at > ?1")?;
            let v = st.query_map([t], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
            v
        };
        let active_res: Vec<String> = {
            let mut st = db.prepare("SELECT path FROM reservations WHERE expires_at > ?1 AND path IS NOT NULL")?;
            let v = st.query_map([t], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
            v
        };
        let pinned_paths: HashSet<String> = {
            let mut st = db.prepare("SELECT path FROM artifacts WHERE pinned=1")?;
            let v = st.query_map([], |r| r.get(0))?.collect::<Result<HashSet<_>, _>>()?;
            v
        };
        let projects: Vec<ProjInfo> = {
            let mut st = db.prepare("SELECT path, last_activity FROM projects ORDER BY length(path) DESC")?;
            let v = st
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .map(|(p, la)| {
                    let pp = Path::new(&p);
                    let has_hold = active_leases.iter().chain(active_res.iter()).any(|h| Path::new(h).starts_with(pp) || pp.starts_with(Path::new(h)));
                    ProjInfo { active: la >= active_cut || has_hold, path: p, last_activity: la }
                })
                .collect();
            v
        };
        let imp_rank = |s: &str| match s {
            "critical" => 4u8,
            "high" => 3,
            "normal" => 2,
            "low" => 1,
            "disposable" => 0,
            _ => 2,
        };
        let sens_rank = |s: &str| match s {
            "local_only" => 2u8,
            "authoritative" => 1,
            _ => 0,
        };
        let mut annotations: HashMap<String, Ann> = HashMap::new();
        {
            let mut st = db.prepare("SELECT target_path, importance, sensitivity, dependencies FROM annotations ORDER BY updated_at ASC")?;
            let rows =
                st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, String>(3)?)))?;
            for row in rows.flatten() {
                let deps: Vec<String> = serde_json::from_str(&row.3).unwrap_or_default();
                let entry = annotations.entry(row.0).or_default();
                // Most protective wins deterministically across multiple target_types on the same path.
                if let Some(imp) = row.1 {
                    let replace = entry.importance.as_deref().map(|cur| imp_rank(&imp) > imp_rank(cur)).unwrap_or(true);
                    if replace {
                        entry.importance = Some(imp);
                    }
                }
                if let Some(sens) = row.2 {
                    let replace = entry.sensitivity.as_deref().map(|cur| sens_rank(&sens) > sens_rank(cur)).unwrap_or(true);
                    if replace {
                        entry.sensitivity = Some(sens);
                    }
                }
                entry.dependencies.extend(deps);
            }
        }

        let mut active_dependents = HashSet::new();
        let is_path_active = |p: &str| -> bool {
            let pp = Path::new(p);
            projects.iter().any(|pr| pr.active && pp.starts_with(&pr.path))
                || active_leases.iter().any(|lp| pp.starts_with(lp) || Path::new(lp).starts_with(pp))
                || pinned_paths.contains(p)
        };
        for (target, ann) in &annotations {
            if is_path_active(target) {
                for dep in &ann.dependencies {
                    active_dependents.insert(dep.clone());
                }
            }
        }
        {
            let mut st = db.prepare("SELECT path, inputs FROM reproducibles WHERE state='present'")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for (rp, inps_json) in rows.flatten() {
                if is_path_active(&rp) {
                    let inps: Vec<String> = serde_json::from_str(&inps_json).unwrap_or_default();
                    active_dependents.extend(inps);
                }
            }
        }

        let upload_bps =
            crate::db::kv_get(&db, "upload_bps")?.and_then(|s| s.parse::<u64>().ok()).filter(|&x| x > 0).unwrap_or(e.cfg.transfers.assumed_upload_bps).max(1);

        Ok(Self { t, projects, annotations, active_dependents, active_leases, pinned_paths, upload_bps })
    }

    fn project_for(&self, path: &str) -> (Option<String>, bool, u64) {
        let pp = Path::new(path);
        for pr in &self.projects {
            if pp.starts_with(&pr.path) {
                let idle = if pr.last_activity > 0 { ((self.t - pr.last_activity).max(0) / 86_400) as u64 } else { 0 };
                return (Some(pr.path.clone()), pr.active, idle);
            }
        }
        (None, false, 0)
    }

    fn is_held(&self, path: &str) -> bool {
        if self.pinned_paths.contains(path) {
            return true;
        }
        let pp = Path::new(path);
        self.active_leases.iter().any(|lp| pp.starts_with(lp))
    }

    fn meta(&self, path: &str, art_sens: Option<&str>) -> (String, String) {
        let mut imp = "normal".to_string();
        let mut sens = art_sens.unwrap_or("normal").to_string();
        if let Some(a) = self.annotations.get(path) {
            if let Some(i) = &a.importance {
                imp = i.clone();
            }
            if let Some(s) = &a.sensitivity {
                sens = s.clone();
            }
        } else {
            // Inherit project-level importance/sensitivity if no file-level override exists.
            let pp = Path::new(path);
            for pr in &self.projects {
                if pp.starts_with(&pr.path) {
                    if let Some(a) = self.annotations.get(&pr.path) {
                        if let Some(i) = &a.importance {
                            imp = i.clone();
                        }
                        if let Some(s) = &a.sensitivity {
                            sens = s.clone();
                        }
                    }
                    break;
                }
            }
        }
        (imp, sens)
    }
}

fn matches_prefix(path: &str, prefix: Option<&Path>) -> bool {
    match prefix {
        Some(p) => Path::new(path).starts_with(p),
        None => true,
    }
}

/// Rank storage optimization candidates across `clean`, `evict`, and `archive_evict`.
pub fn rank_candidates(e: &Engine, project_prefix: Option<&Path>, limit: usize) -> Result<Vec<RankedCandidate>> {
    let ctx = ContextMaps::load(e)?;
    let canon_prefix = project_prefix.map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
    let pref = canon_prefix.as_deref();
    let mut out = vec![];

    // 1. Verified reproducibles (`clean` -> quarantine, zero cloud bandwidth).
    {
        type ReproRow = (String, String, String, String, i64, i64, Option<i64>);
        let rows: Vec<ReproRow> = {
            let db = e.db();
            let mut st = db.prepare("SELECT id, path, kind, category, size, regen_cost_secs, updated_at FROM reproducibles WHERE state='present'")?;
            let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?.collect::<Result<Vec<_>, _>>()?;
            v
        };
        for (rid, path, kind, cat, sz, cost, upd) in rows {
            if !matches_prefix(&path, pref) || e.guard.is_protected(Path::new(&path)) || ctx.is_held(&path) || ctx.active_dependents.contains(&path) {
                continue;
            }
            let (proj, proj_active, proj_idle) = ctx.project_for(&path);
            // Global cold_candidates skips active-project build outputs so active builds aren't interrupted.
            if pref.is_none() && proj_active {
                continue;
            }
            let (imp, sens) = ctx.meta(&path, None);
            if imp == "critical" || sens == "authoritative" {
                continue;
            }
            let mtime: Option<i64> = e.db().query_row("SELECT mtime FROM files WHERE path=?1", [&path], |r| r.get(0)).ok();
            let used = mtime.or(upd).unwrap_or(ctx.t);
            let idle_secs = (ctx.t - used).max(86_400) as u64;
            let idle_days = ((ctx.t - used).max(0) / 86_400) as u64;
            let size = sz.max(0) as u64;
            if size == 0 {
                continue;
            }
            let cost_s = cost.max(1) as u64;
            let eff = (size as f64 / (cost_s.max(10) as f64 * 1_048_576.0)).clamp(1.0, 2.5);
            let active_mult = if proj_active { 0.05 } else { 1.0 };
            let imp_mult = importance_mult(&imp);
            let score = (size as f64) * (idle_secs as f64) * 3.0 * eff * active_mult * imp_mult;
            if score <= 0.0 {
                continue;
            }
            let explanation = format!(
                "reproducible {cat} ({}), idle {idle_days}d{}, regen ~{cost_s}s, 0 upload bytes",
                crate::util::human_bytes(size),
                if proj_active { ", active project" } else { "" }
            );
            out.push(RankedCandidate {
                path,
                kind,
                category: cat,
                size,
                idle_days,
                score,
                recommended_action: "clean".into(),
                artifact_id: None,
                reproducible_id: Some(rid),
                project: proj,
                factors: DecisionFactors {
                    size_bytes: size,
                    idle_days,
                    project_active: proj_active,
                    project_idle_days: proj_idle,
                    restore_count: 0,
                    importance: imp,
                    sensitivity: sens,
                    reproducible: true,
                    regen_cost_secs: cost_s,
                    est_upload_secs: 0,
                    has_active_dependents: false,
                    action_tier_weight: 3.0,
                },
                explanation,
            });
        }
    }

    // 2. Verified archived files still on disk (`evict` -> quarantine, zero upload).
    {
        let cooldown = ctx.t - e.cfg.archive.restore_cooldown_days as i64 * 86_400;
        let rows: Vec<(archive::Artifact, i64, String)> = {
            let db = e.db();
            let mut st = db.prepare(&format!(
                "SELECT {}, restore_count, sensitivity FROM artifacts WHERE state IN ('archived','restored') AND pinned=0
                 AND (restored_at IS NULL OR restored_at < ?1)
                 AND {} IN (SELECT content_id FROM objects)",
                archive::COLS,
                archive::OBJECT_CID_SQL
            ))?;
            let v = st.query_map([cooldown], |r| Ok((archive::from_row(r)?, r.get::<_, i64>(27)?, r.get::<_, String>(28)?)))?.collect::<Result<Vec<_>, _>>()?;
            v
        };
        for (a, rc, sens_col) in rows {
            if !matches_prefix(&a.path, pref)
                || e.guard.is_protected(Path::new(&a.path))
                || archive::is_held(&e.db(), &a.path, Some(&a.id))?
                || ctx.active_dependents.contains(&a.path)
            {
                continue;
            }
            let (proj, proj_active, proj_idle) = ctx.project_for(&a.path);
            let (imp, sens) = ctx.meta(&a.path, Some(&sens_col));
            if imp == "critical" {
                continue;
            }
            let atime: Option<i64> =
                e.db().query_row("SELECT atime FROM files WHERE path=?1 AND atime > ?2", params![a.path, a.updated_at + 3600], |r| r.get(0)).ok().flatten();
            let used = (a.mtime_ns / 1_000_000_000).max(a.restored_at.unwrap_or(0)).max(atime.unwrap_or(0));
            let idle_secs = (ctx.t - used).max(1) as u64;
            let idle_days = idle_secs / 86_400;
            let restore_count = rc.max(0) as u64;
            let thrash = 1.0 / ((1 + restore_count) as f64).powi(2);
            let active_mult = if proj_active { 0.1 } else { 1.0 };
            let imp_mult = importance_mult(&imp);
            let score = (a.size as f64) * (idle_secs as f64) * 2.0 * thrash * active_mult * imp_mult;
            if score <= 0.0 {
                continue;
            }
            let explanation = format!(
                "already verified in cloud ({}), idle {idle_days}d{}{}{}",
                crate::util::human_bytes(a.size),
                if restore_count > 0 { format!(", restored {restore_count}x") } else { String::new() },
                if proj_active { ", active project" } else { "" },
                if imp != "normal" { format!(", importance={imp}") } else { String::new() }
            );
            out.push(RankedCandidate {
                path: a.path.clone(),
                kind: "file".into(),
                category: "archived".into(),
                size: a.size,
                idle_days,
                score,
                recommended_action: "evict".into(),
                artifact_id: Some(a.id.clone()),
                reproducible_id: None,
                project: proj.or(a.project.clone()),
                factors: DecisionFactors {
                    size_bytes: a.size,
                    idle_days,
                    project_active: proj_active,
                    project_idle_days: proj_idle,
                    restore_count,
                    importance: imp,
                    sensitivity: sens,
                    reproducible: false,
                    regen_cost_secs: 0,
                    est_upload_secs: 0,
                    has_active_dependents: false,
                    action_tier_weight: 2.0,
                },
                explanation,
            });
        }
    }

    // 3. Unarchived cold archivable files (`archive_evict`).
    {
        let idle_cut = ctx.t - e.cfg.archive.inactive_days as i64 * 86_400;
        let rows: Vec<(String, i64, i64, String)> = {
            let db = e.db();
            let mut st = db.prepare(
                "SELECT f.path, f.size, MAX(f.mtime, COALESCE(f.atime, 0)) AS used, f.category FROM files f
                 WHERE f.kind='file' AND f.action='archive' AND f.size >= ?1 AND MAX(f.mtime, COALESCE(f.atime, 0)) <= ?2
                 AND f.path NOT IN (SELECT path FROM artifacts WHERE state NOT IN ('failed','cancelled','source_changed'))
                 AND f.path NOT IN (SELECT path FROM reproducibles WHERE state='present')
                 AND f.path NOT IN (SELECT path FROM leases WHERE expires_at > ?3 AND path IS NOT NULL)
                 ORDER BY f.size * MAX(1, ?3 - MAX(f.mtime, COALESCE(f.atime, 0))) DESC LIMIT ?4",
            )?;
            let v = st
                .query_map(params![e.cfg.archive.min_size_bytes as i64, idle_cut, ctx.t, ((limit * 4).max(200)) as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            v
        };
        for (path, sz, used, cat) in rows {
            if !matches_prefix(&path, pref) || e.guard.is_protected(Path::new(&path)) || ctx.is_held(&path) || ctx.active_dependents.contains(&path) {
                continue;
            }
            let (proj, proj_active, proj_idle) = ctx.project_for(&path);
            let (imp, sens) = ctx.meta(&path, None);
            if imp == "critical" || sens == "local_only" {
                continue;
            }
            let size = sz.max(0) as u64;
            let idle_secs = (ctx.t - used).max(1) as u64;
            let idle_days = idle_secs / 86_400;
            let est_upload_secs = (size / ctx.upload_bps) + 3;
            let upload_pen = (1.0 / (1.0 + (est_upload_secs as f64 / 300.0))).clamp(0.25, 1.0);
            let active_mult = if proj_active { 0.15 } else { 1.0 };
            let imp_mult = importance_mult(&imp);
            let score = (size as f64) * (idle_secs as f64) * 1.0 * upload_pen * active_mult * imp_mult;
            if score <= 0.0 {
                continue;
            }
            let explanation = format!(
                "{cat} ({}), idle {idle_days}d, est upload ~{est_upload_secs}s{}{}",
                crate::util::human_bytes(size),
                if proj_active { ", active project" } else { "" },
                if imp != "normal" { format!(", importance={imp}") } else { String::new() }
            );
            out.push(RankedCandidate {
                path,
                kind: "file".into(),
                category: cat,
                size,
                idle_days,
                score,
                recommended_action: "archive_evict".into(),
                artifact_id: None,
                reproducible_id: None,
                project: proj,
                factors: DecisionFactors {
                    size_bytes: size,
                    idle_days,
                    project_active: proj_active,
                    project_idle_days: proj_idle,
                    restore_count: 0,
                    importance: imp,
                    sensitivity: sens,
                    reproducible: false,
                    regen_cost_secs: 0,
                    est_upload_secs,
                    has_active_dependents: false,
                    action_tier_weight: 1.0,
                },
                explanation,
            });
        }
    }

    out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal).then(a.path.cmp(&b.path)));
    out.truncate(limit);
    Ok(out)
}

/// Inspect multi-factor decision breakdown for a single path (even if currently ineligible).
pub fn explain_scoring(e: &Engine, path: &Path) -> Result<serde_json::Value> {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| crate::paths::absolute_lexical(path).unwrap_or_else(|_| path.to_path_buf()));
    let ps = canon.to_string_lossy().to_string();
    let ranked = rank_candidates(e, Some(&canon), 5)?.into_iter().find(|c| c.path == ps);
    if let Some(c) = ranked {
        return Ok(serde_json::json!({"eligible": true, "candidate": c}));
    }
    let ctx = ContextMaps::load(e)?;
    let (proj, proj_active, proj_idle) = ctx.project_for(&ps);
    let (imp, sens) = ctx.meta(&ps, None);
    let held = ctx.is_held(&ps);
    let protected = e.guard.is_protected(&canon);
    let active_dep = ctx.active_dependents.contains(&ps);
    let mut reasons = vec![];
    if protected {
        reasons.push("matches built-in or configured protected rule");
    }
    if sens == "local_only" {
        reasons.push("annotated sensitivity=local_only (cannot leave machine)");
    }
    if sens == "authoritative" {
        reasons.push("annotated sensitivity=authoritative (protected from automatic cleaning)");
    }
    if imp == "critical" {
        reasons.push("annotated importance=critical (never evicted or cleaned)");
    }
    if held {
        reasons.push("pinned or covered by an active lease");
    }
    if active_dep {
        reasons.push("required input/dependency of an active project or leased artifact");
    }
    if proj_active {
        reasons.push("inside an active project");
    }
    Ok(serde_json::json!({
        "eligible": false,
        "path": ps,
        "project": proj,
        "project_active": proj_active,
        "project_idle_days": proj_idle,
        "importance": imp,
        "sensitivity": sens,
        "held": held,
        "protected": protected,
        "has_active_dependents": active_dep,
        "reasons": reasons,
    }))
}
