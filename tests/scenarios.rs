//! Mandatory scenarios (numbers refer to the requirement list in docs/TESTING.md).

mod common;
use common::*;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tierstore::archive;

fn file_row(e: &tierstore::Engine, p: &Path) -> Option<(String, String, String)> {
    e.db().query_row("SELECT category, action, reason FROM files WHERE path=?1", [p.to_string_lossy()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ok()
}

// 1. Existing files are scanned and classified correctly.
#[test]
fn s01_scan_and_classify() {
    let t = T::new();
    let movie = t.write("Downloads/movie.mp4", &data(1, 4096), 90);
    let recent = t.write("Downloads/new.pdf", &data(2, 4096), 0);
    let env = t.write("proj/.env", b"SECRET=1", 90);
    let tiny = t.write("notes/tiny.txt", b"hi", 90);
    let ckpt = t.write("ml/checkpoints/step100.ckpt", &data(3, 8192), 30);
    let unknown = t.write("misc/blob.xyz", &data(4, 4096), 90);
    t.write("web/package.json", b"{}", 1);
    t.write("web/package-lock.json", b"{}", 1);
    t.write("web/node_modules/a/index.js", &data(5, 4096), 1);
    t.write("rs/Cargo.toml", b"[package]", 1);
    t.write("rs/target/debug/bin", &data(6, 4096), 1);
    let e = t.engine();
    let st = tierstore::scan::scan_all(&e).unwrap();
    assert_eq!(st.len(), 1);
    assert_eq!(file_row(&e, &movie).unwrap().1, "archive");
    assert_eq!(file_row(&e, &movie).unwrap().0, "video");
    assert_eq!(file_row(&e, &recent).unwrap().1, "keep");
    assert_eq!(file_row(&e, &env).unwrap().1, "protected");
    assert_eq!(file_row(&e, &tiny).unwrap().1, "ignore");
    assert_eq!(file_row(&e, &ckpt).unwrap().0, "checkpoint");
    assert_eq!(file_row(&e, &ckpt).unwrap().1, "archive"); // completed-checkpoints rule: idle >= 7d but < 100MB → generic idle rule? (idle 30d ≥ 30d default)
    assert_eq!(file_row(&e, &unknown).unwrap().1, "review", "unknown files default to preservation/review");
    let nm = file_row(&e, &t.root.join("web/node_modules")).unwrap();
    assert_eq!((nm.0.as_str(), nm.1.as_str()), ("node_modules", "regenerate"));
    let tg = file_row(&e, &t.root.join("rs/target")).unwrap();
    assert_eq!(tg.1, "regenerate");
    // Files inside regenerable dirs are aggregated, not listed individually.
    assert!(file_row(&e, &t.root.join("web/node_modules/a/index.js")).is_none());
}

// 2. A file is archived, verified and restored with identical content.
#[test]
fn s02_archive_verify_evict_restore_roundtrip() {
    let t = T::new();
    let content = data(10, 3 * 1024 * 1024 + 17);
    let p = t.write("docs/report.pdf", &content, 60);
    let e = t.engine();
    let q = archive::queue_archive(&e, &p, true).unwrap();
    assert_eq!(drain(&e), 1);
    assert_eq!(state(&e, &q.artifact_id), "evicted");
    assert!(!p.exists(), "evicted file must be gone locally");
    assert_eq!(t.remote_objects().len(), 1);
    assert!(t.remote.join(format!("manifests/{}.json", q.artifact_id)).exists());
    let o = restore(&e, &q.artifact_id, None).unwrap();
    assert_eq!(o.method, "download");
    assert_eq!(std::fs::read(&p).unwrap(), content);
    assert_eq!(state(&e, &q.artifact_id), "restored");
    // mtime restored
    let a = archive::load(&e.db(), &q.artifact_id).unwrap();
    let m = std::fs::metadata(&p).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(m.mtime() * 1_000_000_000 + m.mtime_nsec(), a.mtime_ns);
    // explicit read-back verification
    assert_eq!(archive::verify_artifact(&e, &q.artifact_id).unwrap(), "readback_blake3");
}

// 2b. Quarantine grace period: eviction keeps bytes locally until purge; restore from quarantine is local.
#[test]
fn s02b_quarantine_then_restore_locally() {
    let t = T::with(|c| c.archive.quarantine_hours = 24);
    let content = data(11, 50_000);
    let p = t.write("a/b.zip", &content, 60);
    let e = t.engine();
    let q = archive::queue_archive(&e, &p, true).unwrap();
    drain(&e);
    assert_eq!(state(&e, &q.artifact_id), "quarantined");
    assert!(!p.exists());
    let o = restore(&e, &q.artifact_id, None).unwrap();
    assert_eq!(o.method, "from_quarantine");
    assert_eq!(std::fs::read(&p).unwrap(), content);
    // and a forced purge after re-eviction frees it
    archive::evict(&e, &q.artifact_id).unwrap();
    let r = archive::purge_due(&e, true, false).unwrap();
    assert_eq!(r.artifacts, 1);
    assert_eq!(state(&e, &q.artifact_id), "evicted");
}

// 3. Duplicate content avoids redundant uploads.
#[test]
fn s03_dedup_avoids_reupload() {
    let t = T::new();
    let c = data(20, 200_000);
    let a = t.write("x/one.bin", &c, 60);
    let b = t.write("y/two.bin", &c, 60);
    let e = t.engine();
    let qa = archive::queue_archive(&e, &a, false).unwrap();
    drain(&e);
    let qb = archive::queue_archive(&e, &b, false).unwrap();
    drain(&e);
    assert_eq!(state(&e, &qa.artifact_id), "archived");
    assert_eq!(state(&e, &qb.artifact_id), "archived");
    assert_eq!(t.remote_objects().len(), 1, "identical content stored once");
    let dedup: i64 = e.db().query_row("SELECT dedup FROM transfers WHERE artifact_id=?1", [&qb.artifact_id], |r| r.get(0)).unwrap();
    assert_eq!(dedup, 1);
    // Re-queuing the same unchanged file is idempotent.
    let again = archive::queue_archive(&e, &a, false).unwrap();
    assert!(again.already);
    assert_eq!(again.artifact_id, qa.artifact_id);
}

// 4. Interrupted uploads preserve the original.
#[test]
fn s04_interrupted_upload_preserves_original() {
    let t = T::new();
    let c = data(30, 2 * 1024 * 1024);
    let p = t.write("big/data.parquet", &c, 60);
    let e = t.engine_faults("put_abort_after=700000");
    let q = archive::queue_archive(&e, &p, true).unwrap();
    drain(&e);
    assert_eq!(std::fs::read(&p).unwrap(), c, "original untouched");
    assert_eq!(state(&e, &q.artifact_id), "queued");
    let (st, err): (String, Option<String>) =
        e.db().query_row("SELECT state, error FROM transfers WHERE artifact_id=?1", [&q.artifact_id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(st, "queued");
    assert!(err.unwrap().contains("connection reset"));
    assert!(t.remote_objects().is_empty(), "no unverified object promoted");
    // Retry with a healthy backend succeeds.
    let e2 = t.engine();
    e2.db().execute("UPDATE transfers SET next_attempt_at=0", []).unwrap();
    drain(&e2);
    assert_eq!(state(&e2, &q.artifact_id), "evicted");
    restore(&e2, &q.artifact_id, None).unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), c);
}

// 4b. Corrupted upload is detected by verification and never promoted.
#[test]
fn s04b_corrupt_upload_detected() {
    let t = T::new();
    let c = data(31, 100_000);
    let p = t.write("x/c.bin", &c, 60);
    let e = t.engine_faults("corrupt_put");
    let q = archive::queue_archive(&e, &p, true).unwrap();
    drain(&e);
    assert_eq!(std::fs::read(&p).unwrap(), c);
    assert_ne!(state(&e, &q.artifact_id), "archived");
    assert!(t.remote_objects().is_empty());
    assert!(std::fs::read_dir(t.remote.join("staging")).map(|d| d.count()).unwrap_or(0) == 0, "failed staging upload removed");
}

// 5. Interrupted downloads do not expose partial final files.
#[test]
fn s05_interrupted_download_no_partial() {
    let t = T::new();
    let c = data(40, 1_500_000);
    let p = t.write("v/movie.mov", &c, 60);
    let e = t.engine();
    let q = archive::queue_archive(&e, &p, true).unwrap();
    drain(&e);
    assert!(!p.exists());
    let ef = t.engine_faults("get_abort_after=400000");
    assert!(restore(&ef, &q.artifact_id, None).is_err());
    assert!(!p.exists(), "no partial file at the final path");
    let leftovers: Vec<_> = std::fs::read_dir(p.parent().unwrap()).unwrap().flatten().collect();
    assert!(leftovers.is_empty(), "temp file cleaned: {leftovers:?}");
    assert_eq!(state(&ef, &q.artifact_id), "evicted");
    // corrupted download also rejected
    let ec = t.engine_faults("corrupt_get");
    assert!(restore(&ec, &q.artifact_id, None).is_err());
    assert!(!p.exists());
    restore(&e, &q.artifact_id, None).unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), c);
}

