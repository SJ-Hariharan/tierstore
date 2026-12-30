//! Archival state machine, remote verification, manifests, eviction (via same-volume
//! quarantine), purge, regenerable-directory cleanup and APFS clone deduplication.
//!
//! The only code paths that remove local bytes are `evict` (verified-archived files only),
//! `clean_dir` (regenerable directories) and `dedupe_replace` (identical content kept as a
//! clone). All three move data into a quarantine first; `purge` unlinks after the grace period.

use crate::backend::{self, Backend, Ctl, ErrKind};
use crate::engine::Engine;
use crate::fsutil::{self, FileId};
use crate::util::now;
use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

pub mod state {
    pub const QUEUED: &str = "queued";
    pub const UPLOADING: &str = "uploading";
    pub const REMOTE_VERIFIED: &str = "remote_verified";
    pub const ARCHIVED: &str = "archived";
    pub const EVICTING: &str = "evicting";
    pub const QUARANTINED: &str = "quarantined";
    pub const EVICTED: &str = "evicted";
    pub const RESTORING: &str = "restoring";
    pub const RESTORED: &str = "restored";
    pub const FAILED: &str = "failed";
    pub const SOURCE_CHANGED: &str = "source_changed";
    pub const CANCELLED: &str = "cancelled";
    pub const MISSING_REMOTE: &str = "missing_remote";
    pub const CORRUPT_REMOTE: &str = "corrupt_remote";
}

#[derive(Debug, Clone, Serialize)]
pub struct Artifact {
    pub id: String,
    pub path: String,
    pub name: String,
    pub project: Option<String>,
    pub version: i64,
    pub content_id: String,
    pub md5: String,
    pub size: u64,
    pub mode: u32,
    pub mtime_ns: i64,
    pub dev: u64,
    pub ino: u64,
    pub ctime_ns: i64,
    pub state: String,
    pub evict_requested: bool,
    pub pinned: bool,
    pub quarantine_path: Option<String>,
    pub quarantined_at: Option<i64>,
    pub evicted_at: Option<i64>,
    pub manifest_key: Option<String>,
    pub error: Option<String>,
    pub actor: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub restored_at: Option<i64>,
    /// Set when the bytes live inside a bundle object (many small files packed together).
    pub bundle_id: Option<String>,
    pub bundle_offset: Option<u64>,
}

pub const COLS: &str = "id,path,name,project,version,content_id,md5,size,mode,mtime_ns,dev,ino,ctime_ns,state,evict_requested,pinned,quarantine_path,quarantined_at,evicted_at,manifest_key,error,actor,created_at,updated_at,restored_at,bundle_id,bundle_offset";

pub fn from_row(r: &Row) -> rusqlite::Result<Artifact> {
    Ok(Artifact {
        id: r.get(0)?,
        path: r.get(1)?,
        name: r.get(2)?,
        project: r.get(3)?,
        version: r.get(4)?,
        content_id: r.get(5)?,
        md5: r.get(6)?,
        size: r.get::<_, i64>(7)? as u64,
        mode: r.get::<_, i64>(8)? as u32,
        mtime_ns: r.get(9)?,
        dev: r.get::<_, i64>(10)? as u64,
        ino: r.get::<_, i64>(11)? as u64,
        ctime_ns: r.get(12)?,
        state: r.get(13)?,
        evict_requested: r.get::<_, i64>(14)? != 0,
        pinned: r.get::<_, i64>(15)? != 0,
        quarantine_path: r.get(16)?,
        quarantined_at: r.get(17)?,
        evicted_at: r.get(18)?,
        manifest_key: r.get(19)?,
        error: r.get(20)?,
        actor: r.get(21)?,
        created_at: r.get(22)?,
        updated_at: r.get(23)?,
        restored_at: r.get(24)?,
        bundle_id: r.get(25)?,
        bundle_offset: r.get::<_, Option<i64>>(26)?.map(|x| x as u64),
    })
}

impl Artifact {
    pub fn identity(&self) -> FileId {
        FileId { dev: self.dev, ino: self.ino, size: self.size, mtime_ns: self.mtime_ns, ctime_ns: self.ctime_ns, mode: self.mode, nlink: 1 }
    }
}

pub fn load(conn: &Connection, id: &str) -> Result<Artifact> {
    conn.query_row(&format!("SELECT {COLS} FROM artifacts WHERE id=?1"), [id], from_row).optional()?.with_context(|| format!("no such artifact {id}"))
}

fn set_state(conn: &Connection, id: &str, st: &str, err: Option<&str>) -> Result<()> {
    conn.execute("UPDATE artifacts SET state=?1, error=?2, updated_at=?3 WHERE id=?4", params![st, err, now(), id])?;
    Ok(())
}

/// Manifest stored next to the objects; enough to rebuild the registry without the local DB.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub artifact_id: String,
    pub path: String,
    pub name: String,
    pub project: Option<String>,
    pub version: i64,
    pub content_id: String,
    pub hash_alg: String,
    pub md5: String,
    pub size: u64,
    pub mode: u32,
    pub mtime_ns: i64,
    pub object_key: String,
    pub archived_at: i64,
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compression: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunks: Vec<crate::chunks::ChunkRef>,
}

#[derive(Debug, Serialize)]
pub struct QueueOutcome {
    pub artifact_id: String,
    pub state: String,
    pub version: i64,
    pub already: bool,
}

pub(crate) fn hostname() -> String {
    let mut buf = [0u8; 256];
    let r = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if r != 0 {
        return "unknown".into();
    }
    let n = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..n]).to_string()
}

fn is_local_only(conn: &Connection, path: &str) -> Result<bool> {
    let mut st = conn.prepare("SELECT target_path FROM annotations WHERE sensitivity='local_only'")?;
    let paths: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
    let target = Path::new(path);
    if paths.iter().any(|p| target == Path::new(p) || target.starts_with(Path::new(p))) {
        return Ok(true);
    }
    let art_local: i64 = conn.query_row("SELECT COUNT(*) FROM artifacts WHERE path=?1 AND sensitivity='local_only'", [path], |r| r.get(0))?;
    Ok(art_local > 0)
}

