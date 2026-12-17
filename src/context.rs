//! Agent memory, project continuity, provenance annotations, and decision explanations.
//!
//! Keeps lightweight local metadata so coding agents across sessions and clients (Claude Code,
//! Codex, Antigravity, Neon) understand where project files live, why decisions were made,
//! what is safely reproducible vs authoritative, and how to optimize a project without reloading
//! or scanning the whole machine.

use crate::engine::Engine;
use crate::util::now;
use anyhow::{bail, Context, Result};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const TARGET_TYPES: &[&str] = &["file", "project", "artifact", "reproducible"];
const IMPORTANCES: &[&str] = &["critical", "high", "normal", "low", "disposable"];
const SENSITIVITIES: &[&str] = &["normal", "local_only", "authoritative"];

#[derive(Debug, Clone, Serialize)]
pub struct Annotation {
    pub id: String,
    pub target_type: String,
    pub target_path: String,
    pub importance: Option<String>,
    pub sensitivity: Option<String>,
    pub provenance: Option<String>,
    pub summary: Option<String>,
    pub dependencies: Vec<String>,
    pub tags: Vec<String>,
    pub actor: String,
    pub created_at: i64,
    pub updated_at: i64,
}

pub struct AnnotateOpts {
    pub target_type: String,
    pub target_path: PathBuf,
    pub importance: Option<String>,
    pub sensitivity: Option<String>,
    pub provenance: Option<String>,
    pub summary: Option<String>,
    pub dependencies: Vec<PathBuf>,
    pub tags: Vec<String>,
}

fn sensitivity_rank(s: &str) -> u8 {
    match s {
        "local_only" => 2,
        "authoritative" => 1,
        _ => 0,
    }
}

fn importance_rank(s: &str) -> u8 {
    match s {
        "critical" => 4,
        "high" => 3,
        "normal" => 2,
        "low" => 1,
        "disposable" => 0,
        _ => 2,
    }
}

fn resolve_managed_dir_or_file(e: &Engine, p: &Path, allow_root: bool) -> Result<PathBuf> {
    if allow_root {
        let abs = crate::paths::absolute_lexical(p)?;
        let c = std::fs::canonicalize(&abs).unwrap_or(abs);
        if e.guard.roots().contains(&c) {
            return Ok(c);
        }
    }
    if std::fs::symlink_metadata(p).is_ok() {
        Ok(e.guard.check_existing(p)?.0)
    } else {
        Ok(e.guard.check_destination(p)?.0)
    }
}