// 7. Files modified during upload are not unsafely evicted.
#[test]
fn s07_modified_during_upload_not_evicted() {
    let t = T::new();
    let c = data(50, 8 * 1024 * 1024);
    let p = t.write("w/model.safetensors", &c, 60);
    let e = Arc::new(t.engine_faults("put_delay_ms=50"));
    let q = archive::queue_archive(&e, &p, true).unwrap();
    let p2 = p.clone();
    let h = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(120));
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&p2).unwrap();
        f.write_all(b"new training step").unwrap();
    });
    drain(&e);
    h.join().unwrap();
    assert!(p.exists(), "modified file must stay local");
    assert_eq!(state(&e, &q.artifact_id), "source_changed");
    assert!(std::fs::read(&p).unwrap().ends_with(b"new training step"));
    // Re-queueing archives the new content as a new version.
    let e2 = t.engine();
    let q2 = archive::queue_archive(&e2, &p, false).unwrap();
    assert_eq!(q2.version, 2);
    drain(&e2);
    assert_eq!(state(&e2, &q2.artifact_id), "archived");
}

// 7b. Modified after archival but before eviction: eviction refuses.
#[test]
fn s07b_modified_after_archive_evict_refused() {
    let t = T::new();
    let p = t.write("w/data.csv", &data(51, 50_000), 60);
    let e = t.engine();
    let q = archive::queue_archive(&e, &p, false).unwrap();
    drain(&e);
    std::fs::write(&p, data(52, 50_000)).unwrap(); // same size, different content
    let err = archive::evict(&e, &q.artifact_id).unwrap_err();
    assert!(format!("{err:#}").contains("changed"), "{err:#}");
    assert!(p.exists());
}

