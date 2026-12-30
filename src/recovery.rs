//! Startup recovery (idempotent; run by the daemon at start and by `tier recover`) and
//! registry reconstruction from remote manifests.

use crate::archive::{self, state, Manifest};
use crate::engine::Engine;
use crate::fsutil;
use crate::util::now;
use anyhow::Result;
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use std::path::Path;

#[derive(Debug, Default, Serialize)]
pub struct RecoveryReport {
    pub db_healthy: bool,
    pub requeued_uploads: u64,
    pub failed_downloads: u64,
    pub partials_removed: u64,
    pub evictions_resolved: u64,
    pub restores_resolved: u64,
    pub cleanups_resolved: u64,
    pub expired_leases: u64,
    pub notes: Vec<String>,
}

fn dead(pid: Option<i64>) -> bool {
    match pid {
        Some(p) if p == std::process::id() as i64 => false,
        Some(p) => !fsutil::pid_alive(p),
        None => true,
    }
}

/// Uploads whose worker process died (e.g. a short-lived `tier mcp` session that ended mid-upload)
/// go back to the queue; the daemon calls this every scheduler tick, not only at startup.
/// Only transfers whose worker pid is gone are touched, and a bundle is abandoned only when none
/// of its member transfers is running, so live workers are never disturbed.
pub fn requeue_dead_workers(e: &Engine) -> Result<u64> {
    let mut r = RecoveryReport::default();
    requeue_dead_transfers(e, &mut r, now())?;
    let nb = crate::bundle::recover(e)?;
    e.db().execute(
        "UPDATE artifacts SET state='queued', updated_at=?1 WHERE state='uploading' AND id NOT IN (SELECT artifact_id FROM transfers WHERE state='running')",
        [now()],
    )?;
    Ok(r.requeued_uploads + r.failed_downloads + nb as u64)
}

fn requeue_dead_transfers(e: &Engine, r: &mut RecoveryReport, t: i64) -> Result<()> {
    let running: Vec<(String, String, Option<i64>, String)> = {
        let db = e.db();
        let mut st = db.prepare("SELECT id, kind, worker_pid, artifact_id FROM transfers WHERE state='running'")?;
        let v = st.query_map([], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?)))?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    for (id, kind, pid, aid) in running {
        if !dead(pid) {
            continue;
        }
        let db = e.db();
        if kind == "upload" {
            db.execute(
                "UPDATE transfers SET state='queued', next_attempt_at=0, control=NULL, error='interrupted; restarted', updated_at=?1 WHERE id=?2",
                params![t, id],
            )?;
            r.requeued_uploads += 1;
        } else {
            db.execute("UPDATE transfers SET state='failed', error='interrupted', finished_at=?1, updated_at=?1 WHERE id=?2", params![t, id])?;
            r.failed_downloads += 1;
        }
        crate::journal::log(&db, &e.actor, "recovered_transfer", None, Some(&aid), serde_json::json!({"transfer": id, "kind": kind}))?;
    }
    Ok(())
}

