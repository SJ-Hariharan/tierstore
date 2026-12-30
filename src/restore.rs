//! Restore: verified before exposure, atomic no-clobber placement, single-flight across
//! processes (several agents asking for the same artifact share one download).

use crate::archive::{self, state, Artifact};
use crate::backend::{self, Ctl, ErrKind};
use crate::engine::Engine;
use crate::fsutil;
use crate::util::now;
use anyhow::{bail, Context, Result};
use rusqlite::params;
use serde::Serialize;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

#[derive(Debug, Serialize, Clone)]
pub struct RestoreOutcome {
    pub artifact_id: String,
    pub path: String,
    /// already_present | from_quarantine | download
    pub method: String,
    pub bytes: u64,
    /// Lease protecting the restored file, when one was requested (release it when done).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<String>,
}

#[derive(Debug)]
pub struct Conflict(pub String);
impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "restore conflict: {}", self.0)
    }
}
impl std::error::Error for Conflict {}

pub fn is_conflict(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<Conflict>().is_some())
}

/// Not enough free space on the destination volume for a download.
#[derive(Debug)]
pub struct NoSpace {
    pub needed: u64,
    pub avail: u64,
}
impl std::fmt::Display for NoSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "insufficient local space: restoring needs {} but only {} is available; free space first (`tier reclaim`, `tier plan`) or restore elsewhere with --to",
            crate::util::human_bytes(self.needed),
            crate::util::human_bytes(self.avail)
        )
    }
}
impl std::error::Error for NoSpace {}

/// Headroom kept free beyond the restored file itself.
pub const RESTORE_MARGIN: u64 = 256 << 20;

/// First free sibling name for "keep both": `name (restored).ext`, `name (restored 2).ext`, …
pub fn keep_both_path(p: &Path) -> PathBuf {
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = p.extension().map(|x| format!(".{}", x.to_string_lossy())).unwrap_or_default();
    let dir = p.parent().unwrap_or(Path::new("/"));
    (1..)
        .map(|n| dir.join(if n == 1 { format!("{stem} (restored){ext}") } else { format!("{stem} (restored {n}){ext}") }))
        .find(|c| std::fs::symlink_metadata(c).is_err())
        .unwrap_or_else(|| dir.join(format!("{stem} (restored){ext}")))
}

/// A verified local copy of the same content (original path or another artifact with the same
/// content id still on disk), so a second restore never downloads it again.
fn local_copy_source(e: &Engine, a: &Artifact, dest: &Path) -> Option<PathBuf> {
    let rows: Vec<Artifact> = {
        let db = e.db();
        let mut st = db.prepare(&format!("SELECT {} FROM artifacts WHERE content_id=?1 AND state IN ('archived','restored')", archive::COLS)).ok()?;
        let v = st.query_map([&a.content_id], archive::from_row).ok()?.flatten().collect();
        v
    };
    rows.into_iter()
        .map(|x| (PathBuf::from(&x.path), x))
        .find(|(p, x)| p != dest && fsutil::regular_file_id(p).map(|f| f.same_content_identity(&x.identity())).unwrap_or(false))
        .map(|(p, _)| p)
}

pub struct Opts<'a> {
    pub dest: Option<&'a Path>,
    pub lease_minutes: u64,
    pub ctl: &'a Ctl<'a>,
}

pub fn restore(e: &Engine, artifact_id: &str, o: &Opts) -> Result<RestoreOutcome> {
    let a0 = archive::load(&e.db(), artifact_id)?;
    let original = PathBuf::from(&a0.path);
    let to_original = o.dest.map(|d| crate::paths::absolute_lexical(d).map(|x| x == original).unwrap_or(false)).unwrap_or(true);
    let (dest, _root) = e.guard.check_destination(o.dest.unwrap_or(&original))?;
    // Single flight: one restore per content at a time across all processes.
    let _lock = fsutil::lock_exclusive(&e.lock_path(&format!("restore-{}.lock", a0.content_id)))?;
    let a = archive::load(&e.db(), artifact_id)?; // re-read after waiting
    let mut out = restore_locked(e, &a, &dest, to_original, o)?;
    if o.lease_minutes > 0 {
        let mins = o.lease_minutes.min(e.cfg.mcp.max_lease_minutes.max(1));
        out.lease_id = Some(acquire_lease(e, &out.path, Some(&a.id), mins)?);
    }
    Ok(out)
}

