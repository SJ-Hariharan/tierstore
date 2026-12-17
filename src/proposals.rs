//! Propose → approve → execute.
//!
//! An agent (or the policy engine) proposes `archive`, `archive_evict` or `evict` for some paths.
//! The proposal is a dry run: which files, how many bytes leave the disk, what is uploaded, what
//! is not eligible and why, and a plain risk note. A configured approval rule may approve it at
//! once ("safe classes"); otherwise it waits for a person (`tier approvals`, web UI, menu bar)
//! and a notification is posted. Execution re-checks everything (the dry run is advisory) and
//! runs as the proposing agent, so eviction always goes through quarantine and the automatic
//! grace period, whoever approved it.

use crate::access::Identity;
use crate::archive;
use crate::config::ApprovalRule;
use crate::engine::Engine;
use crate::util::now;
use anyhow::{Context, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub const ACTIONS: &[&str] = &["archive", "archive_evict", "evict", "clean"];
const MAX_ITEMS: usize = 2000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub path: String,
    pub size: u64,
    pub artifact_id: Option<String>,
    /// What execution will do for this file: archive | archive_evict | evict | skip
    pub step: String,
    pub eligible: bool,
    pub note: Option<String>,
    pub idle_days: u64,
    pub category: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Proposal {
    pub id: String,
    pub agent: String,
    pub action: String,
    pub reason: Option<String>,
    pub state: String,
    /// Bytes that leave the local disk once the grace period ends.
    pub bytes_reclaimed: u64,
    /// Bytes that will be uploaded first.
    pub bytes_uploaded: u64,
    pub files: usize,
    pub eligible_files: usize,
    pub risk: String,
    pub rule: Option<String>,
    pub decided_by: Option<String>,
    pub decided_at: Option<i64>,
    pub result: Option<Value>,
    pub created_at: i64,
    pub expires_at: i64,
    pub items: Vec<Item>,
}

fn idle_days(used: i64) -> u64 {
    ((now() - used).max(0) / 86_400) as u64
}

/// Expand a directory to the archivable files (or regenerable entries for `clean`) under it.
fn expand(e: &Engine, action: &str, p: &Path) -> Result<Vec<PathBuf>> {
    let m = std::fs::symlink_metadata(p);
    if !matches!(m, Ok(ref m) if m.is_dir()) {
        return Ok(vec![p.to_path_buf()]);
    }
    let canon = std::fs::canonicalize(p)?;
    if action == "clean" {
        let is_repro_dir =
            e.db().query_row("SELECT COUNT(*) FROM reproducibles WHERE path=?1 AND kind='dir'", [canon.to_string_lossy()], |r| r.get::<_, i64>(0)).unwrap_or(0)
                > 0;
        let is_regen_dir = e
            .db()
            .query_row("SELECT COUNT(*) FROM files WHERE path=?1 AND kind='dir' AND action='regenerate'", [canon.to_string_lossy()], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            > 0;
        if is_repro_dir || is_regen_dir {
            return Ok(vec![canon]);
        }
        // Check filesystem marker directly in case scan hasn't run yet.
        if let (Some(name), Some(parent)) = (canon.file_name().and_then(|n| n.to_str()), canon.parent()) {
            let names: std::collections::HashSet<String> =
                std::fs::read_dir(parent).ok().map(|rd| rd.flatten().filter_map(|x| x.file_name().to_str().map(String::from)).collect()).unwrap_or_default();
            if crate::classify::regenerable_dir(name, &canon, &names).is_some() {
                return Ok(vec![canon]);
            }
        }
        let like = format!("{}/%", crate::scan::like_escape(&canon.to_string_lossy()));
        let db = e.db();
        let mut st = db.prepare(
            "SELECT path FROM reproducibles WHERE state='present' AND path LIKE ?1 ESCAPE '\\'
             UNION
             SELECT path FROM files WHERE kind='dir' AND action='regenerate' AND path LIKE ?1 ESCAPE '\\'
             LIMIT ?2",
        )?;
        let v = st.query_map(params![like, MAX_ITEMS as i64], |r| r.get::<_, String>(0))?.map(|r| r.map(PathBuf::from)).collect::<Result<Vec<_>, _>>()?;
        return Ok(if v.is_empty() { vec![canon] } else { v });
    }
    let like = format!("{}/%", crate::scan::like_escape(&canon.to_string_lossy()));
    let db = e.db();
    let mut st = db.prepare("SELECT path FROM files WHERE kind='file' AND path LIKE ?1 ESCAPE '\\' ORDER BY size DESC LIMIT ?2")?;
    let v = st.query_map(params![like, MAX_ITEMS as i64], |r| r.get::<_, String>(0))?.map(|r| r.map(PathBuf::from)).collect::<Result<Vec<_>, _>>()?;
    Ok(v)
}

/// The dry run for one file or regenerable directory.
fn plan_item(e: &Engine, action: &str, p: &Path) -> Item {
    let mut it =
        Item { path: p.to_string_lossy().into(), size: 0, artifact_id: None, step: "skip".into(), eligible: false, note: None, idle_days: 0, category: None };
    if action == "clean" {
        let (full, root) = match e.guard.check_existing(p) {
            Ok(x) => x,
            Err(err) => {
                it.note = Some(format!("{err:#}"));
                return it;
            }
        };
        it.path = full.to_string_lossy().into();
        let Ok(m) = std::fs::symlink_metadata(&full) else {
            it.note = Some("not found on disk".into());
            return it;
        };
        if m.file_type().is_symlink() {
            it.note = Some("not eligible: symlink".into());
            return it;
        }
        let repro = crate::repro::get(e, &it.path).ok();
        if m.is_dir() {
            let (_, alloc, _) = crate::fsutil::dir_usage(&full);
            it.size = alloc;
            let (cat, is_regen, why) = if let (Some(name), Some(parent)) = (full.file_name().and_then(|n| n.to_str()), full.parent()) {
                let names: std::collections::HashSet<String> = std::fs::read_dir(parent)
                    .ok()
                    .map(|rd| rd.flatten().filter_map(|x| x.file_name().to_str().map(String::from)).collect())
                    .unwrap_or_default();
                match crate::classify::regenerable_dir(name, &full, &names) {
                    Some(c) => (c.category, c.action == crate::classify::action::REGENERATE, c.reason),
                    None => (
                        repro.as_ref().map(|r| r.category.clone()).unwrap_or_else(|| "other".into()),
                        repro.is_some(),
                        "not a recognised regenerable directory".into(),
                    ),
                }
            } else {
                ("other".into(), false, "invalid directory name".into())
            };
            it.category = Some(cat);
            if !is_regen {
                it.note = Some(format!("not eligible for clean: {why}"));
                return it;
            }
        } else if m.is_file() {
            it.size = m.len();
            let Some(r) = &repro else {
                it.note = Some("not eligible for clean: individual files must be registered with register_reproducible first".into());
                return it;
            };
            it.category = Some(r.category.clone());
        } else {
            it.note = Some("not eligible: unsupported file type".into());
            return it;
        }
        if matches!(crate::repro::is_git_blocked_for_clean(&full, &root, m.is_dir()), Ok(true) | Err(_)) {
            it.note = Some("not eligible: inside git work tree and not git-ignored".into());
            return it;
        }
        let held = if m.is_dir() { archive::is_dir_held(&e.db(), &it.path).unwrap_or(true) } else { archive::is_held(&e.db(), &it.path, None).unwrap_or(true) };
        if held {
            it.note = Some("not eligible: pinned or leased".into());
            return it;
        }
        if m.is_dir() {
            if let Ok(Some(prot)) = crate::repro::first_protected_descendant(&e.guard, &full) {
                it.note = Some(format!("not eligible: contains protected file ({})", prot.display()));
                return it;
            }
        }
        if let Some(why) = annotation_blocks(e, &it.path, action) {
            it.note = Some(why);
            return it;
        }
        if let Some(r) = &repro {
            for inp in &r.inputs {
                if std::fs::symlink_metadata(inp).is_err() && archive::resolve(&e.db(), inp, None).is_err() {
                    it.note = Some(format!("not eligible: required input missing ({inp})"));
                    return it;
                }
            }
        }
        let proj_act: Option<i64> = e
            .db()
            .query_row("SELECT MAX(last_activity) FROM projects WHERE ?1 = path OR ?1 LIKE (path || '/%')", [&it.path], |r| r.get::<_, Option<i64>>(0))
            .ok()
            .flatten();
        let used = proj_act.unwrap_or_else(|| {
            let dir_mt = std::os::unix::fs::MetadataExt::mtime(&m);
            if m.is_dir() {
                max_descendant_mtime(&full).unwrap_or(dir_mt).max(dir_mt)
            } else {
                dir_mt
            }
        });
        it.idle_days = idle_days(used);
        it.step = "clean".into();
        it.eligible = true;
        return it;
    }
    // A path that is not on disk may already be evicted: say so instead of "missing".
    let not_on_disk = |mut it: Item, err: anyhow::Error| -> Item {
        let found = archive::resolve(&e.db(), &it.path, None);
        match found {
            Ok(a) if a.state != archive::state::RESTORED && a.state != archive::state::ARCHIVED => {
                it.artifact_id = Some(a.id.clone());
                it.size = a.size;
                it.note = Some(format!("not on disk ({}); nothing to do", a.state));
            }
            _ => it.note = Some(format!("{err:#}")),
        }
        it
    };
    let full = match e.guard.check_existing(p) {
        Ok((full, _)) => full,
        Err(err) => return not_on_disk(it, err),
    };
    it.path = full.to_string_lossy().into();
    let meta = match crate::fsutil::regular_file_id(&full) {
        Ok(m) => m,
        Err(err) => return not_on_disk(it, err),
    };
    it.size = meta.size;
    let row: Option<(String, String, String, i64, Option<i64>)> = e
        .db()
        .query_row("SELECT category, action, reason, mtime, atime FROM files WHERE path=?1", [&it.path], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()
        .ok()
        .flatten();
    let mut used = meta.mtime_ns / 1_000_000_000;
    if let Some((cat, act, why, mt, at)) = &row {
        it.category = Some(cat.clone());
        used = used.max(*mt).max(at.unwrap_or(0));
        if act == "keep" && why.contains("git") {
            it.note = Some(format!("not eligible: {why}"));
            return it;
        }
        if act == "protected" {
            it.note = Some(format!("not eligible: protected ({why})"));
            return it;
        }
    }
    let art = archive::resolve(&e.db(), &it.path, None).ok().filter(|a| !matches!(a.state.as_str(), "failed" | "cancelled" | "source_changed"));
    if let Some(a) = &art {
        it.artifact_id = Some(a.id.clone());
        used = used.max(a.restored_at.unwrap_or(0));
    }
    it.idle_days = idle_days(used);
    if let Some(why) = annotation_blocks(e, &it.path, action) {
        it.note = Some(why);
        return it;
    }
    let held = archive::is_held(&e.db(), &it.path, art.as_ref().map(|a| a.id.as_str())).unwrap_or(true);
    let verified = art.as_ref().map(|a| matches!(a.state.as_str(), "archived" | "restored") && remote_verified(e, a)).unwrap_or(false);
    match action {
        "archive" => {
            if art.is_some() {
                it.note = Some(format!("already archived ({})", art.as_ref().map(|a| a.state.as_str()).unwrap_or("")));
            } else {
                it.step = "archive".into();
                it.eligible = true;
            }
        }
        "evict" | "archive_evict" => {
            if held {
                it.note = Some("not eligible: pinned or leased".into());
            } else if crate::fsutil::open_by_other_process(&full) == Some(true) {
                it.note = Some("not eligible: open in another process".into());
            } else if verified {
                it.step = "evict".into();
                it.eligible = true;
            } else if action == "archive_evict" && art.is_none() {
                it.step = "archive_evict".into();
                it.eligible = true;
            } else if action == "archive_evict" {
                it.note = Some(format!("archival in progress ({}); propose again later", art.as_ref().map(|a| a.state.as_str()).unwrap_or("")));
            } else {
                it.note = Some("not eligible: no verified cloud copy yet (propose archive_evict instead)".into());
            }
        }
        _ => {}
    }
    it
}

fn annotation_blocks(e: &Engine, path: &str, action: &str) -> Option<String> {
    let db = e.db();
    if matches!(action, "archive" | "evict" | "archive_evict") {
        if let Ok(Some(sens)) =
            db.query_row("SELECT sensitivity FROM artifacts WHERE path=?1 ORDER BY version DESC LIMIT 1", [path], |r| r.get::<_, String>(0)).optional()
        {
            if sens == "local_only" {
                return Some("not eligible: sensitivity is local_only".into());
            }
        }
    }
    let Ok(mut st) = db.prepare("SELECT target_type, target_path, importance, sensitivity FROM annotations WHERE target_path=?1 OR target_type='project'")
    else {
        return None;
    };
    let Ok(rows) =
        st.query_map([path], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?)))
    else {
        return None;
    };
    let tp = Path::new(path);
    for row in rows.flatten() {
        let applies = row.1 == path || (row.0 == "project" && tp.starts_with(Path::new(&row.1)));
        if !applies {
            continue;
        }
        if matches!(action, "archive" | "evict" | "archive_evict") && row.3.as_deref() == Some("local_only") {
            return Some("not eligible: annotated local_only".into());
        }
        if matches!(action, "clean" | "evict" | "archive_evict") && (row.2.as_deref() == Some("critical") || row.3.as_deref() == Some("authoritative")) {
            return Some("not eligible: protected by critical/authoritative annotation".into());
        }
    }
    None
}

fn max_descendant_mtime(dir: &Path) -> Option<i64> {
    let mut best: Option<i64> = None;
    let mut stack = vec![dir.to_path_buf()];
    let mut seen = 0usize;
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for ent in rd.flatten() {
            seen += 1;
            if seen > 5000 {
                return best;
            }
            let Ok(md) = ent.metadata() else { continue };
            let mt = std::os::unix::fs::MetadataExt::mtime(&md);
            best = Some(best.map_or(mt, |b| b.max(mt)));
            if md.is_dir() {
                stack.push(ent.path());
            }
        }
    }
    best
}