pub fn annotate(e: &Engine, opts: AnnotateOpts) -> Result<Annotation> {
    anyhow::ensure!(TARGET_TYPES.contains(&opts.target_type.as_str()), "target_type must be one of {}", TARGET_TYPES.join(", "));
    if let Some(imp) = &opts.importance {
        anyhow::ensure!(IMPORTANCES.contains(&imp.as_str()), "importance must be one of {}", IMPORTANCES.join(", "));
    }
    if let Some(sens) = &opts.sensitivity {
        anyhow::ensure!(SENSITIVITIES.contains(&sens.as_str()), "sensitivity must be one of {}", SENSITIVITIES.join(", "));
    }

    let full = resolve_managed_dir_or_file(e, &opts.target_path, opts.target_type == "project")?;
    if e.guard.is_protected(&full) {
        bail!("protected path cannot be annotated: {}", full.display());
    }
    if e.guard.roots().contains(&full) && opts.importance.as_deref() == Some("disposable") {
        bail!("managed roots cannot be marked disposable: {}", full.display());
    }
    let ps = full.to_string_lossy().to_string();

    if crate::access::is_agent_actor(&e.actor) {
        let db = e.db();
        let mut max_sens = 0u8;
        let mut max_imp = 2u8;
        let mut st = db.prepare("SELECT target_type, target_path, importance, sensitivity FROM annotations WHERE target_path=?1 OR target_type='project'")?;
        let rows =
            st.query_map([&ps], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?)))?;
        for row in rows.flatten() {
            let applies = row.1 == ps || (row.0 == "project" && full.starts_with(Path::new(&row.1)));
            if applies {
                if let Some(s) = row.3.as_deref() {
                    max_sens = max_sens.max(sensitivity_rank(s));
                }
                if let Some(i) = row.2.as_deref() {
                    max_imp = max_imp.max(importance_rank(i));
                }
            }
        }
        if let Ok(Some(art_sens)) =
            db.query_row("SELECT sensitivity FROM artifacts WHERE path=?1 ORDER BY version DESC LIMIT 1", [&ps], |r| r.get::<_, String>(0)).optional()
        {
            max_sens = max_sens.max(sensitivity_rank(&art_sens));
        }
        if let Some(sens) = &opts.sensitivity {
            if sensitivity_rank(sens) < max_sens {
                return Err(crate::agent::denied(format!("agents cannot downgrade sensitivity on {ps} (existing protection is stronger than {sens})")));
            }
        }
        if let Some(imp) = &opts.importance {
            if max_imp >= 3 && importance_rank(imp) < max_imp {
                return Err(crate::agent::denied(format!("agents cannot downgrade high/critical importance on {ps} to {imp}")));
            }
        }
    }

    let mut deps = Vec::with_capacity(opts.dependencies.len());
    for d in &opts.dependencies {
        let df = resolve_managed_dir_or_file(e, d, false)?;
        deps.push(df.to_string_lossy().to_string());
    }
    let deps_json = serde_json::to_string(&deps)?;
    let tags_json = serde_json::to_string(&opts.tags)?;
    let t = now();
    let id = {
        let db = e.db();
        let existing: Option<String> =
            db.query_row("SELECT id FROM annotations WHERE target_type=?1 AND target_path=?2", params![opts.target_type, ps], |r| r.get(0)).optional()?;
        let id = existing.unwrap_or_else(crate::util::rand_id);
        db.execute(
            "INSERT INTO annotations(id, target_type, target_path, importance, sensitivity, provenance, summary, dependencies, tags, actor, created_at, updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?11)
             ON CONFLICT(target_type, target_path) DO UPDATE SET
               importance = COALESCE(excluded.importance, annotations.importance),
               sensitivity = COALESCE(excluded.sensitivity, annotations.sensitivity),
               provenance = COALESCE(excluded.provenance, annotations.provenance),
               summary = COALESCE(excluded.summary, annotations.summary),
               dependencies = CASE WHEN excluded.dependencies = '[]' THEN annotations.dependencies ELSE excluded.dependencies END,
               tags = CASE WHEN excluded.tags = '[]' THEN annotations.tags ELSE excluded.tags END,
               actor = excluded.actor,
               updated_at = excluded.updated_at",
            params![id, opts.target_type, ps, opts.importance, opts.sensitivity, opts.provenance, opts.summary, deps_json, tags_json, e.actor, t],
        )?;
        if let Some(sens) = &opts.sensitivity {
            db.execute("UPDATE artifacts SET sensitivity=?1, updated_at=?2 WHERE path=?3", params![sens, t, ps])?;
            if opts.target_type == "project" {
                let like = format!("{}/%", crate::scan::like_escape(&ps));
                if crate::access::is_agent_actor(&e.actor) {
                    let rank = sensitivity_rank(sens);
                    let mut st = db.prepare("SELECT id, sensitivity FROM artifacts WHERE path LIKE ?1 ESCAPE '\\'")?;
                    let ids: Vec<(String, String)> = st.query_map([&like], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<Vec<_>, _>>()?;
                    for (aid, cur) in ids {
                        if rank > sensitivity_rank(&cur) {
                            db.execute("UPDATE artifacts SET sensitivity=?1, updated_at=?2 WHERE id=?3", params![sens, t, aid])?;
                        }
                    }
                } else {
                    db.execute("UPDATE artifacts SET sensitivity=?1, updated_at=?2 WHERE path LIKE ?3 ESCAPE '\\'", params![sens, t, like])?;
                }
            }
        }
        id
    };
    e.log(
        "annotated",
        Some(&ps),
        None,
        json!({"annotation_id": id, "target_type": opts.target_type, "importance": opts.importance, "sensitivity": opts.sensitivity}),
    );
    refresh_catalog_for(e, &full);
    load_annotation(e, &opts.target_type, &ps)?.context("annotation missing after upsert")
}

fn load_annotation(e: &Engine, target_type: &str, path: &str) -> Result<Option<Annotation>> {
    let db = e.db();
    let r = db
        .query_row(
            "SELECT id,target_type,target_path,importance,sensitivity,provenance,summary,dependencies,tags,actor,created_at,updated_at
             FROM annotations WHERE target_type=?1 AND target_path=?2",
            params![target_type, path],
            |r| {
                let ds: String = r.get(7)?;
                let ts: String = r.get(8)?;
                Ok(Annotation {
                    id: r.get(0)?,
                    target_type: r.get(1)?,
                    target_path: r.get(2)?,
                    importance: r.get(3)?,
                    sensitivity: r.get(4)?,
                    provenance: r.get(5)?,
                    summary: r.get(6)?,
                    dependencies: serde_json::from_str(&ds).unwrap_or_default(),
                    tags: serde_json::from_str(&ts).unwrap_or_default(),
                    actor: r.get(9)?,
                    created_at: r.get(10)?,
                    updated_at: r.get(11)?,
                })
            },
        )
        .optional()?;
    Ok(r)
}

