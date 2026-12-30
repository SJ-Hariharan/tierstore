//! FastCDC content-defined chunking with cross-file deduplication and smart zstd compression.
//!
//! Large files (≥ `archive.chunk_threshold_bytes`) are split into variable-size chunks
//! (1–8 MiB, 4 MiB average) using FastCDC v2020. Each chunk is content-addressed by BLAKE3,
//! stored once in the `chunks` table and remote `chunks/<xx>/<cid>`, and optionally zstd-compressed.

use crate::backend::{self, Ctl, ErrKind};
use crate::compress;
use crate::engine::Engine;
use crate::util::now;
use anyhow::{bail, Context, Result};
use md5::{Digest, Md5};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

pub const CHUNK_MIN: u32 = 1 << 20; // 1 MiB
pub const CHUNK_AVG: u32 = 4 << 20; // 4 MiB
pub const CHUNK_MAX: u32 = 8 << 20; // 8 MiB

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkRef {
    pub chunk_id: String,
    pub offset: u64,
    pub raw_size: u64,
    pub stored_size: u64,
    /// "none" | "zstd"
    pub compression: String,
    pub md5: Option<String>,
    pub remote_key: String,
}

pub fn chunk_key(chunk_id: &str) -> String {
    format!("chunks/{}/{}", &chunk_id[..2], chunk_id)
}

/// Streams `src` through FastCDC, deduplicates against the local `chunks` table and remote store,
/// uploads only unseen chunks in parallel, verifies every uploaded chunk, and returns the chunk
/// recipe plus total bytes stored remotely for this file.
pub fn split_and_upload(e: &Engine, src: &Path, expected_b3: &str, compress_zstd: bool, ctl: &Ctl) -> Result<(Vec<ChunkRef>, u64)> {
    let b = e.backend()?.clone();
    let file = File::open(src).with_context(|| format!("open {}", src.display()))?;
    let cdc = fastcdc::v2020::StreamCDC::new(file, CHUNK_MIN, CHUNK_AVG, CHUNK_MAX);

    let mut whole_b3 = blake3::Hasher::new();
    let mut refs: Vec<ChunkRef> = Vec::new();
    let mut pending: Vec<(String, Vec<u8>, u64, String, String)> = Vec::new(); // (cid, stored_bytes, raw_len, compression, md5)
    let mut seen_batch: HashSet<String> = HashSet::new();
    let mut offset = 0u64;

    for chunk in cdc {
        if ctl.cancelled() {
            return Err(backend::err(ErrKind::Cancelled, "cancelled"));
        }
        let ch = chunk.context("fastcdc read chunk")?;
        whole_b3.update(&ch.data);
        let cid = blake3::hash(&ch.data).to_hex().to_string();
        let raw_size = ch.data.len() as u64;
        let rkey = chunk_key(&cid);

        // Already recorded & verified in local DB?
        let existing: Option<(i64, String, Option<String>)> = e
            .db()
            .query_row("SELECT stored_size, compression, md5 FROM chunks WHERE chunk_id=?1", [&cid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;

        if let Some((stored_size, compression, md5)) = existing {
            refs.push(ChunkRef { chunk_id: cid, offset, raw_size, stored_size: stored_size.max(0) as u64, compression, md5, remote_key: rkey });
        } else {
            let (stored_bytes, comp) = if compress_zstd { compress::compress_bytes_if_worth(&ch.data) } else { (ch.data, "none") };
            let md5_hex = hex::encode(Md5::digest(&stored_bytes));
            let stored_size = stored_bytes.len() as u64;
            if seen_batch.insert(cid.clone()) {
                pending.push((cid.clone(), stored_bytes, raw_size, comp.to_string(), md5_hex.clone()));
            }
            refs.push(ChunkRef { chunk_id: cid, offset, raw_size, stored_size, compression: comp.to_string(), md5: Some(md5_hex), remote_key: rkey });
        }
        offset += raw_size;
    }

    let got_b3 = whole_b3.finalize().to_hex().to_string();
    if got_b3 != expected_b3 {
        bail!("source changed while chunking (expected {expected_b3}, got {got_b3})");
    }

    let total_stored: u64 = refs.iter().map(|r| r.stored_size).sum();
    if !pending.is_empty() {
        let workers = e.cfg.transfers.concurrency.clamp(1, 4).min(pending.len());
        let next = AtomicUsize::new(0);
        let first_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
        let failed = AtomicBool::new(false);
        let tmp_dir = e.data_dir.join("run");
        let _ = std::fs::create_dir_all(&tmp_dir);

        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| loop {
                    if failed.load(Ordering::Relaxed) || ctl.cancelled() {
                        break;
                    }
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    if idx >= pending.len() {
                        break;
                    }
                    let (cid, bytes, raw_size, comp, md5_hex) = &pending[idx];
                    let res = upload_one_chunk(e, b.as_ref(), &tmp_dir, cid, bytes, *raw_size, comp, md5_hex, ctl);
                    if let Err(err) = res {
                        failed.store(true, Ordering::Relaxed);
                        let mut g = first_err.lock().unwrap_or_else(|p| p.into_inner());
                        if g.is_none() {
                            *g = Some(err);
                        }
                        break;
                    }
                });
            }
        });
        if ctl.cancelled() {
            return Err(backend::err(ErrKind::Cancelled, "cancelled"));
        }
        if let Some(err) = first_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
            return Err(err);
        }
    }

    Ok((refs, total_stored))
}