fn annotation_meta(conn: &Connection, path: &str) -> (Option<String>, Option<String>, Vec<String>) {
    let row: Option<(Option<String>, Option<String>, String)> = conn
        .query_row("SELECT provenance, summary, tags FROM annotations WHERE target_path=?1 ORDER BY updated_at DESC LIMIT 1", [path], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()
        .ok()
        .flatten();
    match row {
        Some((prov, sum, tags_s)) => (prov, sum, serde_json::from_str(&tags_s).unwrap_or_default()),
        None => (None, None, vec![]),
    }
}

fn project_for(conn: &Connection, path: &str) -> Option<String> {
    // innermost project whose path is a prefix
    let mut p = Path::new(path).parent();
    while let Some(d) = p {
        if let Ok(Some(s)) = conn.query_row("SELECT path FROM projects WHERE path=?1", [d.to_string_lossy()], |r| r.get::<_, String>(0)).optional() {
            return Some(s);
        }
        p = d.parent();
    }
    None
}

/// Validate, hash and queue a file for archival. Never modifies the local file.
pub fn queue_archive(e: &Engine, path: &Path, evict: bool) -> Result<QueueOutcome> {
    let (full, root) = e.guard.check_existing(path)?;
    e.backend()?;
    let id0 = fsutil::regular_file_id(&full)?;
    let ps_check = full.to_string_lossy().to_string();
    if is_local_only(&e.db(), &ps_check)? {
        e.log("archive_refused", Some(&ps_check), None, serde_json::json!({"reason": "marked local_only"}));
        bail!("refusing to archive: path is marked local_only (sensitive data stays local: {})", full.display());
    }
    if id0.size < 10 << 20 && crate::hash::looks_secret(&full) {
        e.log("archive_refused", Some(&full.to_string_lossy()), None, serde_json::json!({"reason": "content looks like a secret"}));
        bail!("refusing to archive: content looks like a private key or credential ({})", full.display());
    }
    let (h, fid) = crate::hash::hash_file(&full)?;
    let ps = full.to_string_lossy().to_string();
    let mut db = e.db();
    if e.cfg.budgets.cloud_budget_bytes > 0 {
        let used: i64 = db.query_row("SELECT COALESCE(SUM(size),0) FROM objects", [], |r| r.get(0))?;
        let have: i64 = db.query_row("SELECT COUNT(*) FROM objects WHERE content_id=?1", [&h.b3], |r| r.get(0))?;
        if have == 0 && used as u64 + h.size > e.cfg.budgets.cloud_budget_bytes {
            bail!("cloud budget exceeded: {} used + {} > budget {}", used, h.size, e.cfg.budgets.cloud_budget_bytes);
        }
    }
    let tx = db.transaction()?;
    // Idempotent: same path + same content already active → reuse.
    let existing: Option<Artifact> = tx
        .query_row(
            &format!(
                "SELECT {COLS} FROM artifacts WHERE path=?1 AND content_id=?2 AND state NOT IN ('failed','cancelled','source_changed','missing_remote','corrupt_remote') ORDER BY version DESC LIMIT 1"
            ),
            params![ps, h.b3],
            from_row,
        )
        .optional()?;
    if let Some(a) = existing {
        // Refresh identity (e.g. after restore the inode differs) and the eviction request.
        tx.execute(
            "UPDATE artifacts SET evict_requested = MAX(evict_requested, ?1), dev=?2, ino=?3, mtime_ns=?4, ctime_ns=?5, mode=?6, updated_at=?7 WHERE id=?8",
            params![evict as i64, fid.dev as i64, fid.ino as i64, fid.mtime_ns, fid.ctime_ns, fid.mode as i64, now(), a.id],
        )?;
        tx.commit()?;
        return Ok(QueueOutcome { artifact_id: a.id, state: a.state, version: a.version, already: true });
    }
    let version: i64 = tx.query_row("SELECT COALESCE(MAX(version),0)+1 FROM artifacts WHERE path=?1", [&ps], |r| r.get(0))?;
    let aid = crate::util::rand_id();
    let name = full.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let project = project_for(&tx, &ps);
    let root_id: Option<i64> = tx.query_row("SELECT id FROM roots WHERE path=?1", [root.to_string_lossy()], |r| r.get(0)).optional()?;
    let t = now();
    tx.execute(
        &format!(
            "INSERT INTO artifacts({COLS}) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,0,NULL,NULL,NULL,NULL,NULL,?16,?17,?17,NULL,NULL,NULL)"
        ),
        params![
            aid,
            ps,
            name,
            project,
            version,
            h.b3,
            h.md5,
            h.size as i64,
            fid.mode as i64,
            fid.mtime_ns,
            fid.dev as i64,
            fid.ino as i64,
            fid.ctime_ns,
            state::QUEUED,
            evict as i64,
            e.actor,
            t
        ],
    )?;
    let _ = root_id;
    let tid = crate::util::rand_id();
    tx.execute(
        "INSERT INTO transfers(id, kind, artifact_id, path, bytes_total, state, created_at, updated_at) VALUES(?1,'upload',?2,?3,?4,'queued',?5,?5)",
        params![tid, aid, ps, h.size as i64, t],
    )?;
    crate::journal::log(
        &tx,
        &e.actor,
        "archive_queued",
        Some(&ps),
        Some(&aid),
        serde_json::json!({"size": h.size, "content_id": h.b3, "version": version, "evict": evict}),
    )?;
    tx.commit()?;
    Ok(QueueOutcome { artifact_id: aid, state: state::QUEUED.into(), version, already: false })
}

/// Verify a remote object against expected content. Returns the method used.
pub fn verify_remote(b: &dyn Backend, key: &str, cid: &str, md5: &str, size: u64, always_readback: bool, cancel: &AtomicBool) -> Result<&'static str> {
    let st = b.stat(key)?.ok_or_else(|| backend::err(ErrKind::NotFound, format!("remote object missing after upload: {key}")))?;
    if st.size != size {
        return Err(backend::err(ErrKind::Corrupt, format!("remote size {} != local {}", st.size, size)));
    }
    if !always_readback {
        if let Some(rm) = &st.md5 {
            if b.caps().server_md5 {
                if !rm.eq_ignore_ascii_case(md5) {
                    return Err(backend::err(ErrKind::Corrupt, "remote MD5 does not match local content"));
                }
                return Ok("provider_md5");
            }
        }
    }
    let (rb3, n) = b.read_b3(key, &backend::noop_ctl(cancel))?;
    if n != size || rb3 != cid {
        return Err(backend::err(ErrKind::Corrupt, "read-back BLAKE3 does not match local content"));
    }
    Ok("readback_blake3")
}

/// Where an artifact's bytes live remotely: its own object (raw or zstd), chunked across
/// content-defined chunks, or a range of a bundle object.
#[derive(Debug, Clone, Serialize)]
pub struct RemoteRef {
    pub key: String,
    /// Content id, MD5 and size of the whole remote object (the bundle for a member; stored/compressed
    /// MD5 and size for a zstd single object).
    pub object_cid: String,
    pub object_md5: String,
    pub object_size: u64,
    /// For a bundle member: the bundle id and the member's byte offset inside the object.
    pub bundle_id: Option<String>,
    pub offset: Option<u64>,
    /// The artifact's own content id and size (the range to read for a member; raw values for zstd/chunked).
    pub cid: String,
    pub size: u64,
    /// "none" | "zstd" | "chunked"
    pub compression: String,
    pub chunks: Vec<crate::chunks::ChunkRef>,
}

impl RemoteRef {
    pub fn is_member(&self) -> bool {
        self.offset.is_some()
    }
    pub fn is_chunked(&self) -> bool {
        !self.chunks.is_empty()
    }
}

/// SQL expression (on table `artifacts`) for the content id of the remote object that holds an
/// artifact's bytes: its bundle's object for a member of an archived bundle, else its own.
pub const OBJECT_CID_SQL: &str =
    "COALESCE((SELECT bd.content_id FROM bundles bd WHERE bd.id = artifacts.bundle_id AND bd.state = 'archived'), artifacts.content_id)";