// 8. Protected files cannot be archived or deleted through unauthorized requests.
#[test]
fn s08_protected_files() {
    let t = T::new();
    let env = t.write("app/.env", &data(60, 4096), 90);
    let key = t.write("keys/server.pem", &data(61, 4096), 90);
    let sneaky = t.write("misc/notes.bin", b"-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n", 90);
    let e = t.engine();
    assert!(archive::queue_archive(&e, &env, true).is_err());
    assert!(archive::queue_archive(&e, &key, true).is_err());
    assert!(archive::queue_archive(&e, &sneaky, true).is_err(), "content sniffing refuses private keys");
    // MCP cannot archive or evict by default, and has no deletion tool at all. The only tools
    // that mention eviction are undo_eviction (a restore) and evict_file (needs the `evict`
    // scope *and* mcp.allow_evict, and still only quarantines).
    let ea = Arc::new(t.engine_as("mcp:test"));
    let r = tierstore::mcp::call_tool(&ea, "archive_file", &serde_json::json!({"path": env.to_string_lossy()}));
    assert!(r.is_err());
    let r = tierstore::mcp::call_tool(&ea, "evict_file", &serde_json::json!({"path": env.to_string_lossy()}));
    assert!(r.is_err());
    let names: Vec<String> = tierstore::mcp::tool_list().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
    assert!(!names.iter().any(|n| n.contains("delete") || n.contains("purge") || n.contains("clean") || n.contains("remove")));
    let ev: Vec<&String> = names.iter().filter(|n| n.contains("evict")).collect();
    assert_eq!(ev, ["undo_eviction", "evict_file"]);
    assert!(env.exists() && key.exists() && sneaky.exists());
}

// 9. Symlinks cannot escape managed roots.
#[test]
fn s09_symlinks_cannot_escape() {
    let t = T::new();
    let secret = t.outside.join("private.mp4");
    std::fs::write(&secret, data(70, 8192)).unwrap();
    age(&secret, 90);
    std::os::unix::fs::symlink(&t.outside, t.root.join("link-dir")).unwrap();
    std::os::unix::fs::symlink(&secret, t.root.join("link-file.mp4")).unwrap();
    let e = t.engine();
    let st = tierstore::scan::scan_all(&e).unwrap();
    assert_eq!(st[0].skipped_symlinks, 2);
    let n: i64 = e.db().query_row("SELECT COUNT(*) FROM files WHERE path LIKE '%private.mp4'", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 0, "scanner never follows symlinks");
    assert!(archive::queue_archive(&e, &t.root.join("link-dir/private.mp4"), true).is_err(), "path through symlinked dir resolves outside root");
    assert!(archive::queue_archive(&e, &t.root.join("link-file.mp4"), true).is_err(), "symlink itself refused");
    assert!(archive::queue_archive(&e, &t.root.join("../outside/private.mp4"), true).is_err(), "'..' rejected");
    // Restore destination outside the root is refused.
    let p = t.write("ok.zip", &data(71, 8192), 90);
    let q = archive::queue_archive(&e, &p, false).unwrap();
    drain(&e);
    assert!(restore(&e, &q.artifact_id, Some(&t.outside.join("x.zip"))).is_err());
    assert!(restore(&e, &q.artifact_id, Some(&t.root.join("link-dir/x.zip"))).is_err(), "destination through symlink refused");
    assert!(!t.outside.join("x.zip").exists());
    assert!(secret.exists());
}