fn remote_verified(e: &Engine, a: &archive::Artifact) -> bool {
    let Ok(r) = archive::remote_ref(&e.db(), a) else {
        return false;
    };
    e.db().query_row("SELECT COUNT(*) FROM objects WHERE content_id=?1", [&r.object_cid], |x| x.get::<_, i64>(0)).map(|n| n > 0).unwrap_or(false)
}

fn risk_note(e: &Engine, action: &str, items: &[Item]) -> String {
    let ok: Vec<&Item> = items.iter().filter(|i| i.eligible).collect();
    let up: u64 = ok.iter().filter(|i| matches!(i.step.as_str(), "archive" | "archive_evict")).map(|i| i.size).sum();
    let gone: u64 = ok.iter().filter(|i| i.step != "archive").map(|i| i.size).sum();
    let clean_bytes: u64 = ok.iter().filter(|i| i.step == "clean").map(|i| i.size).sum();
    let mut parts = vec![];
    if up > 0 {
        let enc = e.cfg.backend.remote.as_deref().map(|r| r.contains("crypt")).unwrap_or(false);
        parts.push(format!(
            "{} will be uploaded to {}{}",
            crate::util::human_bytes(up),
            e.backend.as_ref().map(|b| b.describe()).unwrap_or_else(|| "the backend".into()),
            if enc { "" } else { " (not client-side encrypted)" }
        ));
    }
    if clean_bytes > 0 {
        let h = e.cfg.archive.quarantine_hours.max(e.cfg.automation.min_grace_hours);
        parts.push(format!(
            "{} of reproducible outputs move to quarantine for {h} h grace and can be restored from quarantine or rebuilt using recorded recipes",
            crate::util::human_bytes(clean_bytes)
        ));
    }
    if gone > clean_bytes {
        let h = e.cfg.archive.quarantine_hours.max(e.cfg.automation.min_grace_hours);
        parts.push(format!(
            "{} of local copies move to quarantine only after the cloud copy is verified, and are deleted after a {h} h grace period; until then and afterwards each file comes back with ensure_local or `tier undo`",
            crate::util::human_bytes(gone - clean_bytes)
        ));
    }
    let skipped = items.len() - ok.len();
    if skipped > 0 {
        parts.push(format!("{skipped} of {} files are not eligible and will be skipped (see items)", items.len()));
    }
    if action == "archive" && gone == 0 {
        parts.push("local copies are kept".into());
    }
    if parts.is_empty() {
        "nothing to do".into()
    } else {
        parts.join("; ")
    }
}

