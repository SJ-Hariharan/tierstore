//! Scale tests on the local backend (no network). Ignored by default because they write
//! gigabytes; run them with
//!
//!   cargo test --release --test scale -- --ignored --nocapture --test-threads 1
//!
//! `TIERSTORE_SCALE_GIB` (default 1) sets the large-file size, `TIERSTORE_SCALE_FILES`
//! (default 10000) the small-file count. Each test prints one JSON line of measurements.

mod common;
use common::*;
use std::io::Write;
use std::time::Instant;

fn max_rss_bytes() -> u64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    ru.ru_maxrss as u64 // bytes on macOS (kilobytes on Linux)
}

fn env_u64(k: &str, d: u64) -> u64 {
    std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
}

/// Write `len` pseudo-random bytes without holding them in memory; returns BLAKE3 hex.
fn write_big(p: &std::path::Path, len: u64) -> String {
    let mut f = std::io::BufWriter::with_capacity(8 << 20, std::fs::File::create(p).unwrap());
    let mut h = blake3::Hasher::new();
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut buf = vec![0u8; 8 << 20];
    let mut left = len;
    while left > 0 {
        for c in buf.as_chunks_mut::<8>().0 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            c.copy_from_slice(&x.to_le_bytes());
        }
        let n = left.min(buf.len() as u64) as usize;
        f.write_all(&buf[..n]).unwrap();
        h.update(&buf[..n]);
        left -= n as u64;
    }
    f.flush().unwrap();
    h.finalize().to_hex().to_string()
}

#[test]
#[ignore]
fn scale_gb_file_roundtrip() {
    let gib = env_u64("TIERSTORE_SCALE_GIB", 1);
    let len = gib << 30;
    let t = T::new();
    let p = t.root.join("big/dataset.bin");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let t0 = Instant::now();
    let want = write_big(&p, len);
    let write_s = t0.elapsed().as_secs_f64();
    age(&p, 120);
    let rss0 = max_rss_bytes();
    let e = t.engine();

    let t1 = Instant::now();
    let o = tierstore::archive::queue_archive(&e, &p, false).unwrap();
    drain(&e);
    let archive_s = t1.elapsed().as_secs_f64();
    assert_eq!(state(&e, &o.artifact_id), "archived");

    let t2 = Instant::now();
    tierstore::archive::evict(&e, &o.artifact_id).unwrap(); // quarantine_hours = 0 in tests: purged after re-verify
    let evict_s = t2.elapsed().as_secs_f64();
    assert!(!p.exists());
    assert_eq!(state(&e, &o.artifact_id), "evicted");

    let t3 = Instant::now();
    let r = restore(&e, &o.artifact_id, None).unwrap();
    let restore_s = t3.elapsed().as_secs_f64();
    assert_eq!(r.method, "download");
    let (h, _) = tierstore::hash::hash_file(&p).unwrap();
    assert_eq!(h.b3, want, "restored bytes differ");
    let rss = max_rss_bytes();
    let mb = len as f64 / 1e6;
    println!(
        "{}",
        serde_json::json!({
            "test": "scale_gb_file_roundtrip", "bytes": len,
            "write_s": write_s, "archive_s": archive_s, "evict_purge_s": evict_s, "restore_s": restore_s,
            "archive_MBps": mb / archive_s, "restore_MBps": mb / restore_s,
            "max_rss_before_ops": rss0, "max_rss_after_ops": rss,
        })
    );
    // Streaming, not buffering: a GiB-scale file must not pull the process anywhere near its size.
    assert!(rss < 256 << 20, "peak RSS {rss} bytes for a {len}-byte file");
}

#[test]
#[ignore]
fn scale_many_small_files() {
    let n = env_u64("TIERSTORE_SCALE_FILES", 10_000) as usize;
    let t = T::with(|c| c.transfers.concurrency = 4);
    let mut paths = Vec::with_capacity(n);
    let mut total = 0u64;
    for i in 0..n {
        let len = 1024 + (i * 7919) % 7168; // 1–8 KiB
        let p = t.root.join(format!("small/{:03}/f{i:05}.dat", i / 100));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, data(i as u64 + 1000, len)).unwrap();
        age(&p, 60);
        total += len as u64;
        paths.push(p);
    }
    let e = t.engine();

    let t0 = Instant::now();
    let mut ids = Vec::with_capacity(n);
    for p in &paths {
        ids.push(tierstore::archive::queue_archive(&e, p, false).unwrap().artifact_id);
    }
    let queue_s = t0.elapsed().as_secs_f64();
    let stop = std::sync::atomic::AtomicBool::new(false);
    tierstore::transfer::drain_parallel(&e, 4, &stop).unwrap();
    let archive_s = t0.elapsed().as_secs_f64();
    let archived: i64 = e.db().query_row("SELECT COUNT(*) FROM artifacts WHERE state='archived'", [], |r| r.get(0)).unwrap();
    assert_eq!(archived as usize, n);

    let t1 = Instant::now();
    for id in &ids {
        tierstore::archive::evict(&e, id).unwrap();
    }
    let evict_s = t1.elapsed().as_secs_f64();

    let t2 = Instant::now();
    for id in &ids {
        restore(&e, id, None).unwrap();
    }
    let restore_s = t2.elapsed().as_secs_f64();
    for (i, p) in paths.iter().enumerate() {
        let len = 1024 + (i * 7919) % 7168;
        assert_eq!(std::fs::read(p).unwrap(), data(i as u64 + 1000, len), "{}", p.display());
    }
    println!(
        "{}",
        serde_json::json!({
            "test": "scale_many_small_files", "files": n, "bytes": total,
            "queue_s": queue_s, "archive_s": archive_s, "evict_purge_s": evict_s, "restore_s": restore_s,
            "archive_files_per_s": n as f64 / archive_s, "restore_files_per_s": n as f64 / restore_s,
            "max_rss": max_rss_bytes(),
        })
    );
}
