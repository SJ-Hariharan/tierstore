//! Bundles: many small queued files packed into one remote object.
//!
//! One remote object per tiny file costs a Drive round trip (or several) each; a bundle sends
//! them as one upload. The bundle manifest (`bundles/<id>.json`) records every member's offset,
//! size and BLAKE3, so a single member is restored with one range read and checked on its own.
//!
//! Safety is the same as for a single file: members become `archived` only after the bundle
//! object is verified remotely and its manifest is written and read back, in one transaction
//! with the bundle row. Until then nothing local is touched. An interrupted bundle is abandoned
//! by recovery (members go back to the queue); its remote object, if any, is left in place.

use crate::archive::{self, state, Artifact};
use crate::backend::{self, Ctl, ErrKind};
use crate::engine::Engine;
use crate::fsutil;
use crate::util::now;
use anyhow::{Context, Result};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Member {
    pub artifact_id: String,
    pub path: String,
    pub name: String,
    pub project: Option<String>,
    pub version: i64,
    pub content_id: String,
    pub md5: String,
    pub size: u64,
    pub mode: u32,
    pub mtime_ns: i64,
    pub offset: u64,
}

/// Stored at `bundles/<bundle id>.json`; enough to rebuild every member's registry entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleManifest {
    pub format: u32,
    pub bundle_id: String,
    pub content_id: String,
    pub hash_alg: String,
    pub md5: String,
    pub size: u64,
    pub object_key: String,
    pub archived_at: i64,
    pub host: String,
    pub members: Vec<Member>,
}

pub fn manifest_key(bundle_id: &str) -> String {
    format!("bundles/{bundle_id}.json")
}

pub fn pack_dir(e: &Engine) -> PathBuf {
    e.data_dir.join("bundles")
}

fn pack_path(e: &Engine, bid: &str) -> PathBuf {
    pack_dir(e).join(format!("{bid}.pack"))
}