pub fn remote_ref(conn: &Connection, a: &Artifact) -> Result<RemoteRef> {
    let Some(bid) = &a.bundle_id else {
        type ObjRow = (String, String, Option<i64>, Option<String>, String);
        let obj: Option<ObjRow> = conn
            .query_row("SELECT remote_key, md5, stored_size, chunks_json, compression FROM objects WHERE content_id=?1", [&a.content_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .optional()?;
        let (key, obj_md5, obj_size, chunks, compression) = match obj {
            Some((rk, md5, sz, cj, comp)) => {
                let parsed: Vec<crate::chunks::ChunkRef> = cj.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
                (rk, md5, sz.map(|x| x as u64).unwrap_or(a.size), parsed, comp)
            }
            None => (backend::object_key(&a.content_id), a.md5.clone(), a.size, vec![], "none".into()),
        };
        return Ok(RemoteRef {
            key,
            object_cid: a.content_id.clone(),
            object_md5: obj_md5,
            object_size: obj_size,
            bundle_id: None,
            offset: None,
            cid: a.content_id.clone(),
            size: a.size,
            compression,
            chunks,
        });
    };
    let (cid, md5, size, st): (Option<String>, Option<String>, Option<i64>, String) = conn
        .query_row("SELECT content_id, md5, size, state FROM bundles WHERE id=?1", [bid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()?
        .with_context(|| format!("bundle {bid} of artifact {} is not recorded", a.id))?;
    let (Some(cid), Some(md5), Some(size), Some(off)) = (cid, md5, size, a.bundle_offset) else {
        bail!("bundle {bid} is not complete (state {st})");
    };
    anyhow::ensure!(st == "archived", "bundle {bid} is {st}, not archived");
    anyhow::ensure!(off.saturating_add(a.size) <= size as u64, "member range lies outside bundle {bid}");
    Ok(RemoteRef {
        key: backend::object_key(&cid),
        object_cid: cid,
        object_md5: md5,
        object_size: size as u64,
        bundle_id: Some(bid.clone()),
        offset: Some(off),
        cid: a.content_id.clone(),
        size: a.size,
        compression: "none".into(),
        chunks: vec![],
    })
}

/// Verify the remote copy of one artifact: raw object, zstd-compressed object, FastCDC chunks,
/// or a bundle member range.
pub fn verify_ref(b: &dyn Backend, r: &RemoteRef, always_readback: bool, cancel: &AtomicBool) -> Result<&'static str> {
    if !r.chunks.is_empty() {
        let mut all_md5 = !always_readback && b.caps().server_md5;
        for c in &r.chunks {
            let st = b.stat(&c.remote_key)?.ok_or_else(|| backend::err(ErrKind::NotFound, format!("remote chunk missing: {}", c.remote_key)))?;
            if st.size != c.stored_size {
                return Err(backend::err(ErrKind::Corrupt, format!("chunk {} size {} != {}", c.chunk_id, st.size, c.stored_size)));
            }
            if all_md5 {
                match (&st.md5, &c.md5) {
                    (Some(rm), Some(em)) if rm.eq_ignore_ascii_case(em) => {}
                    (Some(_), Some(_)) => {
                        return Err(backend::err(ErrKind::Corrupt, format!("chunk {} MD5 mismatch", c.chunk_id)));
                    }
                    _ => all_md5 = false,
                }
            }
        }
        if all_md5 {
            return Ok("provider_md5_chunks");
        }
        let mut whole = blake3::Hasher::new();
        let mut total = 0u64;
        for c in &r.chunks {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(backend::err(ErrKind::Cancelled, "cancelled"));
            }
            let raw_stored = b.get_bytes(&c.remote_key)?;
            if raw_stored.len() as u64 != c.stored_size {
                return Err(backend::err(ErrKind::Corrupt, format!("chunk {} size mismatch on read-back", c.chunk_id)));
            }
            let raw = if c.compression == "zstd" {
                crate::compress::decompress_zstd_bytes(&raw_stored)
                    .map_err(|e| backend::err(ErrKind::Corrupt, format!("chunk {} decompress failed: {e:#}", c.chunk_id)))?
            } else {
                raw_stored
            };
            let got = blake3::hash(&raw).to_hex().to_string();
            if got != c.chunk_id {
                return Err(backend::err(ErrKind::Corrupt, format!("chunk {} BLAKE3 mismatch on read-back", c.chunk_id)));
            }
            whole.update(&raw);
            total += raw.len() as u64;
        }
        if total != r.size || whole.finalize().to_hex().to_string() != r.cid {
            return Err(backend::err(ErrKind::Corrupt, "reassembled chunks do not match recorded file BLAKE3"));
        }
        return Ok("readback_blake3_chunks");
    }
    if r.compression == "zstd" && r.offset.is_none() {
        return verify_zstd_remote(b, &r.key, &r.cid, &r.object_md5, r.object_size, r.size, always_readback, cancel);
    }
    let Some(off) = r.offset else {
        return verify_remote(b, &r.key, &r.object_cid, &r.object_md5, r.object_size, always_readback, cancel);
    };
    let st = b.stat(&r.key)?.ok_or_else(|| backend::err(ErrKind::NotFound, format!("bundle object missing: {}", r.key)))?;
    if st.size != r.object_size {
        return Err(backend::err(ErrKind::Corrupt, format!("bundle object size {} != recorded {}", st.size, r.object_size)));
    }
    if !always_readback && b.caps().server_md5 {
        if let Some(rm) = &st.md5 {
            if !rm.eq_ignore_ascii_case(&r.object_md5) {
                return Err(backend::err(ErrKind::Corrupt, "bundle object MD5 does not match the recorded bundle"));
            }
            return Ok("provider_md5");
        }
    }
    let (b3, n) = b.get_range(&r.key, off, r.size, &mut std::io::sink(), &backend::noop_ctl(cancel))?;
    if n != r.size || b3 != r.cid {
        return Err(backend::err(ErrKind::Corrupt, "read-back BLAKE3 of the bundle member does not match"));
    }
    Ok("readback_blake3_range")
}

#[allow(clippy::too_many_arguments)]
pub fn verify_zstd_remote(
    b: &dyn Backend,
    key: &str,
    raw_cid: &str,
    stored_md5: &str,
    stored_size: u64,
    raw_size: u64,
    always_readback: bool,
    cancel: &AtomicBool,
) -> Result<&'static str> {
    let st = b.stat(key)?.ok_or_else(|| backend::err(ErrKind::NotFound, format!("remote object missing after upload: {key}")))?;
    if st.size != stored_size {
        return Err(backend::err(ErrKind::Corrupt, format!("remote compressed size {} != expected {}", st.size, stored_size)));
    }
    if !always_readback && b.caps().server_md5 {
        if let Some(rm) = &st.md5 {
            if !rm.eq_ignore_ascii_case(stored_md5) {
                return Err(backend::err(ErrKind::Corrupt, "remote compressed MD5 does not match"));
            }
            return Ok("provider_md5_zstd");
        }
    }
    let tmp = std::env::temp_dir().join(format!("tierstore-verify-{}.zst", crate::util::rand_id()));
    let res = (|| -> Result<&'static str> {
        let mut f = fsutil::create_excl(&tmp)?;
        let (_, n_stored) = b.get_file(key, &mut f, &backend::noop_ctl(cancel))?;
        drop(f);
        if n_stored != stored_size {
            return Err(backend::err(ErrKind::Corrupt, "read-back compressed size mismatch"));
        }
        let (rb3, n_raw) = crate::compress::decompress_zstd_to_writer(&tmp, &mut std::io::sink())
            .map_err(|e| backend::err(ErrKind::Corrupt, format!("read-back zstd decompress failed: {e:#}")))?;
        if n_raw != raw_size || rb3 != raw_cid {
            return Err(backend::err(ErrKind::Corrupt, "read-back decompressed BLAKE3 does not match local content"));
        }
        Ok("readback_blake3_zstd")
    })();
    let _ = std::fs::remove_file(&tmp);
    res
}