fn rule_matches(r: &ApprovalRule, agent: &Identity, action: &str, items: &[Item]) -> bool {
    if r.action != action {
        return false;
    }
    if !r.agents.is_empty() {
        let who = agent.agent.as_deref().unwrap_or(&agent.actor);
        if !r.agents.iter().any(|a| a == who || *a == agent.actor) {
            return false;
        }
    }
    let ok: Vec<&Item> = items.iter().filter(|i| i.eligible).collect();
    if ok.is_empty() {
        return false;
    }
    if r.max_files > 0 && ok.len() as u64 > r.max_files {
        return false;
    }
    if r.max_bytes > 0 && ok.iter().map(|i| i.size).sum::<u64>() > r.max_bytes {
        return false;
    }
    let globs = {
        let mut b = globset::GlobSetBuilder::new();
        for g in &r.globs {
            match globset::Glob::new(g) {
                Ok(g) => {
                    b.add(g);
                }
                Err(_) => return false,
            }
        }
        match b.build() {
            Ok(s) => s,
            Err(_) => return false,
        }
    };
    ok.iter().all(|i| {
        i.idle_days >= r.min_idle_days
            && (r.globs.is_empty() || globs.is_match(&i.path))
            && (r.categories.is_empty() || i.category.as_ref().map(|c| r.categories.contains(c)).unwrap_or(false))
    })
}