fn restore_locked(e: &Engine, a: &Artifact, dest: &Path, to_original: bool, o: &Opts) -> Result<RestoreOutcome> {
    let ds = dest.to_string_lossy().to_string();
    // Existing destination: identical content is success, anything else is a conflict.
    if let Ok(m) = std::fs::symlink_metadata(dest) {
        if !m.file_type().is_file() {
            return Err(conflict(e, a, &ds, "destination exists and is not a regular file"));
        }
        if m.len() == a.size {
            let (h, fid) = crate::hash::hash_file(dest)?;
            if h.b3 == a.content_id {
                if to_original && matches!(a.state.as_str(), "evicted" | "quarantined" | "restoring") {
                    mark_restored(e, a, &fid)?;
                }
                return Ok(RestoreOutcome { artifact_id: a.id.clone(), path: ds, method: "already_present".into(), bytes: 0, lease_id: None });
            }
        }
        return Err(conflict(e, a, &ds, "destination exists with different content; choose another destination"));
    }
    if !matches!(a.state.as_str(), "archived" | "restored" | "quarantined" | "evicted" | "restoring" | "missing_remote") {
        bail!("artifact is {} and cannot be restored", a.state);
    }
    // Create missing parent directories, then make sure they still resolve inside the root.
    let parent = dest.parent().context("no parent")?;
    if !parent.exists() {
        std::fs::create_dir_all(parent)?;
    }
    let cparent = std::fs::canonicalize(parent)?;
    anyhow::ensure!(cparent == parent, "destination directory changed while restoring");
    e.guard.check_destination(dest)?;

    // Fast path: still in quarantine on the same volume.
    if to_original && a.state == state::QUARANTINED {
        if let Some(q) = &a.quarantine_path {
            let qp = PathBuf::from(q);
            if let Ok(fid) = fsutil::regular_file_id(&qp) {
                // Hash before placing: metadata alone cannot prove the quarantined bytes are intact.
                let intact = fid.ino == a.ino
                    && fid.size == a.size
                    && fid.mtime_ns == a.mtime_ns
                    && crate::hash::hash_file(&qp).map(|(h, f2)| h.b3 == a.content_id && f2.same_content_identity(&fid)).unwrap_or(false);
                if intact {
                    fsutil::rename_noclobber(&qp, dest).map_err(|err| conflict_or(e, a, &ds, err))?;
                    crate::failpoint::hit("restore.quarantine.after_rename")?;
                    let fid2 = fsutil::regular_file_id(dest)?;
                    if !(fid2.ino == fid.ino && fid2.size == fid.size && fid2.mtime_ns == fid.mtime_ns) {
                        bail!("quarantined file changed while it was being restored; it is now at {ds} — run `tier verify`");
                    }
                    let fid = fid2;
                    mark_restored(e, a, &fid)?;
                    e.log("restored", Some(&ds), Some(&a.id), serde_json::json!({"method": "from_quarantine"}));
                    return Ok(RestoreOutcome { artifact_id: a.id.clone(), path: ds, method: "from_quarantine".into(), bytes: 0, lease_id: None });
                }
            }
        }
    }

    // Already on disk elsewhere (same content, unchanged since archival): copy locally — an APFS
    // clone when possible — and verify, instead of downloading again.
    if let Some(src) = local_copy_source(e, a, dest) {
        let tmp = parent.join(format!(".tierstore-partial-{}", crate::util::rand_id()));
        let res = (|| -> Result<()> {
            std::fs::copy(&src, &tmp)?;
            let (h, _) = crate::hash::hash_file(&tmp)?;
            anyhow::ensure!(h.b3 == a.content_id, "local copy changed; falling back to download");
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(a.mode & 0o777))?;
            fsutil::set_mtime(&tmp, a.mtime_ns)?;
            fsutil::rename_noclobber(&tmp, dest).map_err(|err| conflict_or(e, a, &ds, err))?;
            crate::failpoint::hit("restore.local_copy.after_rename")
        })();
        match res {
            Ok(()) => {
                let fid = fsutil::regular_file_id(dest)?;
                if to_original {
                    mark_restored(e, a, &fid)?;
                }
                e.log("restored", Some(&ds), Some(&a.id), serde_json::json!({"method": "local_copy", "source": src}));
                return Ok(RestoreOutcome { artifact_id: a.id.clone(), path: ds, method: "local_copy".into(), bytes: 0, lease_id: None });
            }
            Err(x) if is_conflict(&x) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(x);
            }
            Err(_) => {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }

    let avail = fsutil::volume_space(parent).map(|v| v.avail).unwrap_or(u64::MAX);
    let avail = fault_avail(e).unwrap_or(avail);
    if avail < a.size.saturating_add(RESTORE_MARGIN) {
        return Err(anyhow::Error::new(NoSpace { needed: a.size.saturating_add(RESTORE_MARGIN), avail }));
    }

    let b = e.backend()?.clone();
    let rref = crate::archive::remote_ref(&e.db(), a)?;
    let rid = crate::util::rand_id();
    let tmp = parent.join(format!(".tierstore-partial-{rid}"));
    let ts = tmp.to_string_lossy().to_string();
    {
        let db = e.db();
        db.execute(
            "INSERT INTO restores(id, artifact_id, dest, temp_path, state, actor, started_at, worker_pid) VALUES(?1,?2,?3,?4,'running',?5,?6,?7)",
            params![rid, a.id, ds, ts, e.actor, now(), std::process::id() as i64],
        )?;
        db.execute(
            "INSERT INTO transfers(id, kind, artifact_id, path, bytes_total, state, created_at, started_at, updated_at, worker_pid) VALUES(?1,'download',?2,?3,?4,'running',?5,?5,?5,?6)",
            params![rid, a.id, ds, a.size as i64, now(), std::process::id() as i64],
        )?;
        if to_original {
            db.execute("UPDATE artifacts SET state=?1, updated_at=?2 WHERE id=?3", params![state::RESTORING, now(), a.id])?;
        }
    }
    crate::failpoint::hit("restore.after_rows")?;
    let progress_db = std::sync::Mutex::new(std::time::Instant::now());
    let rid2 = rid.clone();
    let prog = |n: u64| {
        if let Ok(mut t) = progress_db.lock() {
            if t.elapsed().as_millis() >= 500 {
                *t = std::time::Instant::now();
                let _ = e.db().execute("UPDATE transfers SET bytes_done=?1, updated_at=?2 WHERE id=?3", params![n as i64, now(), rid2]);
            }
        }
        (o.ctl.progress)(n);
    };
    let ctl = Ctl { progress: &prog, cancel: o.ctl.cancel, bwlimit_bps: e.cfg.transfers.download_kbps * 1024 };
    let res = (|| -> Result<()> {
        let mut f = fsutil::create_excl(&tmp)?;
        let (b3, n) = if rref.is_chunked() {
            let n = crate::chunks::download_and_reassemble(e, &rref.chunks, &mut f, &a.content_id, &ctl)?;
            (a.content_id.clone(), n)
        } else if rref.compression == "zstd" && rref.offset.is_none() {
            let ztmp = parent.join(format!(".tierstore-zst-{rid}"));
            let zres = (|| -> Result<(String, u64)> {
                let mut zf = fsutil::create_excl(&ztmp)?;
                let (_, zsz) = b.get_file(&rref.key, &mut zf, &ctl)?;
                drop(zf);
                if zsz != rref.object_size {
                    return Err(backend::err(ErrKind::Corrupt, "downloaded compressed size does not match recorded object"));
                }
                crate::compress::decompress_zstd_to_file(&ztmp, &mut f)
            })();
            let _ = std::fs::remove_file(&ztmp);
            zres?
        } else {
            match rref.offset {
                // A bundle member: read exactly its byte range of the bundle object.
                Some(off) => {
                    let mut w = std::io::BufWriter::new(&mut f);
                    let r = b.get_range(&rref.key, off, rref.size, &mut w, &ctl)?;
                    std::io::Write::flush(&mut w)?;
                    r
                }
                None => b.get_file(&rref.key, &mut f, &ctl)?,
            }
        };
        drop(f);
        if n != a.size || b3 != a.content_id {
            return Err(backend::err(ErrKind::Corrupt, "downloaded content does not match the archived hash"));
        }
        crate::failpoint::hit("restore.after_download")?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(a.mode & 0o777))?;
        fsutil::set_mtime(&tmp, a.mtime_ns)?;
        fsutil::rename_noclobber(&tmp, dest).map_err(|err| conflict_or(e, a, &ds, err))?;
        crate::failpoint::hit("restore.after_rename")?;
        fsutil::fsync_dir(parent);
        Ok(())
    })();
    match res {
        Ok(()) => {
            let fid = fsutil::regular_file_id(dest)?;
            {
                let db = e.db();
                db.execute("UPDATE restores SET state='done', finished_at=?1 WHERE id=?2", params![now(), rid])?;
                db.execute("UPDATE transfers SET state='done', bytes_done=bytes_total, finished_at=?1, updated_at=?1 WHERE id=?2", params![now(), rid])?;
            }
            if to_original {
                mark_restored(e, a, &fid)?;
                crate::failpoint::hit("restore.after_mark_restored")?;
                // The quarantined copy (if any) is now redundant local data: drop it.
                if let Some(q) = &a.quarantine_path {
                    let qp = Path::new(q);
                    if qp.components().any(|c| c.as_os_str() == ".tierstore") && qp.exists() {
                        let _ = std::fs::remove_file(qp);
                    }
                }
            }
            e.log(if to_original { "restored" } else { "restored_copy" }, Some(&ds), Some(&a.id), serde_json::json!({"method": "download", "bytes": a.size}));
            Ok(RestoreOutcome { artifact_id: a.id.clone(), path: ds, method: "download".into(), bytes: a.size, lease_id: None })
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            let kind = backend::kind_of(&err);
            let st = if is_conflict(&err) { "conflict" } else { "failed" };
            {
                let db = e.db();
                db.execute("UPDATE restores SET state=?1, error=?2, finished_at=?3 WHERE id=?4", params![st, format!("{err:#}"), now(), rid])?;
                db.execute(
                    "UPDATE transfers SET state='failed', error=?1, finished_at=?2, updated_at=?2 WHERE id=?3",
                    params![format!("{err:#}"), now(), rid],
                )?;
                if to_original {
                    let back = if kind == Some(ErrKind::NotFound) {
                        state::MISSING_REMOTE
                    } else if a.state == state::RESTORING {
                        // recovered from an earlier crash: work out the real state
                        if a.quarantine_path.as_deref().map(|q| Path::new(q).exists()).unwrap_or(false) {
                            state::QUARANTINED
                        } else {
                            state::EVICTED
                        }
                    } else {
                        a.state.as_str()
                    };
                    db.execute("UPDATE artifacts SET state=?1, error=?2, updated_at=?3 WHERE id=?4", params![back, format!("{err:#}"), now(), a.id])?;
                }
            }
            e.log("restore_failed", Some(&ds), Some(&a.id), serde_json::json!({"error": format!("{err:#}")}));
            Err(err)
        }
    }
}