// 10. Cloud capacity exhaustion does not cause local data loss.
#[test]
fn s10_cloud_full_no_data_loss() {
    let t = T::new();
    let c = data(80, 300_000);
    let p = t.write("full/a.tar", &c, 60);
    let e = t.engine_faults("capacity_free=1000");
    let q = archive::queue_archive(&e, &p, true).unwrap();
    drain(&e);
    assert_eq!(std::fs::read(&p).unwrap(), c);
    assert_eq!(state(&e, &q.artifact_id), "queued");
    let (err, next): (String, i64) =
        e.db().query_row("SELECT error, next_attempt_at FROM transfers WHERE artifact_id=?1", [&q.artifact_id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert!(err.contains("full") || err.contains("Quota"), "{err}");
    assert!(next > tierstore::util::now() + 1000, "quota errors back off long");
}

// 11. Multiple agents requesting the same file coordinate correctly.
#[test]
fn s11_concurrent_restore_single_flight() {
    let t = T::new();
    let c = data(90, 2_000_000);
    let p = t.write("shared/weights.gguf", &c, 60);
    let e = t.engine();
    let q = archive::queue_archive(&e, &p, true).unwrap();
    drain(&e);
    assert!(!p.exists());
    let mut hs = vec![];
    for i in 0..6 {
        let data = t.data.clone();
        let remote = t.remote.clone();
        let id = q.artifact_id.clone();
        hs.push(std::thread::spawn(move || {
            // separate engines = separate DB connections, like separate MCP server processes
            let mut e = tierstore::Engine::open_at(&data, &format!("mcp:agent{i}")).unwrap();
            e.backend =
                Some(Arc::new(tierstore::backend::local::LocalBackend::new(&remote, tierstore::backend::local::Faults::parse("get_delay_ms=5")).unwrap()));
            restore(&e, &id, None).map(|o| o.method)
        }));
    }
    let methods: Vec<String> = hs.into_iter().map(|h| h.join().unwrap().unwrap()).collect();
    assert_eq!(methods.iter().filter(|m| *m == "download").count(), 1, "{methods:?}");
    assert_eq!(methods.iter().filter(|m| *m == "already_present").count(), 5);
    let downloads: i64 = e.db().query_row("SELECT COUNT(*) FROM transfers WHERE kind='download'", [], |r| r.get(0)).unwrap();
    assert_eq!(downloads, 1);
    assert_eq!(std::fs::read(&p).unwrap(), c);
}

// 12. Newly created files enter the policy engine.
#[test]
fn s12_new_files_enter_pipeline() {
    let t = T::new();
    let e = t.engine();
    tierstore::scan::scan_all(&e).unwrap();
    let p = t.write("Downloads/new-installer.dmg", &data(100, 8192), 45);
    tierstore::scan::refresh_path(&e, &p).unwrap();
    let r = file_row(&e, &p).unwrap();
    assert_eq!((r.0.as_str(), r.1.as_str()), ("installer", "archive"));
    std::fs::remove_file(&p).unwrap();
    tierstore::scan::refresh_path(&e, &p).unwrap();
    assert!(file_row(&e, &p).is_none(), "deletions are reflected");
}

// 13. Automatic archival follows configured permissions.
#[test]
fn s13_auto_archival_requires_opt_in() {
    let mk = |enabled: bool| {
        T::with(move |c| {
            c.automation.enabled = enabled;
            for r in c.rules.iter_mut() {
                if r.name == "inactive-downloads" {
                    r.auto = true;
                    r.min_size_bytes = 1024;
                }
            }
        })
    };
    for enabled in [false, true] {
        let t = mk(enabled);
        let p = t.write("Downloads/old.zip", &data(110, 8192), 45);
        let fresh = t.write("Downloads/fresh.zip", &data(111, 8192), 2);
        let e = t.engine();
        tierstore::scan::scan_all(&e).unwrap();
        let r = tierstore::policy::evaluate_auto(&e).unwrap();
        assert_eq!(r.queued, if enabled { 1 } else { 0 });
        drain(&e);
        assert_eq!(p.exists(), !enabled, "only evicted when automation is enabled");
        assert!(fresh.exists(), "recent files are never auto-archived");
    }
}

// 14. Pinned and leased files are protected.
#[test]
fn s14_pins_and_leases() {
    let t = T::new();
    let p = t.write("p/a.mp4", &data(120, 9000), 60);
    let e = t.engine();
    let q = archive::queue_archive(&e, &p, false).unwrap();
    drain(&e);
    let a = archive::load(&e.db(), &q.artifact_id).unwrap();
    tierstore::restore::set_pin(&e, &a, true).unwrap();
    assert!(archive::evict(&e, &a.id).is_err());
    tierstore::restore::set_pin(&e, &a, false).unwrap();
    let lease = tierstore::restore::acquire_lease(&e, &a.path, None, 10).unwrap();
    assert!(archive::evict(&e, &a.id).unwrap_err().to_string().contains("leased"));
    tierstore::restore::release_lease(&e, &lease).unwrap();
    archive::evict(&e, &a.id).unwrap();
    assert!(!p.exists());
}

// 15. Restore conflicts do not silently overwrite files.
#[test]
fn s15_restore_conflict() {
    let t = T::new();
    let c = data(130, 20_000);
    let p = t.write("c/doc.docx", &c, 60);
    let e = t.engine();
    let q = archive::queue_archive(&e, &p, true).unwrap();
    drain(&e);
    std::fs::write(&p, b"the user created a new file here").unwrap();
    let err = restore(&e, &q.artifact_id, None).unwrap_err();
    assert!(tierstore::restore::is_conflict(&err));
    assert_eq!(std::fs::read(&p).unwrap(), b"the user created a new file here");
    // alternative destination works
    let alt = t.root.join("c/doc (restored).docx");
    restore(&e, &q.artifact_id, Some(&alt)).unwrap();
    assert_eq!(std::fs::read(&alt).unwrap(), c);
}

// 16. Uncommitted or unpublished Git work survives optimisation.
#[test]
fn s16_git_work_survives() {
    let t = T::new();
    let repo = t.root.join("repo");
    git_init(&repo);
    t.write("repo/.gitignore", b"*.ckpt\n", 0);
    t.write("repo/src/main.py", &data(140, 4096), 90);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let modified = repo.join("src/main.py");
    std::fs::write(&modified, data(141, 5000)).unwrap();
    age(&modified, 90);
    let untracked = t.write("repo/notes/draft-results.csv", &data(142, 50_000), 90);
    let ignored = t.write("repo/model.ckpt", &data(143, 50_000), 90);
    let e = t.engine();
    tierstore::scan::scan_all(&e).unwrap();
    assert_eq!(file_row(&e, &modified).unwrap().1, "keep");
    assert_eq!(file_row(&e, &untracked).unwrap().1, "keep");
    assert_eq!(file_row(&e, &ignored).unwrap().1, "archive");
    let plan = tierstore::plan::build(&e, true).unwrap();
    assert!(plan.items.iter().all(|i| i.path != modified.to_string_lossy() && i.path != untracked.to_string_lossy()));
    let r = tierstore::plan::execute(&e, &plan.id, None, &[]).unwrap();
    assert!(r.skipped.is_empty(), "{:?}", r.skipped);
    drain(&e);
    assert!(!ignored.exists(), "git-ignored artifact evicted");
    assert!(modified.exists() && untracked.exists());
    // Even an explicit archive+evict request keeps untracked work in the work tree.
    let q = archive::queue_archive(&e, &untracked, true).unwrap();
    drain(&e);
    assert_eq!(state(&e, &q.artifact_id), "archived");
    assert!(untracked.exists());
    let a = archive::load(&e.db(), &q.artifact_id).unwrap();
    assert!(a.error.unwrap_or_default().contains("git"));
    let gs = tierstore::project::inspect_git(&repo);
    assert_eq!(gs.dirty, 1);
    assert!(gs.untracked >= 1);
}

// 17. Cloud manifests support metadata reconstruction.
#[test]
fn s17_rebuild_from_manifests() {
    let t = T::new();
    let c1 = data(150, 70_000);
    let c2 = data(151, 30_000);
    let p1 = t.write("m/a.mkv", &c1, 60);
    let p2 = t.write("m/b.flac", &c2, 60);
    {
        let e = t.engine();
        archive::queue_archive(&e, &p1, true).unwrap();
        archive::queue_archive(&e, &p2, false).unwrap();
        drain(&e);
    }
    // Lose the database entirely.
    for f in ["state.db", "state.db-wal", "state.db-shm"] {
        let _ = std::fs::remove_file(t.data.join(f));
    }
    let mut e = t.engine();
    e.add_root(&t.root, false).unwrap();
    let r = tierstore::recovery::rebuild_from_remote(&e).unwrap();
    assert_eq!(r.manifests, 2);
    assert_eq!(r.imported, 2);
    assert_eq!(r.objects_verified, 2);
    let a1 = archive::resolve(&e.db(), &p1.to_string_lossy(), None).unwrap();
    let a2 = archive::resolve(&e.db(), &p2.to_string_lossy(), None).unwrap();
    assert_eq!(a1.state, "evicted");
    assert_eq!(a2.state, "restored", "local copy detected");
    restore(&e, &a1.id, None).unwrap();
    assert_eq!(std::fs::read(&p1).unwrap(), c1);
}

// 18. Disk usage reporting distinguishes logical and allocated size.
#[test]
fn s18_logical_vs_allocated() {
    let t = T::new();
    let p = t.root.join("sparse.img");
    let f = std::fs::File::create(&p).unwrap();
    f.set_len(256 * 1024 * 1024).unwrap();
    drop(f);
    let e = t.engine();
    tierstore::scan::scan_all(&e).unwrap();
    let (size, alloc): (i64, i64) =
        e.db().query_row("SELECT size, alloc_size FROM files WHERE path=?1", [p.to_string_lossy()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(size, 256 * 1024 * 1024);
    assert!(alloc < size / 100, "sparse file allocates far less ({alloc})");
    // Hard links: eviction refused because no space would be freed.
    let h = t.write("h/orig.mp4", &data(160, 9000), 60);
    std::fs::hard_link(&h, t.root.join("h/link.mp4")).unwrap();
    let q = archive::queue_archive(&e, &h, true).unwrap();
    drain(&e);
    assert!(h.exists());
    assert!(archive::load(&e.db(), &q.artifact_id).unwrap().error.unwrap_or_default().contains("hard link"));
}

// 20. Malicious filenames cannot cause command injection.
#[test]
fn s20_malicious_filenames() {
    let t = T::new();
    let names = [
        "$(touch pwned).mp4".to_string(),
        "`touch pwned`.mp4".to_string(),
        "x; touch pwned; y.mp4".to_string(),
        "--help.mp4".to_string(),
        "-rf.mp4".to_string(),
        "new\nline.mp4".to_string(),
        "quote'\"name.mp4".to_string(),
        "ünïcødé 名前.mp4".to_string(),
    ];
    let repo = t.root.join("r");
    git_init(&repo);
    let e = t.engine();
    let mut ids = vec![];
    for (i, n) in names.iter().enumerate() {
        let p = repo.join(n);
        std::fs::write(&p, data(170 + i as u64, 5000)).unwrap();
        age(&p, 60);
    }
    tierstore::scan::scan_all(&e).unwrap(); // runs git over these names
    for n in &names {
        let p = repo.join(n);
        // untracked in git → archive allowed (copy), eviction refused; use a non-repo dir for eviction
        let q = archive::queue_archive(&e, &p, true).unwrap();
        ids.push((p, q.artifact_id));
    }
    for (i, n) in names.iter().enumerate() {
        let p = t.root.join("plain").join(n);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, data(270 + i as u64, 5000)).unwrap();
        let q = archive::queue_archive(&e, &p, true).unwrap();
        ids.push((p, q.artifact_id));
    }
    drain(&e);
    for (p, id) in &ids {
        if p.starts_with(t.root.join("plain")) {
            assert_eq!(state(&e, id), "evicted", "{}", p.display());
            restore(&e, id, None).unwrap();
            assert!(p.exists());
        }
    }
    for d in [t.base.clone(), t.root.clone(), std::env::current_dir().unwrap()] {
        assert!(!d.join("pwned").exists(), "no command was executed (checked {})", d.display());
    }
}

// 21 + MCP view: CLI-side changes are visible through the MCP/status API (same state).
#[test]
fn s21_same_state_across_frontends() {
    let t = T::new();
    let p = t.write("s/clip.mov", &data(180, 9000), 60);
    let e = t.engine_as("cli");
    archive::queue_archive(&e, &p, false).unwrap();
    drain(&e);
    let m = Arc::new(t.engine_as("mcp:x"));
    let v = tierstore::mcp::call_tool(&m, "find_artifacts", &serde_json::json!({"query": "clip"})).unwrap();
    assert_eq!(v["artifacts"].as_array().unwrap().len(), 1);
    let s = tierstore::status::status_json(&m).unwrap();
    assert_eq!(s["archive"]["artifacts"], 1);
}

// 22. Network failures result in safe, observable behaviour.
#[test]
fn s22_offline_backend_observable() {
    let t = T::new();
    let p = t.write("n/a.mp3", &data(190, 9000), 60);
    let e = t.engine_faults("offline");
    let q = archive::queue_archive(&e, &p, true).unwrap();
    drain(&e);
    assert!(p.exists());
    let ts = tierstore::transfer::list(&e, None, 10).unwrap();
    assert_eq!(ts[0].state, "queued");
    assert!(ts[0].error.as_deref().unwrap_or("").contains("offline"));
    assert!(ts[0].next_attempt_at > tierstore::util::now());
    let s = tierstore::status::status_json(&e).unwrap();
    assert_eq!(s["cloud"]["available"], false);
    let _ = q;
}

// 23. An unavailable provider does not break unrelated local operations.
#[test]
fn s23_unavailable_provider_local_ops_work() {
    let t = T::with(|c| {
        c.backend.kind = "rclone".into();
        c.backend.remote = Some("nonexistent-remote:folder".into());
        c.backend.rclone_bin = Some("/nonexistent/rclone".into());
    });
    t.write("u/v.mp4", &data(200, 9000), 60);
    let e = t.engine();
    tierstore::scan::scan_all(&e).unwrap();
    let plan = tierstore::plan::build(&e, true).unwrap();
    assert!(plan.risks.iter().any(|r| r.contains("unavailable") || r.contains("no cloud backend")));
    assert!(tierstore::status::status_json(&e).is_ok());
    assert!(archive::queue_archive(&e, &t.root.join("u/v.mp4"), true).is_err() || drain(&e) == 1);
    assert!(t.root.join("u/v.mp4").exists());
}

// Regenerable cleanup: quarantine, undo, purge; tracked dirs refused; active projects excluded.
#[test]
fn clean_regenerable_dirs() {
    let t = T::with(|c| c.archive.quarantine_hours = 24);
    t.write("web/package.json", b"{}", 30);
    t.write("web/package-lock.json", b"{}", 30);
    t.write("web/src/index.js", b"x", 30);
    t.write("web/node_modules/dep/index.js", &data(210, 50_000), 30);
    t.write("active/package.json", b"{}", 0);
    t.write("active/package-lock.json", b"{}", 0);
    t.write("active/node_modules/dep/index.js", &data(211, 50_000), 0);
    let e = t.engine();
    tierstore::scan::scan_all(&e).unwrap();
    let plan = tierstore::plan::build(&e, false).unwrap();
    let cleans: Vec<_> = plan.items.iter().filter(|i| i.action == "clean").collect();
    assert_eq!(cleans.len(), 1);
    assert!(cleans[0].path.ends_with("web/node_modules"));
    assert!(plan.excluded.iter().any(|x| x.path.ends_with("active/node_modules")));
    let id = archive::clean_dir(&e, &t.root.join("web/node_modules")).unwrap();
    assert!(!t.root.join("web/node_modules").exists());
    archive::undo_clean(&e, &id).unwrap();
    assert!(t.root.join("web/node_modules/dep/index.js").exists());
    let id = archive::clean_dir(&e, &t.root.join("web/node_modules")).unwrap();
    let r = archive::purge_due(&e, true, false).unwrap();
    assert_eq!(r.cleanups, 1);
    assert!(archive::undo_clean(&e, &id).is_err());
    // A directory that is not regenerable is refused.
    assert!(archive::clean_dir(&e, &t.root.join("web/src")).is_err());
}

// APFS clone dedupe keeps both paths with identical content.
#[cfg(target_os = "macos")]
#[test]
fn dedupe_with_clones() {
    let t = T::new();
    let c = data(220, 300_000);
    let a = t.write("d1/a.iso", &c, 1);
    let b = t.write("d2/b.iso", &c, 1);
    let e = t.engine();
    tierstore::scan::scan_all(&e).unwrap();
    let g = tierstore::scan::find_duplicates(&e).unwrap();
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].paths.len(), 2);
    archive::dedupe_replace(&e, &a, &b).unwrap();
    assert_eq!(std::fs::read(&a).unwrap(), c);
    assert_eq!(std::fs::read(&b).unwrap(), c);
    std::fs::write(&b, b"edit").unwrap();
    assert_eq!(std::fs::read(&a).unwrap(), c, "clones are independent");
}

// Plan contains the required dry-run information and changes nothing.
#[test]
fn plan_is_dry_run_with_estimates() {
    let t = T::new();
    let a = t.write("x/a.mp4", &data(230, 100_000), 90);
    let b = t.write("y/a-copy.mp4", &data(230, 100_000), 90);
    t.write("p/.ssh/id_ed25519", b"key", 90);
    let e = t.engine();
    tierstore::scan::scan_all(&e).unwrap();
    let p = tierstore::plan::build(&e, true).unwrap();
    assert_eq!(p.items.iter().filter(|i| i.action == "archive_evict").count(), 2);
    assert_eq!(p.summary.archive_bytes, 200_000);
    assert_eq!(p.summary.duplicate_upload_bytes_avoided, 100_000);
    assert_eq!(p.summary.transfer_bytes, 100_000);
    assert!(p.summary.est_transfer_seconds > 0.0);
    assert!(p.summary.cloud_free_bytes.is_some());
    assert!(p.items.iter().all(|i| !i.reason.is_empty()));
    assert!(a.exists() && b.exists());
    assert_eq!(tierstore::transfer::list(&e, None, 10).unwrap().len(), 0);
}

// Pressure eviction: deterministic, respects pins, stops when unsafe.
#[test]
fn pressure_eviction_respects_pins() {
    let t = T::with(|c| {
        c.automation.pressure_eviction = true;
        c.budgets.min_free_bytes = u64::MAX / 4; // impossible target: everything evictable goes, then a warning
    });
    let p1 = t.write("q/1.mp4", &data(240, 9000), 60);
    let p2 = t.write("q/2.mp4", &data(241, 9000), 50);
    let e = t.engine();
    let q1 = archive::queue_archive(&e, &p1, false).unwrap();
    let q2 = archive::queue_archive(&e, &p2, false).unwrap();
    drain(&e);
    let a2 = archive::load(&e.db(), &q2.artifact_id).unwrap();
    tierstore::restore::set_pin(&e, &a2, true).unwrap();
    let r = tierstore::policy::relieve_pressure(&e).unwrap();
    assert_eq!(r.evicted, 1);
    assert!(!r.target_met);
    assert!(r.warning.is_some());
    assert!(!p1.exists());
    assert!(p2.exists(), "pinned file kept");
    assert_eq!(state(&e, &q1.artifact_id), "evicted");
}

// Reservation bookkeeping.
#[test]
fn reservations() {
    let t = T::new();
    let e = t.engine_as("mcp:a");
    let r = tierstore::policy::reserve(&e, 1024, None, 10).unwrap();
    assert!(r.enough_now);
    assert_eq!(tierstore::policy::reserved_bytes(&e).unwrap(), 1024);
    tierstore::policy::release_reservation(&e, &r.reservation_id).unwrap();
    assert_eq!(tierstore::policy::reserved_bytes(&e).unwrap(), 0);
}

// Transfer controls: pause, resume, cancel.
#[test]
fn transfer_controls() {
    let t = T::new();
    let p = t.write("t/a.zip", &data(250, 9000), 60);
    let e = t.engine();
    let q = archive::queue_archive(&e, &p, true).unwrap();
    let tid: String = e.db().query_row("SELECT id FROM transfers WHERE artifact_id=?1", [&q.artifact_id], |r| r.get(0)).unwrap();
    tierstore::transfer::control(&e, &tid, "pause").unwrap();
    assert_eq!(drain(&e), 0);
    tierstore::transfer::control(&e, &tid, "resume").unwrap();
    tierstore::transfer::set_global_pause(&e, true).unwrap();
    assert_eq!(drain(&e), 0);
    tierstore::transfer::set_global_pause(&e, false).unwrap();
    tierstore::transfer::control(&e, &tid, "cancel").unwrap();
    assert_eq!(drain(&e), 0);
    assert_eq!(state(&e, &q.artifact_id), "cancelled");
    assert!(p.exists());
    let stop = AtomicBool::new(false);
    let _ = stop;
}

// ---- Safety audit regressions ----

// Eviction re-verifies remote *content*, so a same-size corrupted remote object blocks it.
#[test]
fn audit_evict_rejects_same_size_corrupted_remote() {
    let t = T::new();
    let p = t.write("x/model.bin", &data(301, 60_000), 60);
    let e = t.engine();
    let q = archive::queue_archive(&e, &p, false).unwrap();
    drain(&e);
    assert_eq!(state(&e, &q.artifact_id), "archived");
    let objs = t.remote_objects();
    assert_eq!(objs.len(), 1);
    std::fs::write(&objs[0], data(302, 60_000)).unwrap();
    let err = archive::evict(&e, &q.artifact_id).unwrap_err();
    assert!(format!("{err:#}").contains("remote"), "{err:#}");
    assert!(p.exists(), "local copy must stay when the remote copy is bad");
}

// A quarantined file whose bytes changed (mtime restored) is not trusted; restore comes from the remote.
#[test]
fn audit_quarantine_restore_hashes_before_placing() {
    let t = T::with(|c| c.archive.quarantine_hours = 24);
    let content = data(311, 50_000);
    let p = t.write("q/photo.raw", &content, 60);
    let e = t.engine();
    let q = archive::queue_archive(&e, &p, true).unwrap();
    drain(&e);
    assert_eq!(state(&e, &q.artifact_id), "quarantined");
    let a = archive::load(&e.db(), &q.artifact_id).unwrap();
    let qp = std::path::PathBuf::from(a.quarantine_path.unwrap());
    let mtime = std::fs::metadata(&qp).unwrap().modified().unwrap();
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new().write(true).open(&qp).unwrap();
        f.seek(SeekFrom::Start(100)).unwrap();
        f.write_all(b"TAMPERED").unwrap();
        f.set_modified(mtime).unwrap();
    }
    let o = restore(&e, &q.artifact_id, None).unwrap();
    assert_ne!(o.method, "from_quarantine");
    assert_eq!(std::fs::read(&p).unwrap(), content);
}