#[allow(clippy::too_many_arguments)]
fn upload_one_chunk(
    e: &Engine,
    b: &dyn backend::Backend,
    tmp_dir: &Path,
    cid: &str,
    bytes: &[u8],
    raw_size: u64,
    comp: &str,
    md5_hex: &str,
    ctl: &Ctl,
) -> Result<()> {
    let rkey = chunk_key(cid);
    let stored_size = bytes.len() as u64;
    // Check if the chunk already exists remotely (e.g. rebuild or concurrent agent upload).
    if let Ok(Some(st)) = b.stat(&rkey) {
        if st.size == stored_size && st.md5.as_deref().map(|m| m.eq_ignore_ascii_case(md5_hex)).unwrap_or(true) {
            let db = e.db();
            db.execute(
                "INSERT OR REPLACE INTO chunks(chunk_id, remote_key, raw_size, stored_size, compression, md5, verified_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![cid, rkey, raw_size as i64, stored_size as i64, comp, md5_hex, now()],
            )?;
            return Ok(());
        }
    }
    let stage = format!("staging/chunk-{}-{}", cid, crate::util::rand_id());
    let tmp = tmp_dir.join(format!("chunk-{}-{}.tmp", cid, crate::util::rand_id()));
    std::fs::write(&tmp, bytes)?;
    let res = (|| -> Result<()> {
        b.put_file(&tmp, &stage, ctl)?;
        let st = b.stat(&stage)?.context("uploaded chunk missing from staging")?;
        anyhow::ensure!(st.size == stored_size, "chunk size mismatch (expected {stored_size}, got {})", st.size);
        if b.caps().server_md5 && !e.cfg.backend.always_readback {
            let remote_md5 = st.md5.as_deref().context("provider did not return MD5 for chunk")?;
            anyhow::ensure!(remote_md5.eq_ignore_ascii_case(md5_hex), "chunk MD5 mismatch");
        } else {
            let (rb3, rsz) = b.read_b3(&stage, ctl)?;
            let local_b3 = blake3::hash(bytes).to_hex().to_string();
            anyhow::ensure!(rsz == stored_size && rb3 == local_b3, "chunk read-back verification failed");
        }
        if b.stat(&rkey)?.is_none() {
            b.rename(&stage, &rkey)?;
        } else {
            let _ = b.delete(&stage);
        }
        let db = e.db();
        db.execute(
            "INSERT OR REPLACE INTO chunks(chunk_id, remote_key, raw_size, stored_size, compression, md5, verified_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![cid, rkey, raw_size as i64, stored_size as i64, comp, md5_hex, now()],
        )?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&tmp);
    if res.is_err() {
        let _ = b.delete(&stage);
    }
    res
}

/// Downloads, optionally decompresses, verifies every chunk's BLAKE3 and reassembles `dst`,
/// finally verifying the whole-file BLAKE3 equals `expected_b3`.
pub fn download_and_reassemble(e: &Engine, chunks: &[ChunkRef], dst: &mut File, expected_b3: &str, ctl: &Ctl) -> Result<u64> {
    let b = e.backend()?.clone();
    let workers = e.cfg.transfers.concurrency.clamp(1, 4).min(chunks.len().max(1));
    let mut whole_b3 = blake3::Hasher::new();
    let mut total = 0u64;

    // Fetch in ordered windows of `workers` so peak memory stays bounded (<= 4 * 8 MiB).
    for win in chunks.chunks(workers) {
        if ctl.cancelled() {
            return Err(backend::err(ErrKind::Cancelled, "cancelled"));
        }
        let mut results: Vec<Result<Vec<u8>>> = Vec::with_capacity(win.len());
        std::thread::scope(|s| {
            let hs: Vec<_> = win
                .iter()
                .map(|c| {
                    let b = b.clone();
                    s.spawn(move || -> Result<Vec<u8>> {
                        let stored = b.get_bytes(&c.remote_key)?;
                        if stored.len() as u64 != c.stored_size {
                            bail!("chunk {} size mismatch (expected {}, got {})", c.chunk_id, c.stored_size, stored.len());
                        }
                        let raw = if c.compression == "zstd" { compress::decompress_zstd_bytes(&stored)? } else { stored };
                        let got = blake3::hash(&raw).to_hex().to_string();
                        if got != c.chunk_id {
                            bail!("chunk {} BLAKE3 mismatch (got {got})", c.chunk_id);
                        }
                        Ok(raw)
                    })
                })
                .collect();
            for h in hs {
                results.push(h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("chunk download worker panicked"))));
            }
        });
        for r in results {
            let raw = r?;
            whole_b3.update(&raw);
            dst.write_all(&raw)?;
            total += raw.len() as u64;
        }
    }
    let got_b3 = whole_b3.finalize().to_hex().to_string();
    if got_b3 != expected_b3 {
        bail!("reassembled file BLAKE3 mismatch (expected {expected_b3}, got {got_b3})");
    }
    Ok(total)
}