fn mark_restored(e: &Engine, a: &Artifact, fid: &fsutil::FileId) -> Result<()> {
    e.db().execute(
        "UPDATE artifacts SET state=?1, restored_at=?2, updated_at=?2, dev=?3, ino=?4, mtime_ns=?5, ctime_ns=?6, quarantine_path=NULL, error=NULL, restore_count=restore_count+1 WHERE id=?7",
        params![state::RESTORED, now(), fid.dev as i64, fid.ino as i64, fid.mtime_ns, fid.ctime_ns, a.id],
    )?;
    crate::context::refresh_catalog_for(e, Path::new(&a.path));
    Ok(())
}

fn conflict(e: &Engine, a: &Artifact, dest: &str, why: &str) -> anyhow::Error {
    e.log("restore_conflict", Some(dest), Some(&a.id), serde_json::json!({"reason": why}));
    anyhow::Error::new(Conflict(format!("{dest}: {why}")))
}

fn conflict_or(e: &Engine, a: &Artifact, dest: &str, err: anyhow::Error) -> anyhow::Error {
    let exists = err.chain().any(|c| c.downcast_ref::<std::io::Error>().map(|io| io.raw_os_error() == Some(libc::EEXIST)).unwrap_or(false));
    if exists {
        conflict(e, a, dest, "destination appeared while restoring; left untouched")
    } else {
        err
    }
}