// Cleaning a regenerable directory refuses when a protected file is inside it.
#[test]
fn audit_clean_refuses_protected_descendant() {
    let t = T::new();
    t.write("svc/package.json", b"{}", 30);
    t.write("svc/package-lock.json", b"{}", 30);
    t.write("svc/node_modules/dep/index.js", &data(321, 10_000), 30);
    t.write("svc/node_modules/dep/.env", b"SECRET=1", 30);
    let e = t.engine();
    let err = archive::clean_dir(&e, &t.root.join("svc/node_modules")).unwrap_err();
    assert!(format!("{err:#}").contains("protected"), "{err:#}");
    assert!(t.root.join("svc/node_modules/dep/.env").exists());
}

// Recovery of an interrupted eviction does not call a different file at the path "archived".
#[test]
fn audit_recovery_evicting_with_replaced_file() {
    let t = T::new();
    let p = t.write("r/notes.db", &data(331, 40_000), 60);
    let e = t.engine();
    let q = archive::queue_archive(&e, &p, false).unwrap();
    drain(&e);
    e.db()
        .execute(
            "UPDATE artifacts SET state='evicting', quarantine_path=?1 WHERE id=?2",
            rusqlite::params![t.root.join(".tierstore/quarantine/none").to_string_lossy(), q.artifact_id],
        )
        .unwrap();
    std::fs::remove_file(&p).unwrap();
    std::fs::write(&p, data(332, 40_000)).unwrap();
    tierstore::recovery::recover(&e).unwrap();
    assert_eq!(state(&e, &q.artifact_id), "source_changed");
    assert_eq!(std::fs::read(&p).unwrap(), data(332, 40_000), "new file left untouched");
}