pub fn recover(e: &Engine) -> Result<RecoveryReport> {
    let mut r = RecoveryReport { db_healthy: crate::db::healthy(&e.db())?, ..Default::default() };
    let t = now();

    // 1. Interrupted transfers.
    requeue_dead_transfers(e, &mut r, t)?;

    // 2. Interrupted restores: remove partial files (never exposed at the final path).
    let rs: Vec<(String, Option<String>, Option<i64>)> = {
        let db = e.db();
        let mut st = db.prepare("SELECT id, temp_path, worker_pid FROM restores WHERE state='running'")?;
        let v = st.query_map([], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    for (id, tmp, pid) in rs {
        if !dead(pid) {
            continue;
        }
        if let Some(tp) = tmp {
            let p = Path::new(&tp);
            if p.file_name().map(|n| n.to_string_lossy().starts_with(".tierstore-partial-")).unwrap_or(false) && p.exists() {
                std::fs::remove_file(p)?;
                r.partials_removed += 1;
            }
        }
        e.db().execute("UPDATE restores SET state='failed', error='interrupted', finished_at=?1 WHERE id=?2", params![t, id])?;
    }

    // 2b. Bundles interrupted before they were archived: members go back to the queue.
    let nb = crate::bundle::recover(e)?;
    if nb > 0 {
        r.notes.push(format!("{nb} interrupted bundle(s) abandoned; their files are queued again"));
    }

    // 3. Artifacts stuck mid-upload without a live transfer.
    e.db().execute(
        "UPDATE artifacts SET state='queued', updated_at=?1 WHERE state='uploading' AND id NOT IN (SELECT artifact_id FROM transfers WHERE state='running')",
        [t],
    )?;
    // Every queued/remote_verified artifact must have a transfer that will finish it.
    let orphans: Vec<(String, String, i64)> = {
        let db = e.db();
        let mut st = db.prepare(
            "SELECT id, path, size FROM artifacts WHERE state IN ('queued','remote_verified')
             AND id NOT IN (SELECT artifact_id FROM transfers WHERE kind='upload' AND state IN ('queued','running','paused'))",
        )?;
        let v = st.query_map([], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    for (aid, path, size) in orphans {
        e.db().execute(
            "INSERT INTO transfers(id, kind, artifact_id, path, bytes_total, state, created_at, updated_at) VALUES(?1,'upload',?2,?3,?4,'queued',?5,?5)",
            params![crate::util::rand_id(), aid, path, size, t],
        )?;
        r.requeued_uploads += 1;
    }

    // 4. Evictions interrupted between journal and rename.
    let ev: Vec<archive::Artifact> = {
        let db = e.db();
        let mut st = db.prepare(&format!("SELECT {} FROM artifacts WHERE state='evicting'", archive::COLS))?;
        let v = st.query_map([], archive::from_row)?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    for a in ev {
        let (id, path) = (a.id.clone(), a.path.clone());
        let orig_exists = std::fs::symlink_metadata(&path).is_ok();
        // The original counts only if it is still the same file with the archived content.
        let orig_same = crate::fsutil::regular_file_id(Path::new(&path)).map(|f| f.same_content_identity(&a.identity())).unwrap_or(false)
            && crate::hash::hash_file(Path::new(&path)).map(|(h, _)| h.b3 == a.content_id).unwrap_or(false);
        // The quarantine copy counts only if it holds the archived content: never trust whatever
        // file sits at that path after a crash.
        let quar_any = a.quarantine_path.as_deref().map(|q| crate::fsutil::regular_file_id(Path::new(q)).is_ok()).unwrap_or(false);
        let quar = quar_any && a.quarantine_path.as_deref().map(|q| same_content_at(Path::new(q), &a.content_id).is_some()).unwrap_or(false);
        let db = e.db();
        if orig_same {
            db.execute("UPDATE artifacts SET state='archived', quarantine_path=NULL, updated_at=?1 WHERE id=?2", params![t, id])?;
        } else if orig_exists && !quar {
            db.execute(
                "UPDATE artifacts SET state='source_changed', quarantine_path=NULL, updated_at=?1, error='a different file occupies the path after an interrupted eviction; remote copy kept' WHERE id=?2",
                params![t, id],
            )?;
            r.notes.push(format!("{path}: different file present after interrupted eviction; marked source_changed (remote copy kept, restore with --to)"));
        } else if quar {
            db.execute("UPDATE artifacts SET state='quarantined', quarantined_at=?1, updated_at=?1 WHERE id=?2", params![t, id])?;
        } else {
            // quarantine_path is cleared so purge can never remove a file that is not ours.
            db.execute(
                "UPDATE artifacts SET state='evicted', evicted_at=?1, updated_at=?1, quarantine_path=NULL, error='local copy not found during recovery; remote copy is verified' WHERE id=?2",
                params![t, id],
            )?;
            if quar_any {
                r.notes.push(format!(
                    "{path}: the file in quarantine does not match the archived content; left untouched at {}, artifact marked evicted (remote verified)",
                    a.quarantine_path.as_deref().unwrap_or("")
                ));
            } else {
                r.notes.push(format!("{path}: neither original nor quarantine present; marked evicted (remote verified)"));
            }
        }
        r.evictions_resolved += 1;
    }

    // 5. Restores interrupted (artifact left in 'restoring').
    let rr: Vec<archive::Artifact> = {
        let db = e.db();
        let mut st = db.prepare(&format!(
            "SELECT {} FROM artifacts WHERE state='restoring' AND id NOT IN (SELECT artifact_id FROM restores WHERE state='running')",
            archive::COLS
        ))?;
        let v = st.query_map([], archive::from_row)?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    for a in rr {
        let p = Path::new(&a.path);
        let mut new = if a.quarantine_path.as_deref().map(|q| Path::new(q).exists()).unwrap_or(false) { state::QUARANTINED } else { state::EVICTED };
        if let Ok((h, fid)) = crate::hash::hash_file(p) {
            if h.b3 == a.content_id {
                new = state::RESTORED;
                e.db().execute(
                    "UPDATE artifacts SET dev=?1, ino=?2, mtime_ns=?3, ctime_ns=?4 WHERE id=?5",
                    params![fid.dev as i64, fid.ino as i64, fid.mtime_ns, fid.ctime_ns, a.id],
                )?;
            }
        }
        e.db().execute("UPDATE artifacts SET state=?1, updated_at=?2 WHERE id=?3", params![new, t, a.id])?;
        r.restores_resolved += 1;
    }

    // 5b. 'quarantined' rows whose quarantine file is gone: a crash between the unlink and the
    //     state update in purge, or between the rename back and the update in a quarantine
    //     restore. Decide from what is on disk; never from the row alone.
    let qr: Vec<archive::Artifact> = {
        let db = e.db();
        let mut st = db.prepare(&format!("SELECT {} FROM artifacts WHERE state='quarantined'", archive::COLS))?;
        let v = st.query_map([], archive::from_row)?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    for a in qr {
        if a.quarantine_path.as_deref().map(|q| std::fs::symlink_metadata(q).is_ok()).unwrap_or(false) {
            continue;
        }
        if let Some(fid) = same_content_at(Path::new(&a.path), &a.content_id) {
            mark_restored_row(e, &a.id, &fid, t)?;
            r.notes.push(format!("{}: back at its path after an interrupted restore; marked restored", a.path));
        } else if remote_known(e, &a) {
            e.db().execute("UPDATE artifacts SET state='evicted', evicted_at=?1, quarantine_path=NULL, updated_at=?1 WHERE id=?2", params![t, a.id])?;
            r.notes.push(format!("{}: quarantine copy already removed (interrupted purge); marked evicted (remote verified)", a.path));
        } else {
            e.db().execute(
                "UPDATE artifacts SET error='quarantine copy missing and no verified remote object recorded; run `tier verify`', updated_at=?1 WHERE id=?2",
                params![t, a.id],
            )?;
            r.notes.push(format!("{}: quarantine copy missing and no verified remote object recorded (run `tier verify`)", a.path));
        }
        r.evictions_resolved += 1;
    }

    // 5c. 'evicted' rows whose content is back at the original path (a crash after a local-copy
    //     restore placed the file but before the row was updated).
    let er: Vec<archive::Artifact> = {
        let db = e.db();
        let mut st = db.prepare(&format!("SELECT {} FROM artifacts WHERE state='evicted'", archive::COLS))?;
        let v = st.query_map([], archive::from_row)?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    for a in er {
        if std::fs::symlink_metadata(&a.path).map(|m| m.is_file() && m.len() == a.size).unwrap_or(false) {
            if let Some(fid) = same_content_at(Path::new(&a.path), &a.content_id) {
                mark_restored_row(e, &a.id, &fid, t)?;
                r.restores_resolved += 1;
            }
        }
    }

    // 6. Cleanups interrupted mid-move.
    let cl: Vec<(String, String, String)> = {
        let db = e.db();
        let mut st = db.prepare("SELECT id, path, quarantine_path FROM cleanups WHERE state='moving'")?;
        let v = st.query_map([], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    for (id, _path, q) in cl {
        let db = e.db();
        if Path::new(&q).exists() {
            db.execute("UPDATE cleanups SET state='quarantined' WHERE id=?1", [&id])?;
            let _ = crate::repro::sync_cleanup_state(&db, &id, "quarantined");
        } else {
            db.execute("DELETE FROM cleanups WHERE id=?1", [&id])?;
        }
        r.cleanups_resolved += 1;
    }
    // 6b. Cleanups undone mid-rename: the directory is back at its path, the quarantine is empty.
    let cq: Vec<(String, String, String)> = {
        let db = e.db();
        let mut st = db.prepare("SELECT id, path, quarantine_path FROM cleanups WHERE state='quarantined'")?;
        let v = st.query_map([], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    for (id, path, q) in cq {
        let q_exists = std::fs::symlink_metadata(&q).is_ok();
        if q_exists {
            let db = e.db();
            let n = db.execute(
                "UPDATE reproducibles SET state='quarantined', cleanup_id=?1, updated_at=?2 WHERE path=?3 AND state='present'",
                params![id, t, path],
            )?;
            if n > 0 {
                r.cleanups_resolved += 1;
            }
        } else if std::fs::symlink_metadata(&path).map(|m| m.is_dir() || m.is_file()).unwrap_or(false) {
            let db = e.db();
            db.execute("UPDATE cleanups SET state='undone' WHERE id=?1", [&id])?;
            let _ = crate::repro::sync_cleanup_state(&db, &id, "undone");
            r.cleanups_resolved += 1;
        }
    }

    // 7. Expired leases and reservations.
    r.expired_leases = e.db().execute("DELETE FROM leases WHERE expires_at <= ?1", [t])? as u64;
    e.db().execute("DELETE FROM reservations WHERE expires_at <= ?1", [t])?;

    crate::db::kv_set(&e.db(), "last_recovery", &serde_json::to_string(&serde_json::json!({"ts": t, "report": &r}))?)?;
    e.log("recovery", None, None, serde_json::to_value(&r)?);
    Ok(r)
}

/// The file at `p`, if it is a regular file whose BLAKE3 is `cid`.
fn same_content_at(p: &Path, cid: &str) -> Option<fsutil::FileId> {
    let (h, fid) = crate::hash::hash_file(p).ok()?;
    (h.b3 == cid).then_some(fid)
}

fn remote_known(e: &Engine, a: &archive::Artifact) -> bool {
    let db = e.db();
    let Ok(rref) = archive::remote_ref(&db, a) else {
        return false;
    };
    db.query_row("SELECT COUNT(*) FROM objects WHERE content_id=?1", [&rref.object_cid], |r| r.get::<_, i64>(0)).map(|n| n > 0).unwrap_or(false)
}

fn mark_restored_row(e: &Engine, id: &str, fid: &fsutil::FileId, t: i64) -> Result<()> {
    e.db().execute(
        "UPDATE artifacts SET state='restored', restored_at=?1, updated_at=?1, dev=?2, ino=?3, mtime_ns=?4, ctime_ns=?5, quarantine_path=NULL, error=NULL WHERE id=?6",
        params![t, fid.dev as i64, fid.ino as i64, fid.mtime_ns, fid.ctime_ns, id],
    )?;
    Ok(())
}

/// Remove our own unverified uploads left in `staging/` by interrupted transfers (never user
/// data and never referenced by a manifest). Skips staging objects of transfers still running.
pub fn clean_staging(e: &Engine) -> Result<u64> {
    let Some(b) = e.backend.as_ref() else {
        return Ok(0);
    };
    // Only transfers we recorded and that are not running own a staging object.
    let ours: std::collections::HashSet<String> = {
        let db = e.db();
        let mut st = db.prepare("SELECT id FROM transfers WHERE kind='upload' AND state!='running'")?;
        let v = st.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<std::collections::HashSet<_>, _>>()?;
        v
    };
    let mut n = 0;
    for k in b.list("staging")? {
        let Some(name) = k.strip_prefix("staging/") else {
            continue;
        };
        // `staging/<32-hex transfer id>[.<temp suffix>]` of a transfer we recorded and that is not
        // running (the id is 128 random bits, so a match proves ownership); anything else is not ours.
        let (tid, rest) = name.split_at(name.len().min(32));
        if tid.len() != 32 || !tid.chars().all(|c| c.is_ascii_hexdigit()) || !(rest.is_empty() || rest.starts_with('.')) || !ours.contains(tid) {
            continue;
        }
        if b.delete(&k).is_ok() {
            n += 1;
        }
    }
    if n > 0 {
        e.log("staging_cleaned", None, None, serde_json::json!({"objects": n}));
    }
    Ok(n)
}

#[derive(Debug, Default, Serialize)]
pub struct RebuildReport {
    pub manifests: u64,
    pub bundles: u64,
    pub imported: u64,
    pub already_known: u64,
    pub objects_verified: u64,
    pub objects_missing: u64,
    pub unreadable: Vec<String>,
    /// Archived paths that are outside every managed root (restore refuses them until the root is re-added).
    pub outside_roots: u64,
    pub note: Option<String>,
}

/// Rebuild the artifact registry from `manifests/` on the backend. Never deletes anything.
pub fn rebuild_from_remote(e: &Engine) -> Result<RebuildReport> {
    let b = e.backend()?.clone();
    let mut rep = RebuildReport::default();
    let keys = b.list("manifests")?;
    for k in keys.iter().filter(|k| k.ends_with(".json")) {
        rep.manifests += 1;
        let m: Manifest = match b.get_bytes(k).and_then(|d| Ok(serde_json::from_slice(&d)?)) {
            Ok(m) => m,
            Err(err) => {
                rep.unreadable.push(format!("{k}: {err:#}"));
                continue;
            }
        };
        if m.artifact_id.len() != 32
            || !m.artifact_id.chars().all(|c| c.is_ascii_hexdigit())
            || m.content_id.len() != 64
            || (!m.chunks.is_empty() && m.object_key != "chunks")
            || (m.chunks.is_empty() && !crate::paths::valid_key(&m.object_key))
        {
            rep.unreadable.push(format!("{k}: invalid manifest fields"));
            continue;
        }
        let known: Option<String> = e.db().query_row("SELECT id FROM artifacts WHERE id=?1", [&m.artifact_id], |r| r.get(0)).optional()?;
        // Object verification by stat (size + provider MD5 when available).
        let comp = m.compression.as_deref().unwrap_or(if !m.chunks.is_empty() { "chunked" } else { "none" });
        let stored_sz = m.stored_size.unwrap_or(m.size);
        let ok = if !m.chunks.is_empty() {
            m.chunks.iter().all(|c| {
                b.stat(&c.remote_key)
                    .ok()
                    .flatten()
                    .map(|s| s.size == c.stored_size && s.md5.as_deref().zip(c.md5.as_deref()).map(|(rm, em)| rm.eq_ignore_ascii_case(em)).unwrap_or(true))
                    .unwrap_or(false)
            })
        } else if comp == "zstd" {
            b.stat(&m.object_key).ok().flatten().map(|s| s.size == stored_sz).unwrap_or(false)
        } else {
            match b.stat(&m.object_key) {
                Ok(Some(s)) => s.size == m.size && s.md5.as_deref().map(|x| x.eq_ignore_ascii_case(&m.md5)).unwrap_or(true),
                _ => false,
            }
        };
        if ok {
            rep.objects_verified += 1;
            let chunks_json = (!m.chunks.is_empty()).then(|| serde_json::to_string(&m.chunks).unwrap_or_default());
            let obj_md5 =
                if comp == "zstd" { b.stat(&m.object_key).ok().flatten().and_then(|s| s.md5).unwrap_or_else(|| m.md5.clone()) } else { m.md5.clone() };
            e.db().execute(
                "INSERT INTO objects(content_id,size,md5,backend,remote_key,verified_at,verify_method,compression,stored_size,chunks_json) VALUES(?1,?2,?3,?4,?5,?6,'manifest_stat',?7,?8,?9)
                 ON CONFLICT(content_id) DO NOTHING",
                params![m.content_id, m.size as i64, obj_md5, b.describe(), m.object_key, now(), comp, stored_sz as i64, chunks_json],
            )?;
        } else {
            rep.objects_missing += 1;
        }
        if known.is_some() {
            rep.already_known += 1;
            continue;
        }
        // Local state: if the original file is present with the same content it is "restored".
        let p = Path::new(&m.path);
        let (st, fid) = match crate::hash::hash_file(p) {
            Ok((h, fid)) if h.b3 == m.content_id => (state::RESTORED, Some(fid)),
            _ if ok => (state::EVICTED, None),
            _ => (state::MISSING_REMOTE, None),
        };
        let f = fid.unwrap_or(fsutil::FileId { dev: 0, ino: 0, size: m.size, mtime_ns: m.mtime_ns, ctime_ns: 0, mode: m.mode, nlink: 1 });
        e.db().execute(
            &format!(
                "INSERT INTO artifacts({}) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,0,0,NULL,NULL,NULL,?15,NULL,'recovery',?16,?16,NULL,NULL,NULL)",
                archive::COLS
            ),
            params![
                m.artifact_id,
                m.path,
                m.name,
                m.project,
                m.version,
                m.content_id,
                m.md5,
                m.size as i64,
                f.mode as i64,
                f.mtime_ns,
                f.dev as i64,
                f.ino as i64,
                f.ctime_ns,
                st,
                k,
                m.archived_at
            ],
        )?;
        rep.imported += 1;
        if m.provenance.is_some() || m.summary.is_some() || !m.tags.is_empty() {
            let tags_json = serde_json::to_string(&m.tags).unwrap_or_else(|_| "[]".into());
            let _ = e.db().execute(
                "INSERT OR IGNORE INTO annotations(id, target_type, target_path, provenance, summary, tags, actor, created_at, updated_at)
                 VALUES(?1, 'artifact', ?2, ?3, ?4, ?5, 'recovery', ?6, ?6)",
                params![crate::util::rand_id(), m.path, m.provenance, m.summary, tags_json, m.archived_at],
            );
        }
    }
    rebuild_bundles(e, &*b, &mut rep)?;
    e.log("rebuild_from_remote", None, None, serde_json::to_value(&rep)?);
    let roots = e.guard.roots();
    let paths: Vec<String> = {
        let db = e.db();
        let mut st = db.prepare("SELECT path FROM artifacts")?;
        let v = st.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    rep.outside_roots = paths.iter().filter(|p| !roots.iter().any(|r| Path::new(p).starts_with(r))).count() as u64;
    if rep.outside_roots > 0 {
        rep.note = Some(format!(
            "{} archived path(s) are outside the managed roots; restore refuses them until you re-add their folder with `tier roots add <dir>` (roots are never re-created from cloud data)",
            rep.outside_roots
        ));
    }
    Ok(rep)
}

/// Import members of every bundle manifest (`bundles/<id>.json`). Never deletes anything.
fn rebuild_bundles(e: &Engine, b: &dyn crate::backend::Backend, rep: &mut RebuildReport) -> Result<()> {
    let hex = |s: &str, n: usize| s.len() == n && s.chars().all(|c| c.is_ascii_hexdigit());
    for k in b.list("bundles")?.iter().filter(|k| k.ends_with(".json")) {
        rep.manifests += 1;
        let m: crate::bundle::BundleManifest = match b.get_bytes(k).and_then(|d| Ok(serde_json::from_slice(&d)?)) {
            Ok(m) => m,
            Err(err) => {
                rep.unreadable.push(format!("{k}: {err:#}"));
                continue;
            }
        };
        let mut end = 0u64;
        let members_ok = m.members.iter().all(|x| {
            let ok = hex(&x.artifact_id, 32) && hex(&x.content_id, 64) && x.offset == end;
            end = end.saturating_add(x.size);
            ok
        });
        if !hex(&m.bundle_id, 32) || !hex(&m.content_id, 64) || !crate::paths::valid_key(&m.object_key) || !members_ok || end != m.size {
            rep.unreadable.push(format!("{k}: invalid bundle manifest fields"));
            continue;
        }
        rep.bundles += 1;
        let ok = match b.stat(&m.object_key) {
            Ok(Some(s)) => s.size == m.size && s.md5.as_deref().map(|x| x.eq_ignore_ascii_case(&m.md5)).unwrap_or(true),
            _ => false,
        };
        if ok {
            rep.objects_verified += 1;
            e.db().execute(
                "INSERT INTO objects(content_id,size,md5,backend,remote_key,verified_at,verify_method) VALUES(?1,?2,?3,?4,?5,?6,'manifest_stat')
                 ON CONFLICT(content_id) DO NOTHING",
                params![m.content_id, m.size as i64, m.md5, b.describe(), m.object_key, now()],
            )?;
        } else {
            rep.objects_missing += 1;
        }
        e.db().execute(
            "INSERT INTO bundles(id, content_id, md5, size, members, state, manifest_key, created_at, updated_at) VALUES(?1,?2,?3,?4,?5,'archived',?6,?7,?7)
             ON CONFLICT(id) DO NOTHING",
            params![m.bundle_id, m.content_id, m.md5, m.size as i64, m.members.len() as i64, k, m.archived_at],
        )?;
        for x in &m.members {
            let known: Option<String> = e.db().query_row("SELECT id FROM artifacts WHERE id=?1", [&x.artifact_id], |r| r.get(0)).optional()?;
            if known.is_some() {
                rep.already_known += 1;
                continue;
            }
            let p = Path::new(&x.path);
            let (st, fid) = match crate::hash::hash_file(p) {
                Ok((h, fid)) if h.b3 == x.content_id => (state::RESTORED, Some(fid)),
                _ if ok => (state::EVICTED, None),
                _ => (state::MISSING_REMOTE, None),
            };
            let f = fid.unwrap_or(fsutil::FileId { dev: 0, ino: 0, size: x.size, mtime_ns: x.mtime_ns, ctime_ns: 0, mode: x.mode, nlink: 1 });
            e.db().execute(
                &format!(
                    "INSERT INTO artifacts({}) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,0,0,NULL,NULL,NULL,?15,NULL,'recovery',?16,?16,NULL,?17,?18)",
                    archive::COLS
                ),
                params![
                    x.artifact_id,
                    x.path,
                    x.name,
                    x.project,
                    x.version,
                    x.content_id,
                    x.md5,
                    x.size as i64,
                    f.mode as i64,
                    f.mtime_ns,
                    f.dev as i64,
                    f.ino as i64,
                    f.ctime_ns,
                    st,
                    k,
                    m.archived_at,
                    m.bundle_id,
                    x.offset as i64
                ],
            )?;
            rep.imported += 1;
        }
    }
    Ok(())
}