fn load(e: &Engine, id: &str) -> Result<Proposal> {
    let db = e.db();
    let p = db
        .query_row(
            "SELECT id, agent, action, items, bytes, risk, reason, state, rule, decided_by, decided_at, result, created_at, expires_at FROM proposals WHERE id=?1",
            [id],
            |r| {
                let items: String = r.get(3)?;
                let items: Vec<Item> = serde_json::from_str(&items).unwrap_or_default();
                let result: Option<String> = r.get(11)?;
                Ok(Proposal {
                    id: r.get(0)?,
                    agent: r.get(1)?,
                    action: r.get(2)?,
                    bytes_reclaimed: r.get::<_, i64>(4)? as u64,
                    bytes_uploaded: items.iter().filter(|i| i.eligible && matches!(i.step.as_str(), "archive" | "archive_evict")).map(|i| i.size).sum(),
                    files: items.len(),
                    eligible_files: items.iter().filter(|i| i.eligible).count(),
                    risk: r.get(5)?,
                    reason: r.get(6)?,
                    state: r.get(7)?,
                    rule: r.get(8)?,
                    decided_by: r.get(9)?,
                    decided_at: r.get(10)?,
                    result: result.and_then(|s| serde_json::from_str(&s).ok()),
                    created_at: r.get(12)?,
                    expires_at: r.get(13)?,
                    items,
                })
            },
        )
        .optional()?
        .with_context(|| format!("no such proposal {id}"))?;
    Ok(p)
}