// Archived-but-local files appear in the plan as `evict` (no transfer) and execute re-validates.
#[test]
fn plan_offers_evict_for_archived_local_files() {
    let t = T::new();
    let p = t.write("m/clip.mov", &data(341, 80_000), 120);
    let e = t.engine();
    let q = archive::queue_archive(&e, &p, false).unwrap();
    drain(&e);
    tierstore::scan::scan_all(&e).unwrap();
    let plan = tierstore::plan::build(&e, false).unwrap();
    let it = plan.items.iter().find(|i| i.path.ends_with("m/clip.mov")).expect("plan item");
    assert_eq!(it.action, "evict");
    assert_eq!(plan.summary.transfer_bytes, 0);
    let ids = vec![it.id];
    let r = tierstore::plan::execute(&e, &plan.id, Some(&ids), &[]).unwrap();
    assert_eq!(r.evicted, 1);
    assert_eq!(state(&e, &q.artifact_id), "evicted");
    assert!(!p.exists());
}

// ---- Regressions for the final Codex audit ----

// Staging cleanup deletes only exact staging/<id> keys of our own finished transfers.
#[test]
fn final_audit_clean_staging_spares_foreign_objects() {
    let t = T::new();
    let e = t.engine();
    std::fs::create_dir_all(t.remote.join("staging")).unwrap();
    let foreign = ["notes.txt", "0123456789abcdef0123456789abcdef", "0123456789abcdef0123456789abcdef.part"];
    for f in foreign {
        std::fs::write(t.remote.join("staging").join(f), b"not ours").unwrap();
    }
    tierstore::recovery::clean_staging(&e).unwrap();
    for f in foreign {
        assert!(t.remote.join("staging").join(f).exists(), "{f} must survive");
    }
}

// A protected file that appears inside a quarantined cleanup blocks its purge.
#[test]
fn final_audit_cleanup_purge_rechecks_protected() {
    let t = T::with(|c| c.archive.quarantine_hours = 24);
    t.write("svc/package.json", b"{}", 30);
    t.write("svc/package-lock.json", b"{}", 30);
    t.write("svc/node_modules/dep/index.js", &data(351, 10_000), 30);
    let e = t.engine();
    let id = archive::clean_dir(&e, &t.root.join("svc/node_modules")).unwrap();
    let q: String = e.db().query_row("SELECT quarantine_path FROM cleanups WHERE id=?1", [&id], |r| r.get(0)).unwrap();
    let late = std::path::Path::new(&q).join("dep/id_ed25519");
    std::fs::write(&late, b"key").unwrap();
    let r = archive::purge_due(&e, true, false).unwrap();
    assert_eq!(r.cleanups, 0);
    assert!(late.exists());
}