pub fn acquire_lease(e: &Engine, path: &str, artifact_id: Option<&str>, minutes: u64) -> Result<String> {
    let id = crate::util::rand_id();
    let exp = now() + (minutes.max(1) as i64) * 60;
    let db = e.db();
    db.execute(
        "INSERT INTO leases(id, artifact_id, path, holder, expires_at, created_at) VALUES(?1,?2,?3,?4,?5,?6)",
        params![id, artifact_id, path, e.actor, exp, now()],
    )?;
    crate::journal::log(&db, &e.actor, "lease_acquired", Some(path), artifact_id, serde_json::json!({"lease_id": id, "expires_at": exp}))?;
    Ok(id)
}

pub fn release_lease(e: &Engine, id: &str) -> Result<bool> {
    let db = e.db();
    let n = if crate::access::is_agent_actor(&e.actor) {
        db.execute("DELETE FROM leases WHERE id=?1 AND holder=?2", params![id, e.actor])?
    } else {
        db.execute("DELETE FROM leases WHERE id=?1", [id])?
    };
    crate::journal::log(&db, &e.actor, "lease_released", None, None, serde_json::json!({"lease_id": id, "found": n > 0}))?;
    Ok(n > 0)
}

/// Release every lease on `path` or below it. With `own_only`, only leases this actor holds (agents
/// must not drop leases the user or another agent relies on). Returns how many were released.
pub fn release_leases_under(e: &Engine, path: &Path, own_only: bool) -> Result<usize> {
    // Leases are stored under canonical paths (/var → /private/var etc.); match the same form.
    let p = std::fs::canonicalize(path).or_else(|_| crate::paths::absolute_lexical(path))?;
    let ps = p.to_string_lossy().to_string();
    let like = format!("{}/%", crate::scan::like_escape(&ps));
    let db = e.db();
    let n =
        db.execute("DELETE FROM leases WHERE (path=?1 OR path LIKE ?2 ESCAPE '\\') AND (?3 = 0 OR holder = ?4)", params![ps, like, own_only as i64, e.actor])?;
    crate::journal::log(&db, &e.actor, "lease_released", Some(&ps), None, serde_json::json!({"count": n}))?;
    Ok(n)
}

