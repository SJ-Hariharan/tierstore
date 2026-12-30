//! Policy engine: automatic rules (opt-in), storage-pressure eviction with hysteresis, cache
//! budget, and agent storage reservations.
//!
//! Priority order: preserve active/protected files → never lose data → reclaim verified
//! regenerable artifacts → evict verified inactive archived files → archive eligible files →
//! warn when the target cannot be met safely.

use crate::archive;
use crate::engine::Engine;
use crate::fsutil;
use crate::util::now;
use anyhow::Result;
use rusqlite::params;
use serde::Serialize;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

#[derive(Debug, Serialize)]
pub struct Volume {
    pub dev: u64,
    pub roots: Vec<String>,
    pub total: u64,
    pub free: u64,
    pub avail: u64,
    pub min_free: u64,
    pub reserved: u64,
    /// Bytes on this volume already in quarantine (freed when their grace period ends).
    pub pending_purge: u64,
    pub under_pressure: bool,
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub volumes: Vec<Volume>,
    pub cache_bytes: u64,
    pub max_cache_bytes: u64,
    pub automation_enabled: bool,
    pub pressure_eviction: bool,
    pub reservations: u64,
    pub project_over_budget: Vec<(String, u64, u64)>,
    pub warning: Option<String>,
    pub note: &'static str,
}

pub fn volumes(e: &Engine) -> Vec<Volume> {
    let mut by: BTreeMap<u64, Vec<String>> = BTreeMap::new();
    for r in e.guard.roots() {
        if let Ok(m) = std::fs::metadata(r) {
            by.entry(m.dev()).or_default().push(r.to_string_lossy().into());
        }
    }
    let reserved = reserved_bytes(e).unwrap_or(0);
    by.into_iter()
        .filter_map(|(dev, roots)| {
            let v = fsutil::volume_space(Path::new(&roots[0])).ok()?;
            let min = e.cfg.budgets.min_free_bytes;
            let pending = pending_purge_bytes(e, Some(dev)).unwrap_or(0);
            Some(Volume {
                dev,
                total: v.total,
                free: v.free,
                avail: v.avail,
                min_free: min,
                reserved,
                pending_purge: pending,
                under_pressure: v.avail.saturating_add(pending) < min.saturating_add(reserved),
                roots,
            })
        })
        .collect()
}

pub fn reserved_bytes(e: &Engine) -> Result<u64> {
    let db = e.db();
    let mut st = db.prepare("SELECT bytes FROM reservations WHERE expires_at > ?1")?;
    let rows = st.query_map([now()], |r| r.get::<_, i64>(0))?;
    let mut total = 0u64;
    for r in rows {
        total = total.saturating_add(r?.max(0) as u64);
    }
    Ok(total)
}

pub fn cache_bytes(e: &Engine) -> Result<u64> {
    let v: i64 = e.db().query_row("SELECT COALESCE(SUM(size),0) FROM artifacts WHERE state IN ('archived','restored')", [], |r| r.get(0))?;
    Ok(v as u64)
}

pub fn status(e: &Engine) -> Result<Status> {
    let mut over = vec![];
    for (p, budget) in &e.cfg.budgets.project_budgets {
        let sz: Option<i64> = e.db().query_row("SELECT size FROM projects WHERE path=?1", [p], |r| r.get(0)).ok();
        if let Some(s) = sz {
            if s as u64 > *budget {
                over.push((p.clone(), s as u64, *budget));
            }
        }
    }
    Ok(Status {
        volumes: volumes(e),
        cache_bytes: cache_bytes(e)?,
        max_cache_bytes: e.cfg.budgets.max_cache_bytes,
        automation_enabled: e.cfg.automation.enabled,
        pressure_eviction: e.cfg.automation.pressure_eviction,
        reservations: reserved_bytes(e)?,
        project_over_budget: over,
        warning: crate::db::kv_get(&e.db(), "pressure_warning")?,
        note: "budgets apply to managed roots only; this is not system-wide disk enforcement",
    })
}

#[derive(Debug, Default, Serialize)]
pub struct AutoReport {
    pub queued: u64,
    pub cleaned: u64,
    /// Regenerable directories matched by a `clean` rule: listed for a person, never removed.
    pub proposed_cleanups: Vec<String>,
    pub skipped: Vec<String>,
}