/// Refuse an upload that would push the provider below its configured free-space reserve.
pub(crate) fn check_capacity(e: &Engine, b: &dyn Backend, size: u64) -> Result<()> {
    if !b.caps().capacity {
        return Ok(());
    }
    if let Ok(cap) = b.capacity() {
        if let Some(free) = cap.free {
            let reserve = e.cfg.budgets.cloud_min_free_bytes;
            if free < size.saturating_add(reserve) {
                return Err(backend::err(
                    ErrKind::Quota,
                    format!(
                        "cloud storage would drop below its reserve: {} free, {} needed plus {} kept free (budgets.cloud_min_free_bytes)",
                        crate::util::human_bytes(free),
                        crate::util::human_bytes(size),
                        crate::util::human_bytes(reserve)
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Worker entry for an upload transfer (claimed by the caller). Idempotent: safe to rerun after
/// a crash at any step.
pub fn process_upload(e: &Engine, transfer_id: &str, ctl: &Ctl) -> Result<()> {
    let b = e.backend()?.clone();
    let (aid,): (String,) = e.db().query_row("SELECT artifact_id FROM transfers WHERE id=?1", [transfer_id], |r| Ok((r.get(0)?,)))?;
    let a = load(&e.db(), &aid)?;
    if [state::CANCELLED, state::SOURCE_CHANGED].contains(&a.state.as_str()) {
        bail!("artifact is {}", a.state);
    }
    // A transfer re-queued by recovery after the work was already done (e.g. a crash during the
    // eviction that follows archival): nothing to upload, and the local file may legitimately
    // be gone. Bundle members are finished by their bundle, never re-uploaded one by one.
    let past = matches!(a.state.as_str(), "evicting" | "quarantined" | "evicted" | "restoring" | "restored");
    if past || (a.state == state::ARCHIVED && a.bundle_id.is_some()) {
        if a.state == state::ARCHIVED && a.evict_requested {
            if let Err(err) = evict(e, &aid) {
                e.log("evict_skipped", Some(&a.path), Some(&aid), serde_json::json!({"reason": format!("{err:#}")}));
            }
        }
        return Ok(());
    }
    let okey = backend::object_key(&a.content_id);
    let mut dedup = false;
    let mut method = "existing";
    let mut obj_comp = "none".to_string();
    let mut obj_stored_size = a.size;
    let mut obj_chunks: Vec<crate::chunks::ChunkRef> = vec![];
    if !matches!(a.state.as_str(), "remote_verified" | "archived") {
        set_state(&e.db(), &aid, state::UPLOADING, None)?;
        crate::failpoint::hit("upload.after_state_uploading")?;
        // Whole-file dedup: content already verified remotely → no bytes sent.
        type KnownObj = (String, String, String, Option<i64>, Option<String>);
        let known: Option<KnownObj> = e
            .db()
            .query_row("SELECT remote_key, md5, compression, stored_size, chunks_json FROM objects WHERE content_id=?1", [&a.content_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .optional()?;
        if let Some((rk, rmd5, rcomp, rsz, rcj)) = known {
            let parsed_chunks: Vec<crate::chunks::ChunkRef> = rcj.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
            let stored_sz = rsz.map(|x| x as u64).unwrap_or(a.size);
            let probe = RemoteRef {
                key: rk.clone(),
                object_cid: a.content_id.clone(),
                object_md5: rmd5,
                object_size: stored_sz,
                bundle_id: None,
                offset: None,
                cid: a.content_id.clone(),
                size: a.size,
                compression: rcomp.clone(),
                chunks: parsed_chunks.clone(),
            };
            match verify_ref(&*b, &probe, e.cfg.backend.always_readback, ctl.cancel) {
                Ok(m) => {
                    dedup = true;
                    method = m;
                    obj_comp = rcomp;
                    obj_stored_size = stored_sz;
                    obj_chunks = parsed_chunks;
                }
                Err(_) => {
                    e.db().execute("DELETE FROM objects WHERE content_id=?1", [&a.content_id])?;
                    e.log("object_missing", None, Some(&aid), serde_json::json!({"content_id": a.content_id}));
                }
            }
        }
        if !dedup {
            // Identical raw content may exist remotely without a local record (e.g. after DB loss).
            if b.stat(&okey)?.map(|s| s.size == a.size).unwrap_or(false) {
                if let Ok(m) = verify_remote(&*b, &okey, &a.content_id, &a.md5, a.size, e.cfg.backend.always_readback, ctl.cancel) {
                    dedup = true;
                    method = m;
                    record_object(e, &a, &okey, m)?;
                }
            }
        }
        if !dedup {
            check_capacity(e, &*b, a.size)?;
            let src = PathBuf::from(&a.path);
            let cur = fsutil::regular_file_id(&src).map_err(|err| source_changed(e, &aid, transfer_id, &format!("{err:#}")))?;
            if !cur.same_content_identity(&a.identity()) {
                return Err(source_changed(e, &aid, transfer_id, "file changed after it was hashed"));
            }

            let use_chunked = e.cfg.archive.chunk_threshold_bytes > 0 && a.size >= e.cfg.archive.chunk_threshold_bytes;
            if use_chunked {
                let (refs, total_stored) = crate::chunks::split_and_upload(e, &src, &a.content_id, e.cfg.archive.compress_zstd, ctl)?;
                let after = fsutil::regular_file_id(&src).ok();
                if !after.map(|x| x.same_content_identity(&a.identity())).unwrap_or(false) {
                    return Err(source_changed(e, &aid, transfer_id, "file changed during chunked upload"));
                }
                obj_comp = "chunked".to_string();
                obj_stored_size = total_stored;
                obj_chunks = refs;
                method = if b.caps().server_md5 && !e.cfg.backend.always_readback { "provider_md5_chunks" } else { "readback_blake3_chunks" };
                let chunks_json = serde_json::to_string(&obj_chunks)?;
                record_object_meta(e, &a.content_id, a.size, &a.md5, "chunks", method, &obj_comp, total_stored, Some(&chunks_json))?;
                crate::failpoint::hit("upload.after_record_object")?;
            } else {
                let run_dir = e.data_dir.join("run");
                let _ = std::fs::create_dir_all(&run_dir);
                let comp_tmp = run_dir.join(format!("comp-{transfer_id}.zst"));
                let comp_out = if e.cfg.archive.compress_zstd {
                    let c = crate::compress::smart_compress_file(&src, &comp_tmp, true)?;
                    if c.raw_b3 != a.content_id {
                        let _ = std::fs::remove_file(&comp_tmp);
                        return Err(source_changed(e, &aid, transfer_id, "file changed while compressing"));
                    }
                    Some(c)
                } else {
                    None
                };
                let (upload_src, stored_sz, stored_md5, comp_kind) = match &comp_out {
                    Some(c) if c.compression == "zstd" => (comp_tmp.as_path(), c.stored_size, c.stored_md5.as_str(), "zstd"),
                    _ => (src.as_path(), a.size, a.md5.as_str(), "none"),
                };
                let skey = backend::staging_key(transfer_id);
                let existing_uri: Option<String> =
                    e.db().query_row("SELECT resume_uri FROM transfers WHERE id=?1", [transfer_id], |r| r.get(0)).optional()?.flatten();
                let save_uri = |uri: Option<&str>| {
                    let _ = e.db().execute("UPDATE transfers SET resume_uri=?1, updated_at=?2 WHERE id=?3", params![uri, now(), transfer_id]);
                };
                let put_res = b.put_file_resumable(upload_src, &skey, existing_uri.as_deref(), &save_uri, ctl);
                if comp_tmp.exists() {
                    let _ = std::fs::remove_file(&comp_tmp);
                }
                let put_stat = put_res?;
                crate::failpoint::hit("upload.after_staging_put")?;
                let after = fsutil::regular_file_id(&src).ok();
                if !after.map(|x| x.same_content_identity(&a.identity())).unwrap_or(false) {
                    let _ = b.delete(&skey);
                    return Err(source_changed(e, &aid, transfer_id, "file changed during upload"));
                }
                // Skip redundant staging `stat` when the upload response already carries a verified server MD5.
                let inline_ok = b.caps().server_md5
                    && !e.cfg.backend.always_readback
                    && put_stat.size == stored_sz
                    && put_stat.md5.as_deref().map(|m| m.eq_ignore_ascii_case(stored_md5)) == Some(true);
                let verify_res = if inline_ok {
                    Ok(if comp_kind == "zstd" { "provider_md5_zstd" } else { "provider_md5" })
                } else if comp_kind == "zstd" {
                    verify_zstd_remote(&*b, &skey, &a.content_id, stored_md5, stored_sz, a.size, e.cfg.backend.always_readback, ctl.cancel)
                } else {
                    verify_remote(&*b, &skey, &a.content_id, &a.md5, a.size, e.cfg.backend.always_readback, ctl.cancel)
                };
                match verify_res {
                    Ok(m) => method = m,
                    Err(err) => {
                        let _ = b.delete(&skey); // our own unverified upload; never user data
                        return Err(err);
                    }
                }
                // Promote staging → objects/. If identical content appeared meanwhile, drop ours.
                let already_ok = if comp_kind == "zstd" {
                    b.stat(&okey)?.map(|s| s.size == stored_sz).unwrap_or(false)
                        && verify_zstd_remote(&*b, &okey, &a.content_id, stored_md5, stored_sz, a.size, e.cfg.backend.always_readback, ctl.cancel).is_ok()
                } else {
                    b.stat(&okey)?.map(|s| s.size == a.size).unwrap_or(false)
                        && verify_remote(&*b, &okey, &a.content_id, &a.md5, a.size, e.cfg.backend.always_readback, ctl.cancel).is_ok()
                };
                if already_ok {
                    let _ = b.delete(&skey);
                } else {
                    b.rename(&skey, &okey)?;
                    crate::failpoint::hit("upload.after_promote")?;
                    if comp_kind == "zstd" {
                        verify_zstd_remote(&*b, &okey, &a.content_id, stored_md5, stored_sz, a.size, false, ctl.cancel).context("verify zstd after promote")?;
                    } else {
                        verify_remote(&*b, &okey, &a.content_id, &a.md5, a.size, false, ctl.cancel).context("verify after promote")?;
                    }
                }
                obj_comp = comp_kind.to_string();
                obj_stored_size = stored_sz;
                record_object_meta(e, &a.content_id, a.size, stored_md5, &okey, method, &obj_comp, stored_sz, None)?;
                crate::failpoint::hit("upload.after_record_object")?;
            }
        }
        set_state(&e.db(), &aid, state::REMOTE_VERIFIED, None)?;
        crate::failpoint::hit("upload.after_remote_verified")?;
        e.log(
            "remote_verified",
            Some(&a.path),
            Some(&aid),
            serde_json::json!({"method": method, "dedup": dedup, "compression": obj_comp, "stored_size": obj_stored_size}),
        );
    } else if let Ok(Some((rcomp, rsz, rcj))) = e
        .db()
        .query_row("SELECT compression, stored_size, chunks_json FROM objects WHERE content_id=?1", [&a.content_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<String>>(2)?))
        })
        .optional()
    {
        obj_comp = rcomp;
        obj_stored_size = rsz.map(|x| x as u64).unwrap_or(a.size);
        obj_chunks = rcj.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
    }
    // Manifest (idempotent: same key, same content).
    let (provenance, summary, tags) = annotation_meta(&e.db(), &a.path);
    let mkey = backend::manifest_key(&aid);
    let m = Manifest {
        format: if obj_comp != "none" || !obj_chunks.is_empty() { 2 } else { 1 },
        artifact_id: aid.clone(),
        path: a.path.clone(),
        name: a.name.clone(),
        project: a.project.clone(),
        version: a.version,
        content_id: a.content_id.clone(),
        hash_alg: "blake3".into(),
        md5: a.md5.clone(),
        size: a.size,
        mode: a.mode,
        mtime_ns: a.mtime_ns,
        object_key: if obj_chunks.is_empty() { okey.clone() } else { "chunks".into() },
        archived_at: now(),
        host: hostname(),
        provenance,
        summary,
        tags,
        compression: (obj_comp != "none").then(|| obj_comp.clone()),
        stored_size: (obj_stored_size != a.size).then_some(obj_stored_size),
        chunks: obj_chunks,
    };
    let body = serde_json::to_vec_pretty(&m)?;
    b.put_bytes(&mkey, &body)?;
    crate::failpoint::hit("upload.after_manifest_put")?;
    let back = b.get_bytes(&mkey)?;
    let parsed: Manifest = serde_json::from_slice(&back).context("manifest read-back")?;
    anyhow::ensure!(parsed.content_id == a.content_id && parsed.path == a.path, "manifest read-back mismatch");
    {
        let db = e.db();
        db.execute("UPDATE artifacts SET state=?1, manifest_key=?2, error=NULL, updated_at=?3 WHERE id=?4", params![state::ARCHIVED, mkey, now(), aid])?;
        db.execute("UPDATE transfers SET dedup=?1 WHERE id=?2", params![dedup as i64, transfer_id])?;
        crate::journal::log(&db, &e.actor, "archived", Some(&a.path), Some(&aid), serde_json::json!({"dedup": dedup, "method": method, "size": a.size}))?;
    }
    crate::failpoint::hit("upload.after_archived")?;
    crate::inspect::inspect_best_effort(e, Path::new(&a.path));
    let _ = crate::memory::index_artifact(e, &aid, &a.path, &a.name, a.project.as_deref(), state::ARCHIVED, a.size, &m.tags);
    if a.evict_requested {
        if let Err(err) = evict(e, &aid) {
            e.log("evict_skipped", Some(&a.path), Some(&aid), serde_json::json!({"reason": format!("{err:#}")}));
            e.db().execute("UPDATE artifacts SET error=?1 WHERE id=?2", params![format!("eviction skipped: {err:#}"), aid])?;
        }
    }
    Ok(())
}

fn record_object(e: &Engine, a: &Artifact, key: &str, method: &str) -> Result<()> {
    record_object_raw(e, &a.content_id, a.size, &a.md5, key, method)
}

pub(crate) fn record_object_raw(e: &Engine, cid: &str, size: u64, md5: &str, key: &str, method: &str) -> Result<()> {
    record_object_meta(e, cid, size, md5, key, method, "none", size, None)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_object_meta(
    e: &Engine,
    cid: &str,
    size: u64,
    md5: &str,
    key: &str,
    method: &str,
    compression: &str,
    stored_size: u64,
    chunks_json: Option<&str>,
) -> Result<()> {
    let b = e.backend()?;
    e.db().execute(
        "INSERT INTO objects(content_id,size,md5,backend,remote_key,verified_at,verify_method,compression,stored_size,chunks_json) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
         ON CONFLICT(content_id) DO UPDATE SET md5=excluded.md5, verified_at=excluded.verified_at, verify_method=excluded.verify_method, remote_key=excluded.remote_key, backend=excluded.backend, compression=excluded.compression, stored_size=excluded.stored_size, chunks_json=excluded.chunks_json",
        params![cid, size as i64, md5, b.describe(), key, now(), method, compression, stored_size as i64, chunks_json],
    )?;
    Ok(())
}

fn source_changed(e: &Engine, aid: &str, _tid: &str, why: &str) -> anyhow::Error {
    let _ = set_state(&e.db(), aid, state::SOURCE_CHANGED, Some(why));
    e.log("source_changed", None, Some(aid), serde_json::json!({"reason": why}));
    backend::err(ErrKind::Fatal, format!("source changed: {why}; local file kept, re-queue to archive the new content"))
}

/// A person at the CLI or web UI (or a test acting as one). Only they may skip the quarantine
/// grace period; automation and agents always wait for it.
pub fn is_interactive(actor: &str) -> bool {
    matches!(actor, "cli" | "ui" | "test")
}

/// Is automation paused (`tier pause`)? Automatic archive, eviction and purge all stop.
pub fn automation_paused(e: &Engine) -> bool {
    crate::db::kv_get(&e.db(), "automation_paused").ok().flatten().as_deref() == Some("1")
}

/// `tier pause` / `tier resume`: stop (or restart) every automatic action — automatic archive,
/// eviction and purge — and all transfers. Explicit human commands keep working.
pub fn set_paused(e: &Engine, paused: bool, reason: Option<&str>) -> Result<()> {
    let v = if paused { "1" } else { "0" };
    crate::db::kv_set(&e.db(), "automation_paused", v)?;
    crate::db::kv_set(&e.db(), "transfers_paused", v)?;
    crate::journal::log(&e.db(), &e.actor, if paused { "paused" } else { "resumed" }, None, None, serde_json::json!({"reason": reason}))?;
    if !paused && crate::transfer::is_cloud_blocked(e) {
        let _ = crate::transfer::probe_and_clear_cloud_block(e);
    }
    Ok(())
}

/// Is there a live lease or pin on `dir_path` OR any descendant inside it?
pub fn is_dir_held(conn: &Connection, dir_path: &str) -> Result<bool> {
    if is_held(conn, dir_path, None)? {
        return Ok(true);
    }
    let target = Path::new(dir_path);
    let mut st = conn.prepare("SELECT path FROM leases WHERE expires_at > ?1")?;
    let active_paths: Vec<String> = st.query_map([now()], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
    if active_paths.iter().any(|lp| Path::new(lp).starts_with(target)) {
        return Ok(true);
    }
    let like = format!("{}/%", crate::scan::like_escape(dir_path));
    let pinned: i64 = conn.query_row("SELECT COUNT(*) FROM artifacts WHERE pinned=1 AND path LIKE ?1 ESCAPE '\\'", [like], |r| r.get(0))?;
    Ok(pinned > 0)
}

/// Is there a live lease or pin on this path/artifact (including any ancestor directory lease)?
pub fn is_held(conn: &Connection, path: &str, artifact_id: Option<&str>) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM leases WHERE expires_at > ?1 AND (path=?2 OR (artifact_id IS NOT NULL AND artifact_id=?3))",
        params![now(), path, artifact_id.unwrap_or("")],
        |r| r.get(0),
    )?;
    if n > 0 {
        return Ok(true);
    }
    let mut st = conn.prepare("SELECT path FROM leases WHERE expires_at > ?1")?;
    let active_paths: Vec<String> = st.query_map([now()], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
    let target = Path::new(path);
    if active_paths.iter().any(|lp| target.starts_with(Path::new(lp))) {
        return Ok(true);
    }
    let pinned: i64 = conn.query_row("SELECT COUNT(*) FROM artifacts WHERE path=?1 AND pinned=1", [path], |r| r.get(0))?;
    Ok(pinned > 0)
}

#[derive(Debug, Serialize)]
pub struct EvictOutcome {
    pub artifact_id: String,
    pub quarantine_path: String,
    pub purged: bool,
    pub bytes: u64,
}

/// Evict a verified archived file: every safety condition is re-checked immediately before the
/// move into quarantine. Any failed check leaves the file where it is.
pub fn evict(e: &Engine, artifact_id: &str) -> Result<EvictOutcome> {
    let a = load(&e.db(), artifact_id)?;
    if !matches!(a.state.as_str(), "archived" | "restored") {
        bail!("not evictable in state {}", a.state);
    }
    let rref = remote_ref(&e.db(), &a)?;
    let obj: Option<String> = e.db().query_row("SELECT verify_method FROM objects WHERE content_id=?1", [&rref.object_cid], |r| r.get(0)).optional()?;
    anyhow::ensure!(obj.is_some(), "remote object is not verified");
    let (full, root) = e.guard.check_existing(Path::new(&a.path))?;
    anyhow::ensure!(full.to_string_lossy() == a.path, "path no longer resolves to the archived location");
    {
        let db = e.db();
        let art_sens: Option<String> = db.query_row("SELECT sensitivity FROM artifacts WHERE id=?1", [&a.id], |r| r.get(0)).optional()?;
        anyhow::ensure!(art_sens.as_deref() != Some("local_only"), "marked local_only: never evicted or uploaded to cloud");
        let mut st = db.prepare("SELECT target_type, target_path, importance, sensitivity FROM annotations WHERE target_path=?1 OR target_type='project'")?;
        let rows =
            st.query_map([&a.path], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?)))?;
        let ap = Path::new(&a.path);
        for row in rows.flatten() {
            let applies = row.1 == a.path || (row.0 == "project" && ap.starts_with(Path::new(&row.1)));
            if applies && (row.2.as_deref() == Some("critical") || row.3.as_deref() == Some("local_only")) {
                bail!("protected by annotation (critical or local_only): {}", a.path);
            }
        }
    }
    anyhow::ensure!(!is_held(&e.db(), &a.path, Some(&a.id))?, "pinned or leased");
    let cur = fsutil::regular_file_id(&full)?;
    anyhow::ensure!(cur.same_content_identity(&a.identity()), "file changed since archival");
    anyhow::ensure!(cur.nlink == 1, "file has {} hard links: evicting would not free space", cur.nlink);
    // Git: only ignored (or non-repo) files may leave the work tree.
    let mut d = full.parent();
    while let Some(dir) = d {
        if !dir.starts_with(&root) {
            break;
        }
        if dir.join(".git").exists() {
            let gs = crate::scan::git_file_status(dir, &full);
            anyhow::ensure!(gs == crate::project::GitFile::Ignored, "inside a git work tree and not git-ignored ({gs:?})");
            break;
        }
        d = dir.parent();
    }
    if fsutil::open_by_other_process(&full) == Some(true) {
        bail!("file is open by another process");
    }
    // Remote still there?
    let b = e.backend()?;
    // Re-verify remote *content* now, not just presence: provider MD5 when the provider computes
    // one, otherwise a read-back BLAKE3. A stale verification record is never enough.
    let never = std::sync::atomic::AtomicBool::new(false);
    if let Err(err) = verify_ref(&**b, &rref, e.cfg.backend.always_readback, &never) {
        bail!("cannot confirm remote copy content: {err:#}");
    }
    let (h, fid2) = crate::hash::hash_file(&full)?;
    anyhow::ensure!(h.b3 == a.content_id && fid2.same_content_identity(&cur), "content differs from archived content");
    let qdir = root.join(".tierstore").join("quarantine");
    std::fs::create_dir_all(&qdir)?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.join(".tierstore"), std::fs::Permissions::from_mode(0o700))?;
    }
    let qm = std::fs::symlink_metadata(&qdir)?;
    anyhow::ensure!(qm.is_dir() && !qm.file_type().is_symlink(), "quarantine dir is not a real directory");
    anyhow::ensure!(std::os::unix::fs::MetadataExt::dev(&qm) == cur.dev, "quarantine is on a different volume");
    let qpath = qdir.join(&a.id);
    let qs = qpath.to_string_lossy().to_string();
    e.db().execute("UPDATE artifacts SET state=?1, quarantine_path=?2, updated_at=?3 WHERE id=?4", params![state::EVICTING, qs, now(), a.id])?;
    e.log("evict_begin", Some(&a.path), Some(&a.id), serde_json::json!({"quarantine": qs}));
    crate::failpoint::hit("evict.after_state_evicting")?;
    if let Err(err) = fsutil::rename_noclobber(&full, &qpath) {
        set_state(&e.db(), &a.id, &a.state, Some(&format!("evict failed: {err:#}")))?;
        return Err(err);
    }
    crate::failpoint::hit("evict.after_rename")?;
    fsutil::fsync_dir(&qdir);
    if let Some(p) = full.parent() {
        fsutil::fsync_dir(p);
    }
    // The inode we moved must be the one we verified (rename updates ctime, so compare the rest).
    let moved = fsutil::regular_file_id(&qpath)?;
    if moved.ino != cur.ino || moved.dev != cur.dev || moved.size != cur.size || moved.mtime_ns != cur.mtime_ns {
        let back = fsutil::rename_noclobber(&qpath, &full);
        set_state(&e.db(), &a.id, &a.state, Some("file swapped during eviction; moved back"))?;
        bail!("file was replaced during eviction; restored to original path ({back:?})");
    }
    e.db().execute("UPDATE artifacts SET state=?1, quarantined_at=?2, updated_at=?2, error=NULL WHERE id=?3", params![state::QUARANTINED, now(), a.id])?;
    e.log("evict_quarantined", Some(&a.path), Some(&a.id), serde_json::json!({"bytes": a.size}));
    crate::failpoint::hit("evict.after_state_quarantined")?;
    let mut purged = false;
    if e.cfg.archive.quarantine_hours == 0 && is_interactive(&e.actor) {
        purge_artifact(e, &a.id)?;
        purged = true;
    }
    crate::context::refresh_catalog_for(e, &full);
    Ok(EvictOutcome { artifact_id: a.id, quarantine_path: qs, purged, bytes: a.size })
}

/// The only paths purge may delete: exactly `<managed root>/.tierstore/quarantine/<name>`, where
/// `.tierstore` and `quarantine` are real directories (not symlinks). Anything else recorded in the
/// database (tampering, a root removed since eviction) is refused and left alone.
fn check_quarantine_location(e: &Engine, q: &Path, name: &str) -> Result<()> {
    for root in e.guard.roots().iter() {
        let qdir = root.join(".tierstore").join("quarantine");
        if q != qdir.join(name) {
            continue;
        }
        for d in [root.join(".tierstore"), qdir.clone()] {
            let m = std::fs::symlink_metadata(&d).with_context(|| format!("quarantine directory {} is missing", d.display()))?;
            anyhow::ensure!(m.is_dir() && !m.file_type().is_symlink(), "{} is not a real directory; not purging", d.display());
        }
        return Ok(());
    }
    bail!("refusing to purge {}: not this item's quarantine location in a managed root", q.display())
}

/// Remove a quarantined artifact's bytes after re-verifying they are still exactly the archived
/// content (the remote copy is verified, so nothing is lost).
pub fn purge_artifact(e: &Engine, id: &str) -> Result<u64> {
    let a = load(&e.db(), id)?;
    anyhow::ensure!(a.state == state::QUARANTINED, "not quarantined");
    let q = PathBuf::from(a.quarantine_path.clone().context("no quarantine path")?);
    check_quarantine_location(e, &q, &a.id)?;
    let (h, fid) = crate::hash::hash_file(&q)?;
    anyhow::ensure!(h.b3 == a.content_id, "quarantined file content changed; not purging");
    // The quarantined bytes are about to become the only copy's loss: confirm the remote copy now.
    let b = e.backend().context("no backend configured: the remote copy cannot be confirmed, so nothing is purged")?;
    let never = std::sync::atomic::AtomicBool::new(false);
    let rref = remote_ref(&e.db(), &a)?;
    verify_ref(&**b, &rref, e.cfg.backend.always_readback, &never)
        .map_err(|x| anyhow::anyhow!("remote copy could not be confirmed ({x:#}); kept in quarantine"))?;
    let alloc = std::os::unix::fs::MetadataExt::blocks(&std::fs::symlink_metadata(&q)?) * 512;
    // Unlink only the exact inode we verified (narrows the replace-after-hash window to one lstat).
    let now_id = fsutil::regular_file_id(&q)?;
    anyhow::ensure!(now_id.same_content_identity(&fid), "quarantined file replaced during purge; not purging");
    crate::failpoint::hit("purge.before_unlink")?;
    std::fs::remove_file(&q)?;
    crate::failpoint::hit("purge.after_unlink")?;
    {
        let db = e.db();
        db.execute("UPDATE artifacts SET state=?1, evicted_at=?2, updated_at=?2 WHERE id=?3", params![state::EVICTED, now(), id])?;
        crate::db::add_savings(&db, alloc)?;
        crate::journal::log(&db, &e.actor, "purged", Some(&a.path), Some(id), serde_json::json!({"alloc_bytes": alloc}))?;
        crate::journal::bytes_moved(&db, "purged");
    }
    crate::failpoint::hit("purge.after_state_evicted")?;
    crate::context::refresh_catalog_for(e, Path::new(&a.path));
    Ok(alloc)
}

#[derive(Debug, Default, Serialize)]
pub struct PurgeReport {
    pub artifacts: u64,
    pub cleanups: u64,
    pub bytes: u64,
    pub errors: Vec<String>,
}

/// Purge quarantined items whose grace period has passed (`force`: all of them, a human's
/// explicit request). `automatic` (the daemon): never while paused, and the grace period is at
/// least `automation.min_grace_hours`.
pub fn purge_due(e: &Engine, force: bool, automatic: bool) -> Result<PurgeReport> {
    let mut rep = PurgeReport::default();
    if automatic && automation_paused(e) {
        return Ok(rep);
    }
    let hours = if automatic { e.cfg.archive.quarantine_hours.max(e.cfg.automation.min_grace_hours) } else { e.cfg.archive.quarantine_hours };
    let cutoff = if force && !automatic { i64::MAX } else { now() - hours as i64 * 3600 };
    let ids: Vec<String> = {
        let db = e.db();
        let mut st = db.prepare("SELECT id FROM artifacts WHERE state='quarantined' AND quarantined_at <= ?1")?;
        let v = st.query_map([cutoff], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    for id in ids {
        match purge_artifact(e, &id) {
            Ok(b) => {
                rep.artifacts += 1;
                rep.bytes += b;
            }
            Err(err) => rep.errors.push(format!("{id}: {err:#}")),
        }
    }
    let cl: Vec<(String, String, String)> = {
        let db = e.db();
        let mut st = db.prepare("SELECT id, quarantine_path, path FROM cleanups WHERE state='quarantined' AND created_at <= ?1")?;
        let v = st.query_map([cutoff], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    for (id, _q, _orig) in cl {
        match purge_cleanup(e, &id) {
            Ok(b) => {
                rep.cleanups += 1;
                rep.bytes += b;
            }
            Err(err) => rep.errors.push(format!("{id}: {err:#}")),
        }
    }
    Ok(rep)
}

/// Depth-first walk (symlinks not followed) returning the first entry matching a protected rule.
fn first_protected_descendant(g: &crate::paths::Guard, dir: &Path) -> Result<Option<PathBuf>> {
    first_protected_descendant_as(g, dir, dir)
}

/// As above, but judges each entry by the path it has (or had) under `as_dir` — used for a
/// quarantined directory, whose own location is inside the protected `.tierstore` folder.
fn first_protected_descendant_as(g: &crate::paths::Guard, dir: &Path, as_dir: &Path) -> Result<Option<PathBuf>> {
    let judged = |p: &Path| as_dir.join(p.strip_prefix(dir).unwrap_or(p));
    if g.is_protected(as_dir) {
        return Ok(Some(dir.to_path_buf()));
    }
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Ok(None);
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for ent in std::fs::read_dir(&d).with_context(|| format!("reading {}", d.display()))? {
            let ent = ent?;
            let p = ent.path();
            if g.is_protected(&judged(&p)) {
                return Ok(Some(p));
            }
            if ent.file_type()?.is_dir() {
                stack.push(p);
            }
        }
    }
    Ok(None)
}

/// Move a regenerable directory (node_modules, target, venv, caches) into quarantine.
pub fn clean_dir(e: &Engine, path: &Path) -> Result<String> {
    let (full, root) = e.guard.check_existing(path)?;
    let m = std::fs::symlink_metadata(&full)?;
    anyhow::ensure!(m.is_dir() && !m.file_type().is_symlink(), "not a real directory");
    let name = full.file_name().and_then(|n| n.to_str()).context("bad name")?.to_string();
    let parent = full.parent().context("no parent")?;
    let names: std::collections::HashSet<String> = std::fs::read_dir(parent)?.flatten().filter_map(|x| x.file_name().to_str().map(String::from)).collect();
    let class = crate::classify::regenerable_dir(&name, &full, &names).context("not a recognised regenerable directory")?;
    anyhow::ensure!(class.action == crate::classify::action::REGENERATE, "not safely regenerable: {}", class.reason);
    // Never clean something git tracks.
    let mut d = Some(parent);
    while let Some(dir) = d {
        if !dir.starts_with(&root) {
            break;
        }
        if dir.join(".git").exists() {
            let o = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "core.fsmonitor=false", "ls-files", "-z", "--"])
                .arg(&full)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .stdin(std::process::Stdio::null())
                .output()?;
            anyhow::ensure!(o.status.success(), "git ls-files failed");
            anyhow::ensure!(o.stdout.is_empty(), "directory contains git-tracked files");
            break;
        }
        d = dir.parent();
    }
    anyhow::ensure!(!is_dir_held(&e.db(), &full.to_string_lossy())?, "pinned or leased");
    if let Some(p) = first_protected_descendant(&e.guard, &full)? {
        bail!("refusing to clean: contains a protected file ({})", p.display());
    }
    let (l, _a, _n) = fsutil::dir_usage(&full);
    let qdir = root.join(".tierstore").join("quarantine");
    std::fs::create_dir_all(&qdir)?;
    let qm = std::fs::symlink_metadata(&qdir)?;
    anyhow::ensure!(qm.is_dir() && !qm.file_type().is_symlink(), "quarantine dir is not a real directory");
    anyhow::ensure!(std::os::unix::fs::MetadataExt::dev(&qm) == std::os::unix::fs::MetadataExt::dev(&m), "quarantine on a different volume");
    let id = crate::util::rand_id();
    let q = qdir.join(format!("clean-{id}"));
    let ps = full.to_string_lossy().to_string();
    let qs = q.to_string_lossy().to_string();
    e.db().execute(
        "INSERT INTO cleanups(id,path,quarantine_path,size,category,state,actor,created_at) VALUES(?1,?2,?3,?4,?5,'moving',?6,?7)",
        params![id, ps, qs, l as i64, class.category, e.actor, now()],
    )?;
    crate::failpoint::hit("clean.after_insert")?;
    fsutil::rename_noclobber(&full, &q).inspect_err(|_| {
        let _ = e.db().execute("DELETE FROM cleanups WHERE id=?1", [&id]);
    })?;
    crate::failpoint::hit("clean.after_rename")?;
    e.db().execute("UPDATE cleanups SET state='quarantined' WHERE id=?1", [&id])?;
    e.db().execute("DELETE FROM files WHERE path=?1", [&ps])?;
    e.log("cleaned", Some(&ps), None, serde_json::json!({"bytes": l, "category": class.category, "cleanup_id": id, "reason": class.reason}));
    if e.cfg.archive.quarantine_hours == 0 && is_interactive(&e.actor) {
        purge_due(e, false, false)?;
    }
    crate::context::refresh_catalog_for(e, &full);
    Ok(id)
}

/// Undo a cleanup that is still in quarantine.
pub fn undo_clean(e: &Engine, id: &str) -> Result<String> {
    let (path, q, st): (String, String, String) =
        e.db().query_row("SELECT path, quarantine_path, state FROM cleanups WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    anyhow::ensure!(st == "quarantined", "cleanup is {st}; cannot undo");
    let (dest, _) = e.guard.check_destination(Path::new(&path))?;
    fsutil::rename_noclobber(Path::new(&q), &dest)?;
    crate::failpoint::hit("clean.undo.after_rename")?;
    {
        let db = e.db();
        db.execute("UPDATE cleanups SET state='undone' WHERE id=?1", [id])?;
        let _ = crate::repro::sync_cleanup_state(&db, id, "undone");
    }
    e.log("cleanup_undone", Some(&path), None, serde_json::json!({"cleanup_id": id}));
    crate::context::refresh_catalog_for(e, &dest);
    Ok(path)
}

/// Replace `dup` with an APFS clone of `keep` after verifying identical content.
pub fn dedupe_replace(e: &Engine, keep: &Path, dup: &Path) -> Result<u64> {
    let (k, _) = e.guard.check_existing(keep)?;
    let (d, _) = e.guard.check_existing(dup)?;
    anyhow::ensure!(k != d, "same file");
    let ki = fsutil::regular_file_id(&k)?;
    let di = fsutil::regular_file_id(&d)?;
    anyhow::ensure!(ki.dev == di.dev, "different volumes");
    anyhow::ensure!(ki.ino != di.ino, "already the same inode");
    anyhow::ensure!(di.nlink == 1, "duplicate is hard-linked");
    anyhow::ensure!(!is_held(&e.db(), &d.to_string_lossy(), None)?, "leased");
    if fsutil::open_by_other_process(&d) == Some(true) {
        bail!("duplicate is open by another process");
    }
    let (hk, _) = crate::hash::hash_file(&k)?;
    let (hd, di2) = crate::hash::hash_file(&d)?;
    anyhow::ensure!(hk.b3 == hd.b3, "content differs");
    anyhow::ensure!(di2.same_content_identity(&di), "duplicate changed");
    let alloc = std::os::unix::fs::MetadataExt::blocks(&std::fs::symlink_metadata(&d)?) * 512;
    fsutil::clone_replace(&k, &d, &di)?;
    let (hn, _) = crate::hash::hash_file(&d)?;
    anyhow::ensure!(hn.b3 == hk.b3, "post-clone verification failed");
    let db = e.db();
    crate::db::add_savings(&db, alloc)?;
    crate::journal::log(
        &db,
        &e.actor,
        "deduped",
        Some(&d.to_string_lossy()),
        None,
        serde_json::json!({"clone_of": k.to_string_lossy(), "alloc_bytes": alloc}),
    )?;
    Ok(alloc)
}

/// Re-verify an archived object (read-back). Marks corruption/missing without touching local data.
pub fn verify_artifact(e: &Engine, id: &str) -> Result<&'static str> {
    let a = load(&e.db(), id)?;
    let b = e.backend()?;
    let rref = remote_ref(&e.db(), &a)?;
    let cancel = AtomicBool::new(false);
    match verify_ref(&**b, &rref, true, &cancel) {
        Ok(m) => {
            e.db().execute("UPDATE objects SET verified_at=?1, verify_method=?2 WHERE content_id=?3", params![now(), m, rref.object_cid])?;
            e.log("verified", Some(&a.path), Some(id), serde_json::json!({"method": m}));
            Ok(m)
        }
        Err(err) => {
            let st = match backend::kind_of(&err) {
                Some(ErrKind::NotFound) => state::MISSING_REMOTE,
                Some(ErrKind::Corrupt) => state::CORRUPT_REMOTE,
                _ => return Err(err),
            };
            // Only flag; local copies (if any) are untouched and become non-evictable. A damaged
            // bundle range flags only that member; a missing or wrong bundle object flags all.
            let whole = rref.offset.is_none() || backend::kind_of(&err) == Some(ErrKind::NotFound) || !format!("{err:#}").contains("bundle member");
            if whole {
                e.db().execute("DELETE FROM objects WHERE content_id=?1", [&rref.object_cid])?;
                match &rref.bundle_id {
                    Some(bid) => {
                        e.db().execute("UPDATE artifacts SET error=?1, updated_at=?2 WHERE bundle_id=?3", params![format!("{st}: {err:#}"), now(), bid])?
                    }
                    None => e.db().execute(
                        "UPDATE artifacts SET error=?1, updated_at=?2 WHERE content_id=?3 AND bundle_id IS NULL",
                        params![format!("{st}: {err:#}"), now(), a.content_id],
                    )?,
                };
            }
            if matches!(a.state.as_str(), "archived" | "restored") {
                set_state(&e.db(), id, st, Some(&format!("{err:#}")))?;
            }
            e.log("verify_failed", Some(&a.path), Some(id), serde_json::json!({"state": st, "error": format!("{err:#}")}));
            Err(err)
        }
    }
}

// ---------- registry queries ----------

pub fn find(conn: &Connection, q: &str, project: Option<&str>, limit: i64) -> Result<Vec<Artifact>> {
    let like = format!("%{}%", crate::scan::like_escape(q));
    let plike = project.map(|p| format!("{}%", crate::scan::like_escape(p))).unwrap_or_else(|| "%".into());
    let mut st = conn.prepare(&format!(
        "SELECT {COLS} FROM artifacts WHERE (path LIKE ?1 ESCAPE '\\' OR name LIKE ?1 ESCAPE '\\' OR content_id = ?2) AND COALESCE(project,'') LIKE ?3 ESCAPE '\\'
         ORDER BY updated_at DESC LIMIT ?4"
    ))?;
    let v = st.query_map(params![like, q, plike, limit], from_row)?.collect::<Result<Vec<_>, _>>()?;
    Ok(v)
}

/// Resolve an artifact by id, or by path (latest version, or a specific version).
pub fn resolve(conn: &Connection, id_or_path: &str, version: Option<i64>) -> Result<Artifact> {
    if id_or_path.len() == 32 && id_or_path.chars().all(|c| c.is_ascii_hexdigit()) {
        if let Ok(a) = load(conn, id_or_path) {
            return Ok(a);
        }
    }
    let p = crate::paths::absolute_lexical(Path::new(id_or_path))?;
    // Artifacts are recorded under canonical paths; the file itself may be gone (evicted), so
    // canonicalise the parent directory (e.g. /var/... -> /private/var/...).
    let canon = p.parent().and_then(|d| std::fs::canonicalize(d).ok()).zip(p.file_name()).map(|(d, n)| d.join(n));
    let sql = match version {
        Some(_) => format!("SELECT {COLS} FROM artifacts WHERE path=?1 AND version=?2"),
        None => format!(
            "SELECT {COLS} FROM artifacts WHERE path=?1 AND ?2 IS NULL AND state NOT IN ('failed','cancelled','source_changed') ORDER BY version DESC LIMIT 1"
        ),
    };
    for cand in std::iter::once(&p).chain(canon.iter()) {
        if let Some(a) = conn.query_row(&sql, params![cand.to_string_lossy(), version], from_row).optional()? {
            return Ok(a);
        }
    }
    bail!("no archived artifact for {}", p.display())
}

/// Delete one quarantined cleanup (regenerable directory). Refuses unexpected paths and
/// directories that now contain protected files.
pub fn purge_cleanup(e: &Engine, id: &str) -> Result<u64> {
    let (q, orig, st): (String, String, String) =
        e.db().query_row("SELECT quarantine_path, path, state FROM cleanups WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    anyhow::ensure!(st == "quarantined", "cleanup is {st}");
    let qp = PathBuf::from(&q);
    check_quarantine_location(e, &qp, &format!("clean-{id}"))?;
    if let Some(p) = first_protected_descendant_as(&e.guard, &qp, Path::new(&orig))? {
        bail!("not purged: contains protected file {}; restore with `tier clean undo {id}`", p.display());
    }
    let (_, alloc, _) = fsutil::dir_usage(&qp);
    match std::fs::symlink_metadata(&qp) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(&qp)?,
        Ok(_) => std::fs::remove_file(&qp)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let db = e.db();
    db.execute("UPDATE cleanups SET state='purged', purged_at=?1 WHERE id=?2", params![now(), id])?;
    let _ = crate::repro::sync_cleanup_state(&db, id, "purged");
    crate::db::add_savings(&db, alloc)?;
    crate::journal::log(&db, &e.actor, "cleanup_purged", Some(&q), None, serde_json::json!({"alloc_bytes": alloc}))?;
    crate::journal::bytes_moved(&db, "cleanup_purged");
    Ok(alloc)
}

/// One locally quarantined item that a purge would delete.
#[derive(Debug, Clone, Serialize)]
pub struct ReclaimItem {
    /// artifact id or cleanup id
    pub id: String,
    /// "archived_file" (verified copy in the cloud) or "regenerable_dir" (no cloud copy: rebuild it)
    pub kind: String,
    pub path: String,
    pub quarantine_path: String,
    pub size: u64,
    /// Blocks currently allocated to the quarantined data: an *estimate* of what deleting frees.
    pub alloc_bytes: u64,
    pub quarantined_at: i64,
    pub purgeable_at: i64,
    pub purgeable_now: bool,
}

/// (id, path, quarantine_path, size, quarantined_at)
type QuarantineRow = (String, String, Option<String>, i64, Option<i64>);

/// Fast SQLite-only quarantine summary (`<1 ms`, zero recursive directory walks).
#[derive(Debug, Default, Clone, Serialize)]
pub struct QuarantineSummary {
    pub items: usize,
    pub alloc_bytes: u64,
    pub purgeable_now_bytes: u64,
    pub next_purgeable_at: Option<i64>,
}

pub fn quarantine_summary_fast(e: &Engine) -> Result<QuarantineSummary> {
    let grace = e.cfg.archive.quarantine_hours as i64 * 3600;
    let t = now();
    let db = e.db();
    let mut s = QuarantineSummary::default();
    let mut st = db.prepare(
        "SELECT size, COALESCE(quarantined_at, updated_at) FROM artifacts WHERE state='quarantined'
         UNION ALL
         SELECT size, created_at FROM cleanups WHERE state='quarantined'",
    )?;
    let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
    for r in rows {
        let (sz, qa) = r?;
        let sz = sz.max(0) as u64;
        let p_at = qa + grace;
        s.items += 1;
        s.alloc_bytes = s.alloc_bytes.saturating_add(sz);
        if p_at <= t {
            s.purgeable_now_bytes = s.purgeable_now_bytes.saturating_add(sz);
        } else {
            s.next_purgeable_at = Some(s.next_purgeable_at.map_or(p_at, |cur| cur.min(p_at)));
        }
    }
    Ok(s)
}

/// Everything currently in quarantine (taking disk space) with when it becomes purgeable.
pub fn reclaim_candidates(e: &Engine) -> Result<Vec<ReclaimItem>> {
    let grace = e.cfg.archive.quarantine_hours as i64 * 3600;
    let t = now();
    let mut v = vec![];
    let rows: Vec<QuarantineRow> = {
        let db = e.db();
        let mut st = db.prepare("SELECT id, path, quarantine_path, size, quarantined_at FROM artifacts WHERE state='quarantined' ORDER BY quarantined_at")?;
        let r = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<Vec<_>, _>>()?;
        r
    };
    for (id, path, q, size, qa) in rows {
        let q = q.unwrap_or_default();
        let alloc = std::fs::symlink_metadata(&q).map(|m| std::os::unix::fs::MetadataExt::blocks(&m) * 512).unwrap_or(0);
        let qa = qa.unwrap_or(t);
        v.push(ReclaimItem {
            id,
            kind: "archived_file".into(),
            path,
            quarantine_path: q,
            size: size as u64,
            alloc_bytes: alloc,
            quarantined_at: qa,
            purgeable_at: qa + grace,
            purgeable_now: qa + grace <= t,
        });
    }
    let rows: Vec<(String, String, String, i64, i64)> = {
        let db = e.db();
        let mut st = db.prepare("SELECT id, path, quarantine_path, size, created_at FROM cleanups WHERE state='quarantined' ORDER BY created_at")?;
        let r = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<Vec<_>, _>>()?;
        r
    };
    for (id, path, q, size, qa) in rows {
        let (_, alloc, _) = fsutil::dir_usage(Path::new(&q));
        v.push(ReclaimItem {
            id,
            kind: "regenerable_dir".into(),
            path,
            quarantine_path: q,
            size: size as u64,
            alloc_bytes: alloc,
            quarantined_at: qa,
            purgeable_at: qa + grace,
            purgeable_now: qa + grace <= t,
        });
    }
    Ok(v)
}

#[derive(Debug, Default, Serialize)]
pub struct ReclaimReport {
    pub purged: Vec<String>,
    pub kept: Vec<String>,
    /// Sum of blocks the purged items held (estimate of space returned).
    pub estimated_freed_bytes: u64,
    /// Volume free space measured before and after (other activity and APFS snapshots affect it).
    pub avail_before: Option<u64>,
    pub avail_after: Option<u64>,
}

/// "Free space now": purge the selected quarantined items (all if `ids` is None) before the
/// grace period ends. Archived files are re-hashed locally and their remote copy re-verified first.
pub fn reclaim_now(e: &Engine, ids: Option<&[String]>) -> Result<ReclaimReport> {
    let items = reclaim_candidates(e)?;
    if let Some(ids) = ids {
        for id in ids {
            anyhow::ensure!(items.iter().any(|i| &i.id == id), "{id} is not in quarantine");
        }
    }
    let probe = items.first().map(|i| PathBuf::from(&i.quarantine_path)).and_then(|p| p.parent().map(Path::to_path_buf));
    let avail = || probe.as_deref().and_then(|p| fsutil::volume_space(p).ok()).map(|v| v.avail);
    let mut rep = ReclaimReport { avail_before: avail(), ..Default::default() };
    for it in items.iter().filter(|i| ids.map(|s| s.contains(&i.id)).unwrap_or(true)) {
        let r = if it.kind == "archived_file" { purge_artifact(e, &it.id) } else { purge_cleanup(e, &it.id) };
        match r {
            Ok(b) => {
                rep.purged.push(it.id.clone());
                rep.estimated_freed_bytes += b;
            }
            Err(x) => rep.kept.push(format!("{} ({}): {x:#}", it.path, it.id)),
        }
    }
    rep.avail_after = avail();
    Ok(rep)
}

/// Number of APFS local snapshots on the volume holding `p` (they keep deleted blocks allocated).
pub fn local_snapshot_count(p: &Path) -> Option<usize> {
    let o = std::process::Command::new("/usr/bin/tmutil").arg("listlocalsnapshots").arg(p).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).lines().filter(|l| l.contains("com.apple")).count())
}