pub fn get(e: &Engine, id: &str) -> Result<Proposal> {
    expire(e)?;
    load(e, id)
}

pub fn list(e: &Engine, state: Option<&str>, agent: Option<&str>, limit: i64) -> Result<Vec<Proposal>> {
    expire(e)?;
    let ids: Vec<String> = {
        let db = e.db();
        let mut st =
            db.prepare("SELECT id FROM proposals WHERE (?1 IS NULL OR state=?1) AND (?2 IS NULL OR agent=?2) ORDER BY created_at DESC, rowid DESC LIMIT ?3")?;
        let v = st.query_map(params![state, agent, limit], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    ids.iter().map(|id| load(e, id)).collect()
}

pub fn expire(e: &Engine) -> Result<u64> {
    Ok(e.db().execute("UPDATE proposals SET state='expired' WHERE state='pending' AND expires_at <= ?1", [now()])? as u64)
}

/// Create a proposal (dry run), auto-approve it if a rule allows, and execute approved ones.
pub fn propose(e: &Engine, who: &Identity, action: &str, paths: &[PathBuf], reason: Option<&str>) -> Result<Proposal> {
    anyhow::ensure!(ACTIONS.contains(&action), "action must be one of {}", ACTIONS.join(", "));
    anyhow::ensure!(!paths.is_empty(), "no paths given");
    let mut files = vec![];
    for p in paths {
        files.extend(expand(e, action, p)?);
        anyhow::ensure!(files.len() <= MAX_ITEMS, "too many files (max {MAX_ITEMS}); propose subdirectories");
    }
    let items: Vec<Item> = files.iter().map(|p| plan_item(e, action, p)).collect();
    let risk = risk_note(e, action, &items);
    let reclaim: u64 = items.iter().filter(|i| i.eligible && i.step != "archive").map(|i| i.size).sum();
    let paused = archive::automation_paused(e);
    let rule = if paused { None } else { e.cfg.approvals.rules.iter().find(|r| rule_matches(r, who, action, &items)).map(|r| r.name.clone()) };
    let id = crate::util::rand_id();
    let t = now();
    let exp = t + e.cfg.approvals.ttl_hours.max(1) as i64 * 3600;
    let state = if rule.is_some() { "approved" } else { "pending" };
    {
        let db = e.db();
        db.execute(
            "INSERT INTO proposals(id, agent, action, items, bytes, risk, reason, state, rule, decided_by, decided_at, created_at, expires_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            params![
                id,
                who.actor,
                action,
                serde_json::to_string(&items)?,
                reclaim as i64,
                risk,
                reason,
                state,
                rule,
                rule.as_ref().map(|r| format!("policy:{r}")),
                rule.as_ref().map(|_| t),
                t,
                exp
            ],
        )?;
        crate::journal::log(
            &db,
            &who.actor,
            "proposal_created",
            None,
            None,
            json!({"proposal": id, "action": action, "files": items.len(), "eligible": items.iter().filter(|i| i.eligible).count(), "bytes": reclaim, "auto_approved_by": rule}),
        )?;
    }
    if rule.is_some() {
        execute(e, &id)?;
    } else if items.iter().any(|i| i.eligible) {
        notify(e, &who.actor, action, items.iter().filter(|i| i.eligible).count(), reclaim, paused);
    }
    load(e, &id)
}

/// A person approves or rejects a pending proposal. Approval executes it as the proposing agent.
pub fn decide(e: &Engine, id: &str, approve: bool) -> Result<Proposal> {
    expire(e)?;
    let p = load(e, id)?;
    anyhow::ensure!(p.state == "pending", "proposal is {}, not pending", p.state);
    let st = if approve { "approved" } else { "rejected" };
    {
        let db = e.db();
        let n = db.execute("UPDATE proposals SET state=?1, decided_by=?2, decided_at=?3 WHERE id=?4 AND state='pending'", params![st, e.actor, now(), id])?;
        anyhow::ensure!(n == 1, "proposal changed meanwhile");
        crate::journal::log(
            &db,
            &e.actor,
            if approve { "proposal_approved" } else { "proposal_rejected" },
            None,
            None,
            json!({"proposal": id, "agent": p.agent}),
        )?;
    }
    if approve {
        execute(e, id)?;
    }
    load(e, id)
}

/// Run an approved proposal. Every item goes through the normal operation with all its checks.
fn execute(e: &Engine, id: &str) -> Result<()> {
    let p = load(e, id)?;
    anyhow::ensure!(p.state == "approved", "proposal is {}", p.state);
    if let Some(agent_id) = p.agent.strip_prefix("agent:") {
        let active: Option<bool> = e.db().query_row("SELECT revoked_at IS NULL FROM agents WHERE id=?1", [agent_id], |r| r.get(0)).optional()?;
        anyhow::ensure!(active == Some(true), "proposing agent '{}' has been revoked or removed", agent_id);
    }
    // Act as the proposing agent: never "interactive", so no immediate purge, ever.
    let ae = Engine::open_at(&e.data_dir, &p.agent)?;
    let mut out = vec![];
    let mut ok = 0;
    for it in p.items.iter().filter(|i| i.eligible) {
        let r: Result<Value> = match it.step.as_str() {
            "archive" => archive::queue_archive(&ae, Path::new(&it.path), false).map(|q| json!({"queued": q.artifact_id})),
            "archive_evict" => archive::queue_archive(&ae, Path::new(&it.path), true).map(|q| json!({"queued_with_evict": q.artifact_id})),
            "evict" => match &it.artifact_id {
                Some(aid) => archive::evict(&ae, aid).map(|o| json!({"quarantined": o.artifact_id, "bytes": o.bytes})),
                None => Err(anyhow::anyhow!("no artifact")),
            },
            "clean" => crate::repro::clean(&ae, &it.path).map(|cid| json!({"quarantined_cleanup": cid, "bytes": it.size})),
            other => Err(anyhow::anyhow!("unknown step {other}")),
        };
        match r {
            Ok(v) => {
                ok += 1;
                out.push(json!({"path": it.path, "ok": true, "result": v}));
            }
            Err(err) => out.push(json!({"path": it.path, "ok": false, "error": format!("{err:#}")})),
        }
    }
    let st = if ok > 0 { "executed" } else { "failed" };
    let db = e.db();
    db.execute("UPDATE proposals SET state=?1, result=?2 WHERE id=?3", params![st, json!(out).to_string(), id])?;
    crate::journal::log(&db, &p.agent, "proposal_executed", None, None, json!({"proposal": id, "ok": ok, "items": out.len(), "approved_by": p.decided_by}))?;
    Ok(())
}

/// Best-effort macOS notification; the text is ours only (no agent-supplied strings).
fn notify(e: &Engine, actor: &str, action: &str, files: usize, bytes: u64, paused: bool) {
    if !e.cfg.approvals.notify || !cfg!(target_os = "macos") {
        return;
    }
    let who: String = actor.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_' | '.')).take(40).collect();
    let msg = format!(
        "{who} proposes {action} of {files} file(s), {}{}. Review: tier approvals",
        crate::util::human_bytes(bytes),
        if paused { " (automation is paused)" } else { "" }
    );
    let script = format!("display notification \"{}\" with title \"Tierstore: approval needed\"", msg.replace(['"', '\\'], ""));
    let _ = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}