/// Apply rules with `auto = true`. Requires `automation.enabled`.
pub fn evaluate_auto(e: &Engine) -> Result<AutoReport> {
    let mut rep = AutoReport::default();
    if !e.cfg.automation.enabled || archive::automation_paused(e) {
        return Ok(rep);
    }
    let t = now();
    let cooldown = t - e.cfg.archive.restore_cooldown_days as i64 * 86_400;
    for r in e.cfg.rules.iter().filter(|r| r.auto) {
        let Ok(g) = globset::Glob::new(&r.glob) else {
            continue;
        };
        let m = g.compile_matcher();
        let idle_cut = t - r.inactive_days as i64 * 86_400;
        let rows: Vec<(String, String, String)> = {
            let db = e.db();
            let (kind, act) = if r.action == "clean" { ("dir", "regenerate") } else { ("file", "archive") };
            let mut st = db.prepare(
                "SELECT f.path, f.category, f.kind FROM files f LEFT JOIN projects p ON p.id=f.project_id
                 WHERE f.kind=?1 AND f.action=?2 AND f.size >= ?3 AND f.mtime <= ?4
                 AND (?1 = 'file' OR COALESCE(p.last_activity, f.mtime) <= ?5)
                 AND f.path NOT IN (SELECT path FROM artifacts WHERE state NOT IN ('failed','cancelled','source_changed') OR (restored_at IS NOT NULL AND restored_at > ?6))
                 ORDER BY f.size DESC LIMIT 500",
            )?;
            let clean_cut = t - e.cfg.archive.clean_inactive_days as i64 * 86_400;
            let v = st
                .query_map(params![kind, act, r.min_size_bytes as i64, idle_cut, clean_cut, cooldown], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            v
        };
        for (p, cat, _kind) in rows {
            if !m.is_match(&p) || (!r.categories.is_empty() && !r.categories.contains(&cat)) {
                continue;
            }
            // Regenerable directories are proposals only unless `automation.auto_clean_reproducible` is explicitly enabled.
            if r.action == "clean" && !e.cfg.automation.auto_clean_reproducible {
                rep.proposed_cleanups.push(p);
                continue;
            }
            let res = match r.action.as_str() {
                "archive" => archive::queue_archive(e, Path::new(&p), false).map(|_| rep.queued += 1),
                "archive_evict" => archive::queue_archive(e, Path::new(&p), true).map(|_| rep.queued += 1),
                "clean" => crate::repro::clean(e, &p).map(|_| rep.cleaned += 1),
                _ => Ok(()),
            };
            if let Err(err) = res {
                rep.skipped.push(format!("{p}: {err:#}"));
            }
        }
    }
    if rep.queued + rep.cleaned > 0 {
        e.log("auto_policy", None, None, serde_json::to_value(&rep)?);
    }
    Ok(rep)
}

#[derive(Debug, Default, Serialize)]
pub struct PressureReport {
    pub volumes_under_pressure: u64,
    /// Files moved into quarantine (space returns when the grace period ends).
    pub evicted: u64,
    pub bytes_quarantined: u64,
    /// Cold files queued for archival because evicting archived ones was not enough.
    pub archive_queued: u64,
    pub bytes_queued: u64,
    pub target_met: bool,
    pub warning: Option<String>,
}

/// SQL for an artifact's cold score: size × seconds since it was last used (the latest of
/// mtime, the last restore and, where the filesystem records it, the scanned access time).
/// Our own reads (hashing at archive time) also move atime, so an access time only counts when
/// it is more than an hour after tierstore last touched the artifact.
pub const ARTIFACT_COLD_SQL: &str = "artifacts.size * MAX(1, ?{now} - MAX(artifacts.mtime_ns / 1000000000, COALESCE(artifacts.restored_at, 0), \
     COALESCE((SELECT f.atime FROM files f WHERE f.path = artifacts.path AND f.atime > artifacts.updated_at + 3600), 0)))";

fn cold_sql(now_param: usize) -> String {
    ARTIFACT_COLD_SQL.replace("{now}", &now_param.to_string())
}

/// Eviction candidates on a volume: verified archived files with a local copy, not pinned,
/// outside the restore cooldown; coldest (size × idle time) first. Leases, open files, git
/// status and content are re-checked by `archive::evict` itself.
fn candidates(e: &Engine, dev: Option<u64>) -> Result<Vec<archive::Artifact>> {
    let t = now();
    let cooldown = t - e.cfg.archive.restore_cooldown_days as i64 * 86_400;
    let db = e.db();
    let mut st = db.prepare(&format!(
        "SELECT {} FROM artifacts WHERE state IN ('archived','restored') AND pinned=0 AND (?1 IS NULL OR dev=?1)
         AND (restored_at IS NULL OR restored_at < ?2)
         AND {} IN (SELECT content_id FROM objects)
         ORDER BY {} DESC, id ASC",
        archive::COLS,
        archive::OBJECT_CID_SQL,
        cold_sql(3)
    ))?;
    let v = st.query_map(params![dev.map(|d| d as i64), cooldown, t], archive::from_row)?.collect::<Result<Vec<_>, _>>()?;
    Ok(v)
}

/// A file or reproducible output worth moving off or cleaning from the Mac, ranked by multi-factor score.
#[derive(Debug, Clone, Serialize)]
pub struct ColdCandidate {
    pub path: String,
    pub size: u64,
    pub idle_days: u64,
    /// Multi-factor decision score (higher = better candidate).
    pub cold_score: f64,
    /// "clean" (reproducible, zero upload) | "evict" (verified copy in cloud) | "archive_then_evict" (upload then evict)
    pub next_step: String,
    pub recommended_action: String,
    pub category: String,
    pub artifact_id: Option<String>,
    pub reproducible_id: Option<String>,
    pub project: Option<String>,
    pub project_active: bool,
    pub restore_count: u64,
    pub reproducible: bool,
    pub factors: crate::scoring::DecisionFactors,
    pub explanation: String,
}

/// Multi-factor ranked candidates under managed roots: verified reproducibles first (when idle),
/// then verified archived files, then never-archived cold files.
pub fn cold_candidates(e: &Engine, limit: usize) -> Result<Vec<ColdCandidate>> {
    let ranked = crate::scoring::rank_candidates(e, None, limit)?;
    Ok(ranked
        .into_iter()
        .map(|r| {
            let next_step = match r.recommended_action.as_str() {
                "clean" => "clean".to_string(),
                "evict" => "evict".to_string(),
                _ => "archive_then_evict".to_string(),
            };
            ColdCandidate {
                path: r.path,
                size: r.size,
                idle_days: r.idle_days,
                cold_score: r.score,
                next_step,
                recommended_action: r.recommended_action,
                category: r.category,
                artifact_id: r.artifact_id,
                reproducible_id: r.reproducible_id,
                project: r.project,
                project_active: r.factors.project_active,
                restore_count: r.factors.restore_count,
                reproducible: r.factors.reproducible,
                factors: r.factors,
                explanation: r.explanation,
            }
        })
        .collect())
}

/// Bytes waiting in quarantine (on one volume, or everywhere): already scheduled to be freed.
pub fn pending_purge_bytes(e: &Engine, dev: Option<u64>) -> Result<u64> {
    let db = e.db();
    let a: i64 =
        db.query_row("SELECT COALESCE(SUM(size),0) FROM artifacts WHERE state='quarantined' AND (?1 IS NULL OR dev=?1)", [dev.map(|d| d as i64)], |r| {
            r.get(0)
        })?;
    let c: u64 = match dev {
        None => db.query_row("SELECT COALESCE(SUM(size),0) FROM cleanups WHERE state='quarantined'", [], |r| r.get::<_, i64>(0))?.max(0) as u64,
        Some(target_dev) => {
            let mut st = db.prepare("SELECT quarantine_path, size FROM cleanups WHERE state='quarantined'")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            let mut sum = 0u64;
            for r in rows {
                let (qp, sz) = r?;
                if std::fs::symlink_metadata(&qp).map(|m| m.dev() == target_dev).unwrap_or(false) {
                    sum = sum.saturating_add(sz.max(0) as u64);
                }
            }
            sum
        }
    };
    Ok((a.max(0) as u64).saturating_add(c))
}

/// Local footprint of the managed roots against `budgets.max_managed_bytes`.
#[derive(Debug, Clone, Serialize)]
pub struct ManagedBudget {
    /// Allocated bytes under the managed roots (quarantine included).
    pub used_bytes: u64,
    /// Of which already scheduled to be purged (in quarantine).
    pub pending_purge_bytes: u64,
    pub max_bytes: u64,
    /// Automation aims for this (max minus a hysteresis band) once over the limit.
    pub target_bytes: u64,
    pub over_budget: bool,
    pub measured_at: i64,
}

/// Uses the SQLite scan index + quarantine totals (`<1 ms`), falling back to `dir_usage` only if
/// no files have been scanned yet.
pub fn managed_budget(e: &Engine, max_age: i64) -> Result<ManagedBudget> {
    let t = now();
    let pending = pending_purge_bytes(e, None)?;
    let (file_cnt, db_alloc): (i64, i64) = {
        let db = e.db();
        db.query_row("SELECT COUNT(*), COALESCE(SUM(alloc_size),0) FROM files", [], |r| Ok((r.get(0)?, r.get(1)?)))?
    };
    let (used, at) = if file_cnt > 0 {
        ((db_alloc.max(0) as u64).saturating_add(pending), t)
    } else {
        let cached: Option<(u64, i64)> = crate::db::kv_get(&e.db(), "managed_usage")?
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| Some((v["used"].as_u64()?, v["at"].as_i64()?)));
        match cached {
            Some((u, at)) if t - at <= max_age => (u, at),
            _ => {
                let u: u64 = e.guard.roots().iter().map(|r| fsutil::dir_usage(r).1).sum();
                crate::db::kv_set(&e.db(), "managed_usage", &serde_json::json!({"used": u, "at": t}).to_string())?;
                (u, t)
            }
        }
    };
    let max = e.cfg.budgets.max_managed_bytes;
    let band = e.cfg.budgets.hysteresis_bytes.min(max / 10);
    Ok(ManagedBudget {
        used_bytes: used,
        pending_purge_bytes: pending,
        max_bytes: max,
        target_bytes: max.saturating_sub(band),
        over_budget: max > 0 && used.saturating_sub(pending) > max,
        measured_at: at,
    })
}

