//! Small-file bundles on the local backend: packing, single-member restore by range, per-member
//! corruption detection, a file changing before it is packed, and registry rebuild from bundle
//! manifests alone.

mod common;
use common::*;
use std::path::PathBuf;
use tierstore::{archive, recovery};

fn bundled() -> T {
    T::with(|c| {
        c.archive.bundle_small_files = true;
        c.archive.bundle_max_file_bytes = 64 * 1024;
        c.archive.bundle_target_bytes = 1 << 20;
        c.archive.bundle_min_files = 2;
    })
}

fn small_set(t: &T, n: usize) -> Vec<(PathBuf, Vec<u8>)> {
    (0..n)
        .map(|i| {
            let c = data(100 + i as u64, 2_000 + i * 1_500);
            (t.write(&format!("notes/n{i:03}.txt"), &c, 90), c)
        })
        .collect()
}

fn queue_all(t: &T, files: &[(PathBuf, Vec<u8>)], evict: bool) -> Vec<String> {
    let e = t.engine();
    files.iter().map(|(p, _)| archive::queue_archive(&e, p, evict).unwrap().artifact_id).collect()
}

#[test]
fn b01_small_files_share_one_object_and_restore_alone() {
    let t = bundled();
    let files = small_set(&t, 20);
    let big = data(7, 200_000);
    let bigp = t.write("media/big.bin", &big, 90);
    let ids = queue_all(&t, &files, true);
    let e = t.engine();
    let big_id = archive::queue_archive(&e, &bigp, true).unwrap().artifact_id;
    assert_eq!(drain(&e), 21);
    // 20 members in one bundle object + the large file on its own.
    assert_eq!(t.remote_objects().len(), 2, "{:?}", t.remote_objects());
    let bids: std::collections::HashSet<Option<String>> = ids.iter().map(|id| archive::load(&e.db(), id).unwrap().bundle_id).collect();
    assert_eq!(bids.len(), 1);
    assert!(bids.iter().next().unwrap().is_some());
    assert!(archive::load(&e.db(), &big_id).unwrap().bundle_id.is_none());
    for id in ids.iter().chain([&big_id]) {
        assert_eq!(state(&e, id), "evicted", "quarantine_hours = 0 purges after the verified eviction");
    }
    for (p, _) in &files {
        assert!(!p.exists());
    }
    // One member back by itself, byte-exact; its neighbours stay evicted.
    let r = restore(&e, &ids[7], None).unwrap();
    assert_eq!(r.method, "download");
    assert_eq!(std::fs::read(&files[7].0).unwrap(), files[7].1);
    assert!(!files[6].0.exists() && !files[8].0.exists());
    // Verify every member (range read-back) and restore the rest.
    for id in &ids {
        assert_eq!(archive::verify_artifact(&e, id).unwrap(), "readback_blake3_range");
    }
    for (i, id) in ids.iter().enumerate() {
        if i != 7 {
            restore(&e, id, None).unwrap();
        }
        assert_eq!(std::fs::read(&files[i].0).unwrap(), files[i].1);
    }
    // No pack files left behind locally.
    assert_eq!(std::fs::read_dir(t.data.join("bundles")).map(|d| d.count()).unwrap_or(0), 0);
}

#[test]
fn b02_damaged_member_range_is_caught_and_flags_only_that_member() {
    let t = bundled();
    let files = small_set(&t, 5);
    let ids = queue_all(&t, &files, false);
    let e = t.engine();
    drain(&e);
    let a = archive::load(&e.db(), &ids[2]).unwrap();
    let obj = t.remote_objects().into_iter().next().unwrap();
    let mut bytes = std::fs::read(&obj).unwrap();
    bytes[a.bundle_offset.unwrap() as usize + 10] ^= 0xff;
    std::fs::write(&obj, &bytes).unwrap();
    // The damaged member cannot be verified, so it cannot be evicted; local file untouched.
    assert!(archive::evict(&e, &ids[2]).is_err());
    assert_eq!(std::fs::read(&files[2].0).unwrap(), files[2].1);
    assert!(archive::verify_artifact(&e, &ids[2]).is_err());
    assert_eq!(state(&e, &ids[2]), "corrupt_remote");
    // Its neighbours' ranges are intact and still verify and evict.
    assert_eq!(archive::verify_artifact(&e, &ids[1]).unwrap(), "readback_blake3_range");
    archive::evict(&e, &ids[3]).unwrap();
    restore(&e, &ids[3], None).unwrap();
    assert_eq!(std::fs::read(&files[3].0).unwrap(), files[3].1);
}

#[test]
fn b03_file_changed_before_packing_is_left_out() {
    let t = bundled();
    let files = small_set(&t, 6);
    let ids = queue_all(&t, &files, true);
    std::fs::write(&files[4].0, b"edited after it was queued").unwrap();
    let e = t.engine();
    drain(&e);
    assert_eq!(state(&e, &ids[4]), "source_changed");
    assert!(archive::load(&e.db(), &ids[4]).unwrap().bundle_id.is_none());
    assert_eq!(std::fs::read(&files[4].0).unwrap(), b"edited after it was queued", "changed file is never touched");
    for (i, id) in ids.iter().enumerate() {
        if i != 4 {
            assert_eq!(state(&e, id), "evicted");
            restore(&e, id, None).unwrap();
            assert_eq!(std::fs::read(&files[i].0).unwrap(), files[i].1);
        }
    }
}

#[test]
fn b04_registry_rebuilds_from_bundle_manifests() {
    let t = bundled();
    let files = small_set(&t, 8);
    let ids = queue_all(&t, &files, true);
    {
        let e = t.engine();
        drain(&e);
    }
    for f in ["state.db", "state.db-wal", "state.db-shm"] {
        let _ = std::fs::remove_file(t.data.join(f));
    }
    let e = t.engine();
    // roots are restored from the roots backup by Engine::open
    let rep = recovery::rebuild_from_remote(&e).unwrap();
    assert_eq!(rep.bundles, 1, "{rep:?}");
    assert_eq!(rep.imported, 8, "{rep:?}");
    for (i, id) in ids.iter().enumerate() {
        assert_eq!(state(&e, id), "evicted");
        let a = archive::resolve(&e.db(), &files[i].0.to_string_lossy(), None).unwrap();
        assert_eq!(&a.id, id);
        restore(&e, id, None).unwrap();
        assert_eq!(std::fs::read(&files[i].0).unwrap(), files[i].1);
    }
}

#[test]
fn b05_lone_small_file_uploads_on_its_own() {
    let t = bundled();
    let files = small_set(&t, 1);
    let ids = queue_all(&t, &files, false);
    let e = t.engine();
    assert_eq!(drain(&e), 1);
    let a = archive::load(&e.db(), &ids[0]).unwrap();
    assert!(a.bundle_id.is_none());
    assert_eq!(a.state, "archived");
}