pub fn set_pin(e: &Engine, a: &Artifact, pinned: bool) -> Result<()> {
    let db = e.db();
    db.execute("UPDATE artifacts SET pinned=?1, updated_at=?2 WHERE path=?3", params![pinned as i64, now(), a.path])?;
    crate::journal::log(&db, &e.actor, if pinned { "pinned" } else { "unpinned" }, Some(&a.path), Some(&a.id), serde_json::json!({}))?;
    Ok(())
}

/// Latest restorable version of every artifact under `prefix` (directory or project restore).
pub fn artifacts_under(e: &Engine, prefix: &Path) -> Result<Vec<Artifact>> {
    // Paths are recorded canonically (/var/... is stored as /private/var/...).
    let p = crate::paths::absolute_lexical(prefix)?;
    let p = std::fs::canonicalize(&p).unwrap_or(p);
    let like = format!("{}/%", crate::scan::like_escape(&p.to_string_lossy()));
    let db = e.db();
    let mut st = db.prepare(&format!(
        "SELECT {} FROM artifacts a WHERE path LIKE ?1 ESCAPE '\\' AND state IN ('evicted','quarantined','missing_remote')
         AND version = (SELECT MAX(version) FROM artifacts b WHERE b.path = a.path AND b.state NOT IN ('failed','cancelled','source_changed')) ORDER BY path",
        archive::COLS
    ))?;
    let v = st.query_map([like], archive::from_row)?.collect::<Result<Vec<_>, _>>()?;
    Ok(v)
}