/// Forget the cached managed-usage measurement (after we moved bytes ourselves).
pub fn invalidate_managed_usage(e: &Engine) {
    let _ = e.db().execute("DELETE FROM kv WHERE key='managed_usage'", []);
}

pub fn relieve_pressure(e: &Engine) -> Result<PressureReport> {
    let mut rep = PressureReport { target_met: true, ..Default::default() };
    let evict_on = e.cfg.automation.pressure_eviction;
    let archive_on = e.cfg.automation.enabled && e.cfg.automation.archive_cold_when_over_budget;
    if !(evict_on || archive_on) || archive::automation_paused(e) {
        return Ok(rep);
    }
    // How many bytes must leave, per volume and for the managed-roots budget. Bytes already in
    // quarantine count as leaving: automation never purges early, it waits for the grace period.
    let mut deficits: Vec<(Option<u64>, u64, String)> = vec![];
    for v in volumes(e) {
        if !v.under_pressure {
            continue;
        }
        rep.volumes_under_pressure += 1;
        let target = v.min_free.saturating_add(v.reserved).saturating_add(e.cfg.budgets.hysteresis_bytes);
        let have = v.avail.saturating_add(v.pending_purge);
        deficits.push((Some(v.dev), target.saturating_sub(have), v.roots[0].clone()));
    }
    let mb = managed_budget(e, 600)?;
    if mb.over_budget {
        let eff = mb.used_bytes.saturating_sub(mb.pending_purge_bytes);
        deficits.push((None, eff.saturating_sub(mb.target_bytes), "managed roots".into()));
    }
    let mut touched = false;
    // Detect acute disk pressure (< 50% of min_free) on any managed volume.
    let acute = volumes(e).iter().any(|v| v.avail < v.min_free / 2);
    if acute && e.cfg.automation.enabled {
        if let Ok(pr) = archive::purge_due(e, false, true) {
            if pr.artifacts + pr.cleanups > 0 {
                e.log("acute_pressure_purge", None, None, serde_json::json!({"artifacts": pr.artifacts, "cleanups": pr.cleanups, "bytes": pr.bytes}));
                touched = true;
            }
        }
    }
    let ranked = crate::scoring::rank_candidates(e, None, 500)?;
    let same_dev = |p: &str, dev: Option<u64>| -> bool {
        match dev {
            None => true,
            Some(d) => std::fs::symlink_metadata(p).map(|m| m.dev() == d).unwrap_or(false),
        }
    };
    for (dev, need, label) in deficits {
        let mut freed = 0u64;
        // 1. Clean idle verified reproducibles (if opted in: zero upload, instant quarantine).
        if e.cfg.automation.auto_clean_reproducible {
            for c in ranked.iter().filter(|c| c.recommended_action == "clean" && same_dev(&c.path, dev)) {
                if freed >= need {
                    break;
                }
                match crate::repro::clean(e, &c.path) {
                    Ok(_) => {
                        freed += c.size;
                        rep.evicted += 1;
                        rep.bytes_quarantined += c.size;
                        touched = true;
                    }
                    Err(err) => e.log("pressure_skip", Some(&c.path), None, serde_json::json!({"reason": format!("{err:#}")})),
                }
            }
            // Under acute pressure, also clean reproducibles idle >= 1 day whose project wasn't touched in the last 24h.
            if acute && freed < need {
                let t = now();
                let extra: Vec<(String, i64)> = {
                    let db = e.db();
                    let mut st = db.prepare(
                        "SELECT r.path, r.size FROM reproducibles r
                         LEFT JOIN files f ON f.path = r.path
                         LEFT JOIN projects p ON p.id = f.project_id
                         WHERE r.state='present' AND r.size > 0
                           AND COALESCE(f.mtime, r.updated_at) <= ?1
                           AND COALESCE(p.last_activity, 0) <= ?1
                         ORDER BY r.size DESC LIMIT 50",
                    )?;
                    let v = st.query_map([t - 86_400], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<Vec<_>, _>>()?;
                    v
                };
                for (p, sz) in extra {
                    if freed >= need {
                        break;
                    }
                    if !same_dev(&p, dev) {
                        continue;
                    }
                    if crate::repro::clean(e, &p).is_ok() {
                        freed += sz.max(0) as u64;
                        rep.evicted += 1;
                        rep.bytes_quarantined += sz.max(0) as u64;
                        touched = true;
                    }
                }
            }
        }
        // 2. Evict verified archived files (into quarantine; purged after the grace period), ordered by multi-factor score.
        if evict_on && freed < need {
            for c in ranked.iter().filter(|c| c.recommended_action == "evict" && same_dev(&c.path, dev)) {
                if freed >= need {
                    break;
                }
                let Some(aid) = c.artifact_id.as_deref() else { continue };
                match archive::evict(e, aid) {
                    Ok(o) => {
                        freed += o.bytes;
                        rep.evicted += 1;
                        rep.bytes_quarantined += o.bytes;
                        touched = true;
                    }
                    Err(err) => e.log("pressure_skip", Some(&c.path), Some(aid), serde_json::json!({"reason": format!("{err:#}")})),
                }
            }
        }
        // 3. Still short: queue the coldest eligible files for archival; each is evicted by the
        //    transfer worker only after its cloud copy is verified (and only if eviction is on).
        if archive_on && freed < need {
            for c in ranked.iter().filter(|c| c.recommended_action == "archive_evict" && same_dev(&c.path, dev)) {
                if freed >= need {
                    break;
                }
                match archive::queue_archive(e, Path::new(&c.path), evict_on) {
                    Ok(q) if !q.already => {
                        freed += c.size;
                        rep.archive_queued += 1;
                        rep.bytes_queued += c.size;
                    }
                    Ok(_) => {}
                    Err(err) => e.log("pressure_skip", Some(&c.path), None, serde_json::json!({"reason": format!("{err:#}")})),
                }
            }
        }
        if freed < need {
            rep.target_met = false;
            let w = format!(
                "{}: {} more must be freed to meet the budget, and no more files can be moved safely (pinned, leased, protected, open, or not archivable)",
                label,
                crate::util::human_bytes(need - freed)
            );
            rep.warning = Some(w.clone());
            crate::db::kv_set(&e.db(), "pressure_warning", &w)?;
        }
    }
    if touched {
        invalidate_managed_usage(e);
    }
    if rep.target_met {
        e.db().execute("DELETE FROM kv WHERE key='pressure_warning'", [])?;
    }
    // Cache budget: archived-but-local bytes above max_cache_bytes (also quarantine only).
    if evict_on && e.cfg.budgets.max_cache_bytes > 0 {
        let mut cur = cache_bytes(e)?;
        let goal = e.cfg.budgets.max_cache_bytes * 9 / 10; // hysteresis
        if cur > e.cfg.budgets.max_cache_bytes {
            for a in candidates(e, None)? {
                if cur <= goal {
                    break;
                }
                if let Ok(o) = archive::evict(e, &a.id) {
                    cur = cur.saturating_sub(a.size);
                    rep.evicted += 1;
                    rep.bytes_quarantined += o.bytes;
                }
            }
        }
    }
    if rep.evicted + rep.archive_queued > 0 {
        e.log("pressure_relief", None, None, serde_json::to_value(&rep)?);
    }
    Ok(rep)
}

/// A regenerable cache outside the managed roots. Never touched by tierstore: shown with the
/// tool's own cleanup command so a person (or an agent, with the person's OK) can run it.
#[derive(Debug, Clone, Serialize)]
pub struct CacheSuggestion {
    pub name: String,
    pub path: String,
    pub alloc_bytes: u64,
    pub command: String,
    pub note: String,
}

pub fn cache_suggestions(home: &Path) -> Vec<CacheSuggestion> {
    let known: &[(&str, &str, &str, &str)] = &[
        ("Xcode DerivedData", "Library/Developer/Xcode/DerivedData", "rm -rf ~/Library/Developer/Xcode/DerivedData/*", "rebuilt by Xcode on the next build"),
        (
            "Xcode device support",
            "Library/Developer/Xcode/iOS DeviceSupport",
            "open Xcode › Settings › Platforms, or delete old versions",
            "re-downloaded when a device of that version connects",
        ),
        ("CoreSimulator caches", "Library/Developer/CoreSimulator/Caches", "xcrun simctl delete unavailable", "simulator runtimes are re-downloadable"),
        ("pip cache", "Library/Caches/pip", "pip cache purge", "packages are re-downloaded on install"),
        ("Hugging Face cache", ".cache/huggingface", "huggingface-cli delete-cache", "models are re-downloaded on first use"),
        ("Homebrew cache", "Library/Caches/Homebrew", "brew cleanup --prune=all", "bottles are re-downloaded on install"),
        ("npm cache", ".npm/_cacache", "npm cache clean --force", "packages are re-downloaded on install"),
        ("Yarn cache", "Library/Caches/Yarn", "yarn cache clean", "packages are re-downloaded on install"),
        ("Cargo registry", ".cargo/registry", "cargo cache --autoclean (cargo-cache) or delete ~/.cargo/registry/cache", "crates are re-downloaded on build"),
        ("Go module cache", "go/pkg/mod", "go clean -modcache", "modules are re-downloaded on build"),
        ("Gradle caches", ".gradle/caches", "rm -rf ~/.gradle/caches", "re-downloaded on build"),
        ("Playwright browsers", "Library/Caches/ms-playwright", "npx playwright uninstall --all", "re-installed with npx playwright install"),
        ("uv cache", ".cache/uv", "uv cache clean", "Python packages are re-downloaded on demand"),
        (
            "Docker Desktop disk",
            "Library/Containers/com.docker.docker/Data/vms",
            "docker system prune (add -a --volumes only if you are sure)",
            "images and build cache are rebuilt or re-pulled; volumes may hold data",
        ),
        (
            "Claude Code session transcripts",
            ".claude/projects",
            "review old transcripts in ~/.claude/projects before pruning",
            "unbounded agent session logs (protected; inspect before pruning)",
        ),
        (
            "Claude Code file history",
            ".claude/file-history",
            "review old snapshots in ~/.claude/file-history before pruning",
            "agent edit snapshots (protected; inspect before pruning)",
        ),
        (
            "Codex session logs",
            ".codex/sessions",
            "review old threads in ~/.codex/sessions before pruning",
            "agent session logs (protected; inspect before pruning)",
        ),
        (
            "Antigravity brain artifacts",
            ".gemini/antigravity/brain",
            "review old conversation artifacts in ~/.gemini/antigravity/brain",
            "agent artifacts and scratch files (protected; inspect before pruning)",
        ),
    ];
    known
        .iter()
        .filter_map(|(name, rel, cmd, note)| {
            let p = home.join(rel);
            let m = std::fs::symlink_metadata(&p).ok()?;
            if !m.is_dir() {
                return None;
            }
            let (_, alloc, _) = fsutil::dir_usage(&p);
            (alloc > 0).then(|| CacheSuggestion {
                name: name.to_string(),
                path: p.to_string_lossy().into(),
                alloc_bytes: alloc,
                command: cmd.to_string(),
                note: note.to_string(),
            })
        })
        .collect()
}

#[derive(Debug, Serialize)]
pub struct Reservation {
    pub reservation_id: String,
    pub bytes: u64,
    pub expires_at: i64,
    pub available_now: u64,
    pub enough_now: bool,
    pub evictable_bytes: u64,
}

pub fn reserve(e: &Engine, bytes: u64, path: Option<&str>, minutes: u64) -> Result<Reservation> {
    anyhow::ensure!(bytes > 0, "reservation bytes must be positive");
    let id = crate::util::rand_id();
    let exp = now() + minutes.clamp(1, 24 * 60) as i64 * 60;
    let probe = path.map(Path::new).or_else(|| e.guard.roots().first().map(|p| p.as_path()));
    let vol_space = probe.and_then(|p| fsutil::volume_space(p).ok());
    let avail = vol_space.map(|s| s.avail).unwrap_or(0);
    let cap = vol_space.map(|s| s.total).unwrap_or(1u64 << 46);
    anyhow::ensure!(bytes <= cap, "requested reservation ({bytes} B) exceeds volume capacity ({cap} B)");
    let others = reserved_bytes(e)?;
    let actor_reserved: u64 = {
        let db = e.db();
        let mut st = db.prepare("SELECT bytes FROM reservations WHERE holder=?1 AND expires_at > ?2")?;
        let rows = st.query_map(params![e.actor, now()], |r| r.get::<_, i64>(0))?;
        let mut total = 0u64;
        for r in rows {
            total = total.saturating_add(r?.max(0) as u64);
        }
        total
    };
    anyhow::ensure!(
        actor_reserved.saturating_add(bytes) <= cap,
        "total active reservations for {} ({} B) would exceed volume capacity ({cap} B)",
        e.actor,
        actor_reserved.saturating_add(bytes)
    );
    let evictable: i64 = e.db().query_row(
        &format!(
            "SELECT COALESCE(SUM(size),0) FROM artifacts WHERE state IN ('archived','restored','quarantined') AND pinned=0 AND {} IN (SELECT content_id FROM objects)",
            archive::OBJECT_CID_SQL
        ),
        [],
        |r| r.get(0),
    )?;
    {
        let db = e.db();
        db.execute(
            "INSERT INTO reservations(id, holder, bytes, path, expires_at, created_at) VALUES(?1,?2,?3,?4,?5,?6)",
            params![id, e.actor, bytes.min(i64::MAX as u64) as i64, path, exp, now()],
        )?;
        crate::journal::log(&db, &e.actor, "reserve_storage", path, None, serde_json::json!({"bytes": bytes, "reservation": id}))?;
    }
    Ok(Reservation {
        reservation_id: id,
        bytes,
        expires_at: exp,
        available_now: avail,
        enough_now: avail >= bytes.saturating_add(others).saturating_add(e.cfg.budgets.min_free_bytes),
        evictable_bytes: evictable as u64,
    })
}

pub fn release_reservation(e: &Engine, id: &str) -> Result<bool> {
    let db = e.db();
    let n = if crate::access::is_agent_actor(&e.actor) {
        db.execute("DELETE FROM reservations WHERE id=?1 AND holder=?2", params![id, e.actor])?
    } else {
        db.execute("DELETE FROM reservations WHERE id=?1", [id])?
    };
    crate::journal::log(&db, &e.actor, "release_storage", None, None, serde_json::json!({"reservation": id, "released": n > 0}))?;
    Ok(n > 0)
}

/// Apply an autonomous 3-zone storage preset (`balanced`, `aggressive`, `conservative`, or `off`).
/// Preserves user-defined approval rules whose names do not start with `"auto-"`.
pub fn apply_auto_preset(e: &mut Engine, mode: &str) -> Result<serde_json::Value> {
    use crate::config::ApprovalRule;
    let mut cfg = e.cfg.clone();
    // Preserve custom user rules while replacing preset auto-* rules idempotently.
    cfg.approvals.rules.retain(|r| !r.name.starts_with("auto-"));

    let auto_rules: Vec<ApprovalRule> = match mode {
        "balanced" => {
            cfg.automation.enabled = true;
            cfg.automation.pressure_eviction = true;
            cfg.automation.archive_cold_when_over_budget = true;
            cfg.automation.auto_clean_reproducible = true;
            cfg.automation.min_grace_hours = 24;
            cfg.archive.quarantine_hours = 24;
            cfg.archive.inactive_days = 14;
            cfg.archive.clean_inactive_days = 7;
            cfg.mcp.allow_archive = true;
            cfg.mcp.allow_restore = true;
            cfg.mcp.allow_regenerate = true;
            vec![
                ApprovalRule {
                    name: "auto-clean-reproducible".into(),
                    action: "clean".into(),
                    globs: vec![],
                    categories: vec![],
                    min_idle_days: 7,
                    max_files: 0,
                    max_bytes: 0,
                    agents: vec![],
                },
                ApprovalRule {
                    name: "auto-archive-cold".into(),
                    action: "archive".into(),
                    globs: vec![],
                    categories: vec![],
                    min_idle_days: 14,
                    max_files: 0,
                    max_bytes: 0,
                    agents: vec![],
                },
                ApprovalRule {
                    name: "auto-evict-cold-media-models".into(),
                    action: "archive_evict".into(),
                    globs: vec![],
                    categories: vec!["model_weights".into(), "dataset".into(), "archive".into(), "media".into(), "installer".into()],
                    min_idle_days: 14,
                    max_files: 0,
                    max_bytes: 50u64 << 30,
                    agents: vec![],
                },
            ]
        }
        "aggressive" => {
            cfg.automation.enabled = true;
            cfg.automation.pressure_eviction = true;
            cfg.automation.archive_cold_when_over_budget = true;
            cfg.automation.auto_clean_reproducible = true;
            cfg.automation.min_grace_hours = 6;
            cfg.archive.quarantine_hours = 6;
            cfg.archive.inactive_days = 7;
            cfg.archive.clean_inactive_days = 3;
            cfg.mcp.allow_archive = true;
            cfg.mcp.allow_restore = true;
            cfg.mcp.allow_regenerate = true;
            vec![
                ApprovalRule {
                    name: "auto-clean-reproducible".into(),
                    action: "clean".into(),
                    globs: vec![],
                    categories: vec![],
                    min_idle_days: 3,
                    max_files: 0,
                    max_bytes: 0,
                    agents: vec![],
                },
                ApprovalRule {
                    name: "auto-archive-cold".into(),
                    action: "archive".into(),
                    globs: vec![],
                    categories: vec![],
                    min_idle_days: 7,
                    max_files: 0,
                    max_bytes: 0,
                    agents: vec![],
                },
                ApprovalRule {
                    name: "auto-evict-cold-media-models".into(),
                    action: "archive_evict".into(),
                    globs: vec![],
                    categories: vec!["model_weights".into(), "dataset".into(), "archive".into(), "media".into(), "installer".into()],
                    min_idle_days: 7,
                    max_files: 0,
                    max_bytes: 100u64 << 30,
                    agents: vec![],
                },
            ]
        }
        "conservative" => {
            cfg.automation.enabled = true;
            cfg.automation.pressure_eviction = true;
            cfg.automation.archive_cold_when_over_budget = false;
            cfg.automation.auto_clean_reproducible = true;
            cfg.automation.min_grace_hours = 72;
            cfg.archive.quarantine_hours = 72;
            cfg.archive.inactive_days = 30;
            cfg.archive.clean_inactive_days = 14;
            cfg.mcp.allow_archive = true;
            cfg.mcp.allow_restore = true;
            cfg.mcp.allow_regenerate = false;
            vec![
                ApprovalRule {
                    name: "auto-clean-reproducible".into(),
                    action: "clean".into(),
                    globs: vec![],
                    categories: vec![],
                    min_idle_days: 14,
                    max_files: 0,
                    max_bytes: 0,
                    agents: vec![],
                },
                ApprovalRule {
                    name: "auto-archive-cold".into(),
                    action: "archive".into(),
                    globs: vec![],
                    categories: vec![],
                    min_idle_days: 30,
                    max_files: 0,
                    max_bytes: 0,
                    agents: vec![],
                },
            ]
        }
        "off" => {
            cfg.automation.enabled = false;
            cfg.automation.pressure_eviction = false;
            cfg.automation.archive_cold_when_over_budget = false;
            cfg.automation.auto_clean_reproducible = false;
            vec![]
        }
        other => anyhow::bail!("unknown auto preset {other:?} (expected balanced | aggressive | conservative | off)"),
    };

    let installed_names: Vec<String> = auto_rules.iter().map(|r| r.name.clone()).collect();
    cfg.approvals.rules.extend(auto_rules);
    e.set_config(cfg)?;
    let _ = crate::journal::log(&e.db(), &e.actor, "auto_preset", None, None, serde_json::json!({"mode": mode, "auto_rules": installed_names}));
    Ok(serde_json::json!({
        "mode": mode,
        "enabled": e.cfg.automation.enabled,
        "pressure_eviction": e.cfg.automation.pressure_eviction,
        "archive_cold_when_over_budget": e.cfg.automation.archive_cold_when_over_budget,
        "auto_clean_reproducible": e.cfg.automation.auto_clean_reproducible,
        "min_grace_hours": e.cfg.automation.min_grace_hours,
        "quarantine_hours": e.cfg.archive.quarantine_hours,
        "auto_rules": installed_names,
    }))
}