/// Atomically claim due small uploads for one bundle (at most `bundle_target_bytes` together).
/// Returns their transfer ids, oldest first; empty when bundling is off or nothing is due.
pub fn claim(e: &Engine) -> Result<Vec<String>> {
    let c = &e.cfg.archive;
    if !c.bundle_small_files || crate::transfer::global_paused(e) || crate::transfer::is_cloud_blocked(e) {
        return Ok(vec![]);
    }
    let db = e.db();
    let t = now();
    let mut st = db.prepare(
        "UPDATE transfers SET state='running', worker_pid=?1, attempts=attempts+1, started_at=?2, updated_at=?2, bytes_done=0, control=NULL
         WHERE state='queued' AND id IN (
           SELECT id FROM (
             SELECT t.id AS id, SUM(a.size) OVER (ORDER BY t.next_attempt_at, t.created_at, t.id ROWS UNBOUNDED PRECEDING) AS cum
             FROM transfers t JOIN artifacts a ON a.id = t.artifact_id
             WHERE t.kind='upload' AND t.state='queued' AND t.next_attempt_at <= ?2
               AND a.state='queued' AND a.size <= ?3
               AND a.content_id NOT IN (SELECT content_id FROM objects)
             ORDER BY t.next_attempt_at, t.created_at, t.id
             LIMIT 100000
           ) WHERE cum <= ?4
         ) RETURNING id",
    )?;
    let ids = st
        .query_map(params![std::process::id() as i64, t, c.bundle_max_file_bytes as i64, c.bundle_target_bytes.max(c.bundle_max_file_bytes) as i64], |r| {
            r.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}

/// Outcome per member transfer: Ok, or the error that member failed with.
pub type MemberResults = Vec<(String, Result<()>)>;

/// Pack, upload, verify and record one bundle. Errors that concern the whole bundle are returned
/// for every member; a member whose file changed is failed alone and left out of the pack.
pub fn process(e: &Engine, tids: &[String], ctl: &Ctl) -> MemberResults {
    let mut out: MemberResults = vec![];
    let mut members: Vec<(String, Artifact)> = vec![];
    for tid in tids {
        // (one statement per lock: the DB guard must be dropped before the next `e.db()`)
        let aid = e.db().query_row("SELECT artifact_id FROM transfers WHERE id=?1", [tid], |r| r.get::<_, String>(0));
        let a = aid.map_err(anyhow::Error::from).and_then(|aid| archive::load(&e.db(), &aid));
        match a {
            Ok(a) if a.state == state::QUEUED || a.state == state::UPLOADING => members.push((tid.clone(), a)),
            Ok(a) => out.push((tid.clone(), Err(anyhow::anyhow!("artifact is {}", a.state)))),
            Err(err) => out.push((tid.clone(), Err(err))),
        }
    }
    if members.is_empty() {
        return out;
    }
    let bid = crate::util::rand_id();
    match run(e, &bid, &mut members, &mut out, ctl) {
        Ok(()) => {
            for (tid, _) in members {
                out.push((tid, Ok(())));
            }
        }
        Err(err) => {
            // Whole bundle failed: members return to the plain queue (the transfer worker
            // applies retry/backoff), the bundle row records why.
            let msg = format!("{err:#}");
            {
                let db = e.db();
                let _ = db.execute("UPDATE bundles SET state='failed', error=?1, updated_at=?2 WHERE id=?3", params![msg, now(), bid]);
                let _ = db.execute(
                    "UPDATE artifacts SET bundle_id=NULL, bundle_offset=NULL, state=CASE WHEN state IN ('uploading','remote_verified') THEN 'queued' ELSE state END, updated_at=?1 WHERE bundle_id=?2",
                    params![now(), bid],
                );
            }
            e.log("bundle_failed", None, None, serde_json::json!({"bundle": bid, "members": members.len(), "error": msg}));
            let _ = std::fs::remove_file(pack_path(e, &bid));
            let kind = backend::kind_of(&err);
            for (tid, _) in members {
                let m = match kind {
                    Some(k) => backend::err(k, msg.clone()),
                    None => anyhow::anyhow!("{msg}"),
                };
                out.push((tid, Err(m)));
            }
        }
    }
    out
}

fn run(e: &Engine, bid: &str, members: &mut Vec<(String, Artifact)>, out: &mut MemberResults, ctl: &Ctl) -> Result<()> {
    let b = e.backend()?.clone();
    let t = now();
    {
        let mut db = e.db();
        let tx = db.transaction()?;
        tx.execute("INSERT INTO bundles(id, members, state, created_at, updated_at) VALUES(?1,?2,'queued',?3,?3)", params![bid, members.len() as i64, t])?;
        for (_, a) in members.iter() {
            tx.execute("UPDATE artifacts SET bundle_id=?1, bundle_offset=NULL, state='uploading', updated_at=?2 WHERE id=?3", params![bid, t, a.id])?;
        }
        tx.commit()?;
    }
    crate::failpoint::hit("bundle.after_rows")?;

    // Build the pack: copy each member while hashing exactly the bytes written.
    let dir = pack_dir(e);
    std::fs::create_dir_all(&dir)?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let pp = pack_path(e, bid);
    let _ = std::fs::remove_file(&pp);
    let mut pack = fsutil::create_excl(&pp)?;
    let mut offsets: Vec<u64> = vec![];
    let mut keep: Vec<(String, Artifact)> = vec![];
    let mut off = 0u64;
    let mut buf = vec![0u8; 256 * 1024];
    for (tid, a) in members.drain(..) {
        if ctl.cancelled() {
            return Err(backend::err(ErrKind::Cancelled, "cancelled"));
        }
        match copy_member(&a, &mut pack, &mut buf) {
            Ok(()) => {
                offsets.push(off);
                off += a.size;
                keep.push((tid, a));
            }
            Err(why) => {
                // Leave this member out: truncate the pack back to where it started.
                pack.set_len(off)?;
                pack.seek(SeekFrom::Start(off))?;
                e.db().execute("UPDATE artifacts SET bundle_id=NULL, bundle_offset=NULL WHERE id=?1", [&a.id])?;
                let err = source_changed(e, &a.id, &why);
                out.push((tid, Err(err)));
            }
        }
    }
    *members = keep;
    anyhow::ensure!(!members.is_empty(), "no member of the bundle could be packed");
    pack.sync_all()?;
    drop(pack);
    // One pass over the pack as stored: the bundle hashes, and every member's range re-checked
    // against its own content id (so a provider MD5 match later implies every member is intact).
    let h = hash_pack(&pp, members, &offsets, &mut buf)?;
    anyhow::ensure!(h.size == off, "pack size mismatch");
    {
        let mut db = e.db();
        let tx = db.transaction()?;
        tx.execute(
            "UPDATE bundles SET content_id=?1, md5=?2, size=?3, members=?4, updated_at=?5 WHERE id=?6",
            params![h.b3, h.md5, h.size as i64, members.len() as i64, now(), bid],
        )?;
        for ((_, a), o) in members.iter().zip(&offsets) {
            tx.execute("UPDATE artifacts SET bundle_offset=?1 WHERE id=?2", params![*o as i64, a.id])?;
        }
        tx.commit()?;
    }

    // Upload to staging under the first member's transfer id (running, so recovery leaves it).
    archive::check_capacity(e, &*b, h.size)?;
    let okey = backend::object_key(&h.b3);
    let skey = backend::staging_key(&members[0].0);
    let mut method = "existing";
    let present = b.stat(&okey)?.map(|s| s.size == h.size).unwrap_or(false)
        && archive::verify_remote(&*b, &okey, &h.b3, &h.md5, h.size, e.cfg.backend.always_readback, ctl.cancel).is_ok();
    if !present {
        b.put_file(&pp, &skey, ctl)?;
        crate::failpoint::hit("bundle.after_staging_put")?;
        match archive::verify_remote(&*b, &skey, &h.b3, &h.md5, h.size, e.cfg.backend.always_readback, ctl.cancel) {
            Ok(m) => method = m,
            Err(err) => {
                let _ = b.delete(&skey); // our own unverified upload; never user data
                return Err(err);
            }
        }
        b.rename(&skey, &okey)?;
        crate::failpoint::hit("bundle.after_promote")?;
        archive::verify_remote(&*b, &okey, &h.b3, &h.md5, h.size, false, ctl.cancel).context("verify bundle after promote")?;
    }
    archive::record_object_raw(e, &h.b3, h.size, &h.md5, &okey, method)?;
    crate::failpoint::hit("bundle.after_record_object")?;

    // Manifest, written and read back before any member counts as archived.
    let mkey = manifest_key(bid);
    let m = BundleManifest {
        format: 1,
        bundle_id: bid.to_string(),
        content_id: h.b3.clone(),
        hash_alg: "blake3".into(),
        md5: h.md5.clone(),
        size: h.size,
        object_key: okey.clone(),
        archived_at: now(),
        host: archive::hostname(),
        members: members
            .iter()
            .zip(&offsets)
            .map(|((_, a), o)| Member {
                artifact_id: a.id.clone(),
                path: a.path.clone(),
                name: a.name.clone(),
                project: a.project.clone(),
                version: a.version,
                content_id: a.content_id.clone(),
                md5: a.md5.clone(),
                size: a.size,
                mode: a.mode,
                mtime_ns: a.mtime_ns,
                offset: *o,
            })
            .collect(),
    };
    b.put_bytes(&mkey, &serde_json::to_vec_pretty(&m)?)?;
    crate::failpoint::hit("bundle.after_manifest_put")?;
    let back: BundleManifest = serde_json::from_slice(&b.get_bytes(&mkey)?).context("bundle manifest read-back")?;
    anyhow::ensure!(
        back.content_id == h.b3
            && back.members.len() == m.members.len()
            && back.members.iter().zip(&m.members).all(|(x, y)| x.artifact_id == y.artifact_id && x.content_id == y.content_id && x.offset == y.offset),
        "bundle manifest read-back mismatch"
    );
    {
        let mut db = e.db();
        let tx = db.transaction()?;
        let t = now();
        for (tid, a) in members.iter() {
            tx.execute(
                "UPDATE artifacts SET state=?1, manifest_key=?2, error=NULL, updated_at=?3 WHERE id=?4 AND bundle_id=?5",
                params![state::ARCHIVED, mkey, t, a.id, bid],
            )?;
            tx.execute("UPDATE transfers SET dedup=0 WHERE id=?1", [tid])?;
            crate::journal::log(&tx, &e.actor, "archived", Some(&a.path), Some(&a.id), serde_json::json!({"bundle": bid, "method": method, "size": a.size}))?;
        }
        tx.execute("UPDATE bundles SET state='archived', manifest_key=?1, error=NULL, updated_at=?2 WHERE id=?3", params![mkey, t, bid])?;
        tx.commit()?;
    }
    crate::failpoint::hit("bundle.after_archived")?;
    let _ = std::fs::remove_file(&pp);
    e.log("bundle_archived", None, None, serde_json::json!({"bundle": bid, "members": members.len(), "bytes": h.size, "method": method}));
    for (_, a) in members.iter() {
        if a.evict_requested {
            if let Err(err) = archive::evict(e, &a.id) {
                e.log("evict_skipped", Some(&a.path), Some(&a.id), serde_json::json!({"reason": format!("{err:#}")}));
                e.db().execute("UPDATE artifacts SET error=?1 WHERE id=?2", params![format!("eviction skipped: {err:#}"), a.id])?;
            }
        }
    }
    Ok(())
}

/// Append one member's bytes to the pack. The file must still be the file that was hashed, and
/// the bytes written must hash to its recorded content id; Err(reason) means "changed".
fn copy_member(a: &Artifact, pack: &mut std::fs::File, buf: &mut [u8]) -> std::result::Result<(), String> {
    let src = Path::new(&a.path);
    let cur = fsutil::regular_file_id(src).map_err(|x| format!("{x:#}"))?;
    if !cur.same_content_identity(&a.identity()) {
        return Err("file changed after it was hashed".into());
    }
    let mut f = fsutil::open_nofollow(src).map_err(|x| format!("{x:#}"))?;
    let mut h = blake3::Hasher::new();
    let mut n = 0u64;
    loop {
        let k = f.read(buf).map_err(|x| x.to_string())?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        pack.write_all(&buf[..k]).map_err(|x| format!("writing pack: {x}"))?;
        n += k as u64;
    }
    let after = fsutil::regular_file_id(src).ok();
    if n != a.size || h.finalize().to_hex().as_str() != a.content_id || !after.map(|x| x.same_content_identity(&a.identity())).unwrap_or(false) {
        return Err("file changed while it was being packed".into());
    }
    Ok(())
}

fn hash_pack(pp: &Path, members: &[(String, Artifact)], offsets: &[u64], buf: &mut [u8]) -> Result<crate::hash::Hashes> {
    let mut f = fsutil::open_nofollow(pp)?;
    let mut whole = crate::hash::Hasher::new();
    let mut pos = 0u64;
    for ((_, a), o) in members.iter().zip(offsets) {
        let mut h = blake3::Hasher::new();
        let mut left = a.size;
        anyhow::ensure!(*o == pos, "member offsets are not contiguous");
        while left > 0 {
            let want = left.min(buf.len() as u64) as usize;
            let k = f.read(&mut buf[..want])?;
            anyhow::ensure!(k > 0, "pack is shorter than its members");
            h.update(&buf[..k]);
            whole.update(&buf[..k]);
            left -= k as u64;
            pos += k as u64;
        }
        anyhow::ensure!(h.finalize().to_hex().as_str() == a.content_id, "pack range of {} does not match its content id", a.path);
    }
    anyhow::ensure!(f.read(&mut buf[..1])? == 0, "pack is longer than its members");
    Ok(whole.finish())
}

fn source_changed(e: &Engine, aid: &str, why: &str) -> anyhow::Error {
    let _ = e.db().execute("UPDATE artifacts SET state=?1, error=?2, updated_at=?3 WHERE id=?4", params![state::SOURCE_CHANGED, why, now(), aid]);
    e.log("source_changed", None, Some(aid), serde_json::json!({"reason": why}));
    backend::err(ErrKind::Fatal, format!("source changed: {why}; local file kept, re-queue to archive the new content"))
}

/// Recovery: abandon bundles left unfinished by a crash (no member transfer still running).
/// Members return to the queue; the pack file is removed. Remote objects are never deleted.
pub fn recover(e: &Engine) -> Result<u64> {
    let open: Vec<String> = {
        let db = e.db();
        let mut st = db.prepare(
            "SELECT id FROM bundles WHERE state='queued' AND NOT EXISTS (
               SELECT 1 FROM artifacts a JOIN transfers t ON t.artifact_id=a.id WHERE a.bundle_id=bundles.id AND t.state='running')",
        )?;
        let v = st.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    let t = now();
    for bid in &open {
        let db = e.db();
        db.execute("UPDATE bundles SET state='failed', error='interrupted; members re-queued', updated_at=?1 WHERE id=?2", params![t, bid])?;
        db.execute(
            "UPDATE artifacts SET bundle_id=NULL, bundle_offset=NULL, state=CASE WHEN state IN ('uploading','remote_verified') THEN 'queued' ELSE state END, updated_at=?1 WHERE bundle_id=?2",
            params![t, bid],
        )?;
        crate::journal::log(&db, &e.actor, "bundle_abandoned", None, None, serde_json::json!({"bundle": bid}))?;
    }
    // Pack files of bundles that are not being built right now.
    if let Ok(rd) = std::fs::read_dir(pack_dir(e)) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            let Some(bid) = name.strip_suffix(".pack") else { continue };
            let live: i64 = e.db().query_row(
                "SELECT COUNT(*) FROM bundles WHERE id=?1 AND state='queued' AND EXISTS (
                   SELECT 1 FROM artifacts a JOIN transfers t ON t.artifact_id=a.id WHERE a.bundle_id=bundles.id AND t.state='running')",
                [bid],
                |r| r.get(0),
            )?;
            if live == 0 {
                let _ = std::fs::remove_file(ent.path());
            }
        }
    }
    Ok(open.len() as u64)
}