fn annotations_under(e: &Engine, prefix: &str) -> Result<Vec<Annotation>> {
    let like = format!("{}/%", crate::scan::like_escape(prefix));
    let db = e.db();
    let mut st = db.prepare(
        "SELECT id,target_type,target_path,importance,sensitivity,provenance,summary,dependencies,tags,actor,created_at,updated_at
         FROM annotations WHERE target_path=?1 OR target_path LIKE ?2 ESCAPE '\\' ORDER BY updated_at DESC LIMIT 100",
    )?;
    let v = st
        .query_map(params![prefix, like], |r| {
            let ds: String = r.get(7)?;
            let ts: String = r.get(8)?;
            Ok(Annotation {
                id: r.get(0)?,
                target_type: r.get(1)?,
                target_path: r.get(2)?,
                importance: r.get(3)?,
                sensitivity: r.get(4)?,
                provenance: r.get(5)?,
                summary: r.get(6)?,
                dependencies: serde_json::from_str(&ds).unwrap_or_default(),
                tags: serde_json::from_str(&ts).unwrap_or_default(),
                actor: r.get(9)?,
                created_at: r.get(10)?,
                updated_at: r.get(11)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(v)
}

/// Persistent project storage manifest & continuity context across all agents.
pub fn project_context(e: &Engine, dir: &Path) -> Result<Value> {
    let full = resolve_managed_dir_or_file(e, dir, true)?;
    let ps = full.to_string_lossy().to_string();
    let like = format!("{}/%", crate::scan::like_escape(&ps));
    let t = now();
    let active_cut = t - e.cfg.archive.active_project_days as i64 * 86_400;

    let proj_row: Option<(String, i64, i64, i64, Option<String>)> = {
        let db = e.db();
        db.query_row("SELECT kind, size, regenerable_bytes, last_activity, git FROM projects WHERE path=?1", [&ps], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()?
    };

    let (local_count, local_bytes, regen_count, regen_bytes): (i64, i64, i64, i64) = {
        let db = e.db();
        db.query_row(
            "SELECT
               COALESCE(SUM(CASE WHEN kind='file' THEN 1 ELSE 0 END), 0),
               COALESCE(SUM(CASE WHEN kind='file' THEN size ELSE 0 END), 0),
               COALESCE(SUM(CASE WHEN kind='dir' AND action='regenerate' THEN 1 ELSE 0 END), 0),
               COALESCE(SUM(CASE WHEN kind='dir' AND action='regenerate' THEN alloc_size ELSE 0 END), 0)
             FROM files WHERE path LIKE ?1 ESCAPE '\\'",
            [&like],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?
    };

    let (archived_local_bytes, quarantined_bytes, cloud_only_bytes): (i64, i64, i64) = {
        let db = e.db();
        db.query_row(
            "SELECT
               COALESCE(SUM(CASE WHEN state IN ('archived','restored') THEN size ELSE 0 END), 0),
               COALESCE(SUM(CASE WHEN state='quarantined' THEN size ELSE 0 END), 0),
               COALESCE(SUM(CASE WHEN state='evicted' THEN size ELSE 0 END), 0)
             FROM artifacts a WHERE path LIKE ?1 ESCAPE '\\' AND version=(SELECT MAX(version) FROM artifacts b WHERE b.path=a.path)",
            [&like],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?
    };

    let cloud_only_files: Vec<Value> = {
        let db = e.db();
        let mut st = db.prepare(
            "SELECT a.id, a.path, a.size, a.state, a.restore_count, a.sensitivity,
                    (SELECT summary FROM annotations an WHERE an.target_path=a.path ORDER BY updated_at DESC LIMIT 1),
                    (SELECT provenance FROM annotations an WHERE an.target_path=a.path ORDER BY updated_at DESC LIMIT 1),
                    (SELECT tags FROM annotations an WHERE an.target_path=a.path ORDER BY updated_at DESC LIMIT 1)
             FROM artifacts a
             WHERE a.path LIKE ?1 ESCAPE '\\' AND a.state IN ('evicted','quarantined','missing_remote')
               AND a.version=(SELECT MAX(version) FROM artifacts b WHERE b.path=a.path AND b.state NOT IN ('failed','cancelled','source_changed'))
             ORDER BY a.size DESC LIMIT 50",
        )?;
        let v = st
            .query_map([&like], |r| {
                let p: String = r.get(1)?;
                let st_str: String = r.get(3)?;
                let tags_s: Option<String> = r.get(8)?;
                let tags: Vec<String> = tags_s.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
                let hint = if st_str == "quarantined" {
                    "ensure_local (restores from local quarantine)"
                } else {
                    "ensure_local (downloads verified copy from cloud to original path)"
                };
                Ok(json!({
                    "artifact_id": r.get::<_, String>(0)?,
                    "path": p,
                    "relative_path": rel_to(&ps, &p),
                    "size": r.get::<_, i64>(2)?,
                    "state": st_str,
                    "restore_count": r.get::<_, i64>(4)?,
                    "sensitivity": r.get::<_, String>(5)?,
                    "summary": r.get::<_, Option<String>>(6)?,
                    "provenance": r.get::<_, Option<String>>(7)?,
                    "tags": tags,
                    "restore_hint": hint,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        v
    };

    let raw_repro = crate::repro::list(e, Some(&ps), None, 50)?;
    let repro_present_bytes: u64 = raw_repro.iter().filter(|r| r.state == "present").map(|r| r.size).sum();
    let repro_cleaned_bytes: u64 = raw_repro.iter().filter(|r| r.state != "present").map(|r| r.size).sum();
    let reproducibles: Vec<Value> = raw_repro
        .into_iter()
        .map(|r| {
            let hint = match r.state.as_str() {
                "quarantined" => "ensure_local (restores from local quarantine)",
                "cleaned" => "regenerate_artifact (execute=true)",
                _ => "local",
            };
            let mut v = serde_json::to_value(&r).unwrap_or_default();
            if let Some(obj) = v.as_object_mut() {
                obj.insert("relative_path".into(), json!(rel_to(&ps, &r.path)));
                obj.insert("restore_hint".into(), json!(hint));
            }
            v
        })
        .collect();

    let projects_index = build_projects_index(e, &ps, &like, active_cut)?;

    let anns = annotations_under(e, &ps)?;
    let (leases, pins, reservations): (Vec<Value>, Vec<Value>, Vec<Value>) = {
        let db = e.db();
        let mut ls = db.prepare("SELECT id, path, holder, expires_at FROM leases WHERE expires_at > ?1 AND (path=?2 OR path LIKE ?3 ESCAPE '\\')")?;
        let lv = ls
            .query_map(params![t, ps, like], |r| {
                Ok(json!({"id": r.get::<_, String>(0)?, "path": r.get::<_, String>(1)?, "holder": r.get::<_, String>(2)?, "expires_at": r.get::<_, i64>(3)?}))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut ps_st = db.prepare("SELECT id, path, size FROM artifacts WHERE pinned=1 AND path LIKE ?1 ESCAPE '\\'")?;
        let pv = ps_st
            .query_map([&like], |r| Ok(json!({"artifact_id": r.get::<_, String>(0)?, "path": r.get::<_, String>(1)?, "size": r.get::<_, i64>(2)?})))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut rs = db.prepare(
            "SELECT id, bytes, path, holder, expires_at FROM reservations WHERE expires_at > ?1 AND (path IS NULL OR path=?2 OR path LIKE ?3 ESCAPE '\\')",
        )?;
        let rv = rs
            .query_map(params![t, ps, like], |r| {
                Ok(json!({"id": r.get::<_, String>(0)?, "bytes": r.get::<_, i64>(1)?, "path": r.get::<_, Option<String>>(2)?, "holder": r.get::<_, String>(3)?, "expires_at": r.get::<_, i64>(4)?}))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        (lv, pv, rv)
    };

    let recent_decisions: Vec<Value> = {
        let db = e.db();
        let mut st =
            db.prepare("SELECT id, ts, actor, op, path, artifact_id, detail FROM journal WHERE path=?1 OR path LIKE ?2 ESCAPE '\\' ORDER BY id DESC LIMIT 15")?;
        let v = st
            .query_map(params![ps, like], |r| {
                let d: Option<String> = r.get(6)?;
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "ts": r.get::<_, i64>(1)?,
                    "actor": r.get::<_, String>(2)?,
                    "op": r.get::<_, String>(3)?,
                    "path": r.get::<_, Option<String>>(4)?,
                    "artifact_id": r.get::<_, Option<String>>(5)?,
                    "detail": d.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        v
    };

    let top_opt = crate::scoring::rank_candidates(e, Some(&full), 5)?;
    let last_activity = proj_row.as_ref().map(|p| p.3).unwrap_or(0);
    let project_active = last_activity >= active_cut || !leases.is_empty();
    let git_val: Option<Value> = proj_row.as_ref().and_then(|p| p.4.as_deref()).and_then(|s| serde_json::from_str(s).ok());

    Ok(json!({
        "path": ps,
        "project": {
            "kind": proj_row.as_ref().map(|p| p.0.as_str()).unwrap_or("directory"),
            "active": project_active,
            "last_activity": last_activity,
            "tracked_bytes": proj_row.as_ref().map(|p| p.1).unwrap_or(local_bytes),
            "regenerable_bytes": proj_row.as_ref().map(|p| p.2).unwrap_or(regen_bytes),
            "git": git_val,
        },
        "tiers": {
            "local_files": local_count,
            "local_bytes": local_bytes,
            "archived_still_local_bytes": archived_local_bytes,
            "quarantined_bytes": quarantined_bytes,
            "cloud_only_bytes": cloud_only_bytes,
            "regenerable_dirs": regen_count,
            "reproducible_present_bytes": repro_present_bytes,
            "reproducible_cleaned_bytes": repro_cleaned_bytes,
        },
        "cloud_only_files": cloud_only_files,
        "reproducibles": reproducibles,
        "annotations": anns,
        "active_holds": {
            "leases": leases,
            "pins": pins,
            "reservations": reservations,
        },
        "recent_decisions": recent_decisions,
        "optimization_preview": top_opt,
        "projects_index": projects_index,
    }))
}

/// Explain classification, scoring, annotations, reproducibility, and cross-agent history for one path.
pub fn explain_path(e: &Engine, p: &Path) -> Result<Value> {
    let ps_raw = crate::paths::absolute_lexical(p)?;
    let canon = std::fs::canonicalize(&ps_raw).unwrap_or_else(|_| {
        ps_raw.parent().and_then(|d| std::fs::canonicalize(d).ok()).zip(ps_raw.file_name()).map(|(d, n)| d.join(n)).unwrap_or(ps_raw.clone())
    });
    anyhow::ensure!(e.guard.root_of(&canon).is_some(), "outside managed roots: {}", canon.display());
    anyhow::ensure!(!e.guard.is_protected(&canon), "protected path: {}", canon.display());
    let ps = canon.to_string_lossy().to_string();
    let state = crate::agent_tools::path_state(e, &canon);
    let file_row: Option<Value> = {
        let db = e.db();
        db.query_row("SELECT kind, size, alloc_size, mtime, category, action, reason FROM files WHERE path=?1", [&ps], |r| {
            Ok(json!({
                "kind": r.get::<_, String>(0)?,
                "size": r.get::<_, i64>(1)?,
                "alloc_size": r.get::<_, i64>(2)?,
                "mtime": r.get::<_, i64>(3)?,
                "category": r.get::<_, String>(4)?,
                "action": r.get::<_, String>(5)?,
                "reason": r.get::<_, String>(6)?,
            }))
        })
        .optional()?
    };
    let scoring = crate::scoring::explain_scoring(e, &canon)?;
    let repro = crate::repro::get(e, &ps).ok();
    let annotations: Vec<Annotation> = {
        let db = e.db();
        let mut st = db.prepare(
            "SELECT id,target_type,target_path,importance,sensitivity,provenance,summary,dependencies,tags,actor,created_at,updated_at
             FROM annotations WHERE target_path=?1 ORDER BY updated_at DESC",
        )?;
        let v = st
            .query_map([&ps], |r| {
                let ds: String = r.get(7)?;
                let ts: String = r.get(8)?;
                Ok(Annotation {
                    id: r.get(0)?,
                    target_type: r.get(1)?,
                    target_path: r.get(2)?,
                    importance: r.get(3)?,
                    sensitivity: r.get(4)?,
                    provenance: r.get(5)?,
                    summary: r.get(6)?,
                    dependencies: serde_json::from_str(&ds).unwrap_or_default(),
                    tags: serde_json::from_str(&ts).unwrap_or_default(),
                    actor: r.get(9)?,
                    created_at: r.get(10)?,
                    updated_at: r.get(11)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        v
    };
    let history: Vec<Value> = {
        let db = e.db();
        let mut st = db.prepare("SELECT id, ts, actor, op, artifact_id, detail FROM journal WHERE path=?1 ORDER BY id DESC LIMIT 20")?;
        let v = st
            .query_map([&ps], |r| {
                let d: Option<String> = r.get(5)?;
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "ts": r.get::<_, i64>(1)?,
                    "actor": r.get::<_, String>(2)?,
                    "op": r.get::<_, String>(3)?,
                    "artifact_id": r.get::<_, Option<String>>(4)?,
                    "detail": d.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        v
    };
    Ok(json!({
        "path": ps,
        "state": state,
        "classifier": file_row,
        "scoring": scoring,
        "reproducible": repro,
        "annotations": annotations,
        "history": history,
    }))
}

/// Shared cross-agent storage history query.
pub fn storage_history(e: &Engine, path_prefix: Option<&Path>, actor: Option<&str>, op: Option<&str>, limit: i64) -> Result<Value> {
    let prefix = path_prefix.map(|p| {
        let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        c.to_string_lossy().to_string()
    });
    let like = prefix.as_ref().map(|s| format!("{}/%", crate::scan::like_escape(s)));
    let db = e.db();
    let mut st = db.prepare(
        "SELECT id, ts, actor, op, path, artifact_id, detail FROM journal
         WHERE (?1 IS NULL OR path=?1 OR path LIKE ?2 ESCAPE '\\')
           AND (?3 IS NULL OR actor=?3)
           AND (?4 IS NULL OR op=?4)
         ORDER BY id DESC LIMIT ?5",
    )?;
    let entries: Vec<Value> = st
        .query_map(params![prefix, like, actor, op, limit.clamp(1, 200)], |r| {
            let d: Option<String> = r.get(6)?;
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "ts": r.get::<_, i64>(1)?,
                "actor": r.get::<_, String>(2)?,
                "op": r.get::<_, String>(3)?,
                "path": r.get::<_, Option<String>>(4)?,
                "artifact_id": r.get::<_, Option<String>>(5)?,
                "detail": d.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
            }))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({"entries": entries, "count": entries.len()}))
}

/// Produce a ranked project optimization report grouped by action tier (`clean`, `evict`, `archive_evict`).
pub fn optimize_project(e: &Engine, dir: &Path, limit: usize) -> Result<Value> {
    let full = resolve_managed_dir_or_file(e, dir, true)?;
    let ranked = crate::scoring::rank_candidates(e, Some(&full), limit.clamp(1, 200))?;
    let mut clean_items = vec![];
    let mut evict_items = vec![];
    let mut archive_evict_items = vec![];
    for c in ranked {
        match c.recommended_action.as_str() {
            "clean" => clean_items.push(c),
            "evict" => evict_items.push(c),
            _ => archive_evict_items.push(c),
        }
    }
    let clean_bytes: u64 = clean_items.iter().map(|c| c.size).sum();
    let evict_bytes: u64 = evict_items.iter().map(|c| c.size).sum();
    let archive_evict_bytes: u64 = archive_evict_items.iter().map(|c| c.size).sum();
    let est_upload_secs: u64 = archive_evict_items.iter().map(|c| c.factors.est_upload_secs).sum();
    let est_regen_secs: u64 = clean_items.iter().map(|c| c.factors.regen_cost_secs).sum();

    let mut proposals = vec![];
    if !clean_items.is_empty() {
        proposals.push(json!({"action": "clean", "paths": clean_items.iter().map(|c| &c.path).collect::<Vec<_>>(), "reclaim_bytes": clean_bytes}));
    }
    if !evict_items.is_empty() {
        proposals.push(json!({"action": "evict", "paths": evict_items.iter().map(|c| &c.path).collect::<Vec<_>>(), "reclaim_bytes": evict_bytes}));
    }
    if !archive_evict_items.is_empty() {
        proposals.push(
            json!({"action": "archive_evict", "paths": archive_evict_items.iter().map(|c| &c.path).collect::<Vec<_>>(), "reclaim_bytes": archive_evict_bytes}),
        );
    }

    Ok(json!({
        "path": full,
        "summary": {
            "total_reclaimable_bytes": clean_bytes + evict_bytes + archive_evict_bytes,
            "clean_reproducible_bytes": clean_bytes,
            "evict_verified_bytes": evict_bytes,
            "archive_evict_cold_bytes": archive_evict_bytes,
            "est_upload_seconds": est_upload_secs,
            "est_regen_seconds": est_regen_secs,
        },
        "clean_reproducible": clean_items,
        "evict_verified": evict_items,
        "archive_evict_cold": archive_evict_items,
        "suggested_proposals": proposals,
        "note": "use propose_action with any suggested action/paths; nothing is modified by optimize_project",
    }))
}

fn rel_to(base: &str, p: &str) -> String {
    Path::new(p).strip_prefix(base).map(|r| r.to_string_lossy().into_owned()).unwrap_or_else(|_| p.to_string())
}

fn build_projects_index(e: &Engine, base: &str, base_like: &str, active_cut: i64) -> Result<Vec<Value>> {
    let db = e.db();
    let mut pst =
        db.prepare("SELECT path, kind, size, regenerable_bytes, last_activity FROM projects WHERE path=?1 OR path LIKE ?2 ESCAPE '\\' ORDER BY size DESC")?;
    let projs: Vec<(String, String, i64, i64, i64)> =
        pst.query_map(params![base, base_like], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<Vec<_>, _>>()?;
    let mut out = Vec::with_capacity(projs.len());
    for (pp, kind, size, regen_bytes, last_act) in projs {
        let plike = format!("{}/%", crate::scan::like_escape(&pp));
        let (co_cnt, co_bytes, q_cnt, q_bytes): (i64, i64, i64, i64) = db.query_row(
            "SELECT
               COALESCE(SUM(CASE WHEN state='evicted' THEN 1 ELSE 0 END), 0),
               COALESCE(SUM(CASE WHEN state='evicted' THEN size ELSE 0 END), 0),
               COALESCE(SUM(CASE WHEN state='quarantined' THEN 1 ELSE 0 END), 0),
               COALESCE(SUM(CASE WHEN state='quarantined' THEN size ELSE 0 END), 0)
             FROM artifacts a WHERE path LIKE ?1 ESCAPE '\\' AND version=(SELECT MAX(version) FROM artifacts b WHERE b.path=a.path AND b.state NOT IN ('failed','cancelled','source_changed'))",
            [&plike],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        let (rep_cnt, rep_bytes): (i64, i64) =
            db.query_row("SELECT COUNT(*), COALESCE(SUM(size),0) FROM reproducibles WHERE path LIKE ?1 ESCAPE '\\'", [&plike], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let name = Path::new(&pp).file_name().and_then(|s| s.to_str()).unwrap_or(&pp).to_string();
        out.push(json!({
            "path": pp,
            "relative_path": rel_to(base, &pp),
            "name": name,
            "kind": kind,
            "active": last_act >= active_cut,
            "last_activity": last_act,
            "local_bytes": size,
            "regenerable_bytes": regen_bytes,
            "cloud_only_count": co_cnt,
            "cloud_only_bytes": co_bytes,
            "quarantined_count": q_cnt,
            "quarantined_bytes": q_bytes,
            "reproducible_count": rep_cnt,
            "reproducible_bytes": rep_bytes,
            "preflight_hint": format!("project_preflight {{\"path\": \"{pp}\"}}"),
        }));
    }
    Ok(out)
}

fn root_inside_unignored_git_tree(root: &Path) -> bool {
    let mut cur: Option<&Path> = Some(root);
    while let Some(dir) = cur {
        if dir.join(".git").exists() {
            let probe = root.join(".tierstore").join("catalog.json");
            let ignored = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "core.fsmonitor=false", "check-ignore", "-q", "--"])
                .arg(&probe)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            return !ignored;
        }
        cur = dir.parent();
    }
    false
}

/// Best-effort catalog refresh for whichever managed root contains `path`.
pub fn refresh_catalog_for(e: &Engine, path: &Path) {
    if let Some(root) = e.guard.root_of(path).cloned() {
        let _ = write_root_catalog(e, &root);
    }
}

/// Write a clean, project-grouped cross-tier manifest at `<root>/.tierstore/catalog.json`.
/// Skips roots whose own location is inside an un-ignored git worktree so `.git status` stays clean.
pub fn write_root_catalog(e: &Engine, root: &Path) -> Result<PathBuf> {
    let root_str = root.to_string_lossy().to_string();
    let cat_dir = root.join(".tierstore");
    let cat_path = cat_dir.join("catalog.json");
    if root_inside_unignored_git_tree(root) {
        return Ok(cat_path);
    }
    let like = format!("{}/%", crate::scan::like_escape(&root_str));
    let active_cut = now() - e.cfg.archive.active_project_days as i64 * 86_400;

    let (projs, art_rows, rep_rows) = {
        let db = e.db();
        let mut pst =
            db.prepare("SELECT path, kind, size, regenerable_bytes, last_activity FROM projects WHERE path=?1 OR path LIKE ?2 ESCAPE '\\' ORDER BY size DESC")?;
        let projs: Vec<(String, String, i64, i64, i64)> =
            pst.query_map(params![root_str, like], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<Vec<_>, _>>()?;

        let mut ast = db.prepare(
            "SELECT a.id, a.path, a.size, a.state, a.sensitivity,
                    (SELECT provenance FROM annotations an WHERE an.target_path=a.path ORDER BY updated_at DESC LIMIT 1),
                    (SELECT summary FROM annotations an WHERE an.target_path=a.path ORDER BY updated_at DESC LIMIT 1),
                    (SELECT tags FROM annotations an WHERE an.target_path=a.path ORDER BY updated_at DESC LIMIT 1)
             FROM artifacts a
             WHERE a.path LIKE ?1 ESCAPE '\\'
               AND a.state IN ('evicted','quarantined','missing_remote','corrupt_remote')
               AND a.version=(SELECT MAX(version) FROM artifacts b WHERE b.path=a.path AND b.state NOT IN ('failed','cancelled','source_changed'))
             ORDER BY a.size DESC",
        )?;
        type CatalogArtRow = (String, String, i64, String, String, Option<String>, Option<String>, Option<String>);
        let art_rows: Vec<CatalogArtRow> = ast
            .query_map([&like], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))?
            .collect::<Result<Vec<_>, _>>()?;

        let mut rst =
            db.prepare("SELECT id, path, kind, category, size, state, recipe FROM reproducibles WHERE path LIKE ?1 ESCAPE '\\' ORDER BY size DESC")?;
        let rep_rows: Vec<(String, String, String, String, i64, String, String)> =
            rst.query_map([&like], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?.collect::<Result<Vec<_>, _>>()?;
        (projs, art_rows, rep_rows)
    };

    // Match longest project prefix first so nested projects own their own entries.
    let mut match_order: Vec<(usize, &str)> = projs.iter().enumerate().map(|(i, p)| (i, p.0.as_str())).collect();
    match_order.sort_by_key(|(_, p)| std::cmp::Reverse(p.len()));
    let find_proj = |item_path: &str| -> Option<usize> {
        let ip = Path::new(item_path);
        match_order.iter().find(|(_, pp)| ip.starts_with(Path::new(pp))).map(|(i, _)| *i)
    };

    let mut proj_entries: Vec<Vec<Value>> = vec![vec![]; projs.len()];
    let mut unscoped: Vec<Value> = vec![];
    let mut co_count = 0u64;
    let mut co_bytes = 0u64;
    let mut q_count = 0u64;
    let mut q_bytes = 0u64;
    let mut rep_count = 0u64;
    let mut rep_cleaned_bytes = 0u64;

    for (aid, path, size, st, sens, prov, summ, tags_s) in art_rows {
        let u = size.max(0) as u64;
        if st == "evicted" {
            co_count += 1;
            co_bytes += u;
        } else if st == "quarantined" {
            q_count += 1;
            q_bytes += u;
        }
        let tags: Vec<String> = tags_s.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let owner = find_proj(&path);
        let base = owner.map(|i| projs[i].0.as_str()).unwrap_or(root_str.as_str());
        let entry = json!({
            "kind": "artifact",
            "artifact_id": aid,
            "path": path,
            "relative_path": rel_to(base, &path),
            "size": u,
            "state": st,
            "sensitivity": sens,
            "provenance": prov,
            "summary": summ,
            "tags": tags,
            "restore_hint": "ensure_local",
            "cli_restore_cmd": if st == "quarantined" { format!("tier undo {path}") } else { format!("tier restore {path}") },
        });
        match owner {
            Some(i) => proj_entries[i].push(entry),
            None => unscoped.push(entry),
        }
    }

    for (rid, path, kind, category, size, st, recipe) in rep_rows {
        let u = size.max(0) as u64;
        rep_count += 1;
        if st != "present" {
            rep_cleaned_bytes += u;
        }
        let owner = find_proj(&path);
        let base = owner.map(|i| projs[i].0.as_str()).unwrap_or(root_str.as_str());
        let (hint, cli) = match st.as_str() {
            "quarantined" => ("ensure_local", format!("tier repro regenerate {path} --yes")),
            "cleaned" => ("regenerate_artifact", format!("tier repro regenerate {path} --yes")),
            _ => ("local", format!("tier clean run {path}")),
        };
        let entry = json!({
            "kind": "reproducible",
            "reproducible_id": rid,
            "repro_kind": kind,
            "category": category,
            "path": path,
            "relative_path": rel_to(base, &path),
            "size": u,
            "state": st,
            "recipe": recipe,
            "restore_hint": hint,
            "cli_restore_cmd": cli,
        });
        match owner {
            Some(i) => proj_entries[i].push(entry),
            None => unscoped.push(entry),
        }
    }

    let proj_json: Vec<Value> = projs
        .into_iter()
        .zip(proj_entries)
        .map(|((pp, kind, size, regen_bytes, last_act), entries)| {
            let name = Path::new(&pp).file_name().and_then(|s| s.to_str()).unwrap_or(&pp).to_string();
            json!({
                "path": pp,
                "relative_path": rel_to(&root_str, &pp),
                "name": name,
                "kind": kind,
                "active": last_act >= active_cut,
                "last_activity": last_act,
                "local_bytes": size,
                "regenerable_bytes": regen_bytes,
                "preflight_hint": format!("project_preflight {{\"path\": \"{pp}\"}}"),
                "entries": entries,
            })
        })
        .collect();

    let payload = json!({
        "version": 1,
        "generated_at": now(),
        "root": root_str,
        "totals": {
            "projects": proj_json.len(),
            "cloud_only_files": co_count,
            "cloud_only_bytes": co_bytes,
            "quarantined_files": q_count,
            "quarantined_bytes": q_bytes,
            "reproducibles": rep_count,
            "reproducible_cleaned_bytes": rep_cleaned_bytes,
        },
        "projects": proj_json,
        "unscoped": unscoped,
    });

    std::fs::create_dir_all(&cat_dir)?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&cat_dir, std::fs::Permissions::from_mode(0o700));
    }
    let tmp = cat_dir.join(format!("catalog.json.tmp.{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(&payload)?;
    std::fs::write(&tmp, &bytes)?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &cat_path)?;
    Ok(cat_path)
}