#[derive(Debug, Serialize, Default)]
pub struct BatchReport {
    pub restored: Vec<RestoreOutcome>,
    pub conflicts: Vec<String>,
    pub failed: Vec<String>,
}

pub fn restore_many(e: &Engine, arts: &[Artifact], lease_minutes: u64) -> BatchReport {
    let cancel = AtomicBool::new(false);
    let ctl = backend::noop_ctl(&cancel);
    if arts.len() <= 1 {
        let mut rep = BatchReport::default();
        for a in arts {
            match restore(e, &a.id, &Opts { dest: None, lease_minutes, ctl: &ctl }) {
                Ok(o) => rep.restored.push(o),
                Err(err) if is_conflict(&err) => rep.conflicts.push(format!("{}: {err:#}", a.path)),
                Err(err) => rep.failed.push(format!("{}: {err:#}", a.path)),
            }
        }
        return rep;
    }
    struct InflightGuard<'a>(&'a std::sync::Mutex<u64>, u64);
    impl Drop for InflightGuard<'_> {
        fn drop(&mut self) {
            if self.1 > 0 {
                let mut g = self.0.lock().unwrap_or_else(|p| p.into_inner());
                *g = g.saturating_sub(self.1);
            }
        }
    }

    let workers = e.cfg.transfers.concurrency.clamp(1, 4).min(arts.len());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let inflight = std::sync::Mutex::new(0u64);
    let slots: std::sync::Mutex<Vec<Option<Result<RestoreOutcome>>>> = std::sync::Mutex::new((0..arts.len()).map(|_| None).collect());
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if idx >= arts.len() {
                    break;
                }
                let a = &arts[idx];
                let _guard = if a.state != archive::state::QUARANTINED {
                    let mut g = inflight.lock().unwrap_or_else(|p| p.into_inner());
                    let probe =
                        Path::new(&a.path).parent().and_then(|p| if p.exists() { Some(p) } else { e.guard.root_of(Path::new(&a.path)).map(|r| r.as_path()) });
                    let avail = fault_avail(e).unwrap_or_else(|| probe.and_then(|p| fsutil::volume_space(p).ok()).map(|v| v.avail).unwrap_or(u64::MAX));
                    let needed = (*g).saturating_add(a.size).saturating_add(RESTORE_MARGIN);
                    if avail < needed {
                        drop(g);
                        slots.lock().unwrap_or_else(|p| p.into_inner())[idx] = Some(Err(anyhow::Error::new(NoSpace { needed, avail })));
                        continue;
                    }
                    *g = g.saturating_add(a.size);
                    Some(InflightGuard(&inflight, a.size))
                } else {
                    None
                };
                let r = restore(e, &a.id, &Opts { dest: None, lease_minutes, ctl: &ctl });
                slots.lock().unwrap_or_else(|p| p.into_inner())[idx] = Some(r);
            });
        }
    });
    let mut rep = BatchReport::default();
    let results = slots.into_inner().unwrap_or_else(|p| p.into_inner());
    for (a, slot) in arts.iter().zip(results) {
        match slot.unwrap_or_else(|| Err(anyhow::anyhow!("restore worker missing result"))) {
            Ok(o) => rep.restored.push(o),
            Err(err) if is_conflict(&err) => rep.conflicts.push(format!("{}: {err:#}", a.path)),
            Err(err) => rep.failed.push(format!("{}: {err:#}", a.path)),
        }
    }
    rep
}

/// Test hook: pretend the destination volume has this many bytes free. Read from the engine's
/// own database (kv `fault_avail`) and honoured only with TIERSTORE_ALLOW_FAULTS=1.
fn fault_avail(e: &Engine) -> Option<u64> {
    if std::env::var("TIERSTORE_ALLOW_FAULTS").as_deref() != Ok("1") {
        return None;
    }
    crate::db::kv_get(&e.db(), "fault_avail").ok().flatten()?.parse().ok()
}
