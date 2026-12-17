//! Phase-2 behaviour: honest reclaim accounting, restore conflicts / space / local reuse, agent
//! error codes and preflight, setup + backend selection, service plist handling, and idempotent
//! agent integration. Everything runs in temp dirs with the local backend, `tests/fake-rclone`,
//! or fake `claude` / `codex` scripts; nothing touches the user's real config or agents.

mod common;
use common::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tierstore::{agent, archive, restore, setup};

fn quarantined_env() -> T {
    T::with(|c| c.archive.quarantine_hours = 24)
}

fn archive_evicted(t: &T, rel: &str, seed: u64, size: usize) -> (PathBuf, String, Vec<u8>) {
    let c = data(seed, size);
    let p = t.write(rel, &c, 60);
    let e = t.engine();
    let q = archive::queue_archive(&e, &p, true).unwrap();
    assert_eq!(drain(&e), 1);
    (p, q.artifact_id, c)
}

fn run(t: &T, args: &[&str]) -> std::process::Output {
    t.cmd().args(args).output().unwrap()
}

fn run_json(t: &T, args: &[&str]) -> Value {
    let o = t.cmd().arg("--json").args(args).output().unwrap();
    assert!(o.status.success(), "tier {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice(&o.stdout).unwrap_or_else(|_| panic!("not json: {}", String::from_utf8_lossy(&o.stdout)))
}

// Upload alone and quarantine are never reported as reclaimed; only an explicit, verified purge is.
#[test]
fn p01_space_accounting_separates_uploaded_quarantined_reclaimed() {
    let t = quarantined_env();
    let kept = t.write("media/kept.mp4", &data(1, 200_000), 60);
    let e = t.engine();
    archive::queue_archive(&e, &kept, false).unwrap();
    drain(&e);
    let (p, id, _) = archive_evicted(&t, "media/clip.mp4", 2, 300_000);
    assert_eq!(state(&e, &id), "quarantined", "24 h grace keeps it locally");
    assert!(!p.exists());

    let s = tierstore::status::status_json(&e).unwrap()["space"].clone();
    assert_eq!(s["uploaded_still_local_bytes"], 200_000, "archived-but-kept file is uploaded, not freed");
    assert_eq!(s["quarantine"]["items"], 1);
    assert!(s["quarantine"]["alloc_bytes"].as_u64().unwrap() >= 300_000);
    assert_eq!(s["quarantine"]["purgeable_now_bytes"], 0);
    assert!(s["quarantine"]["next_purgeable_at"].as_i64().is_some());
    assert_eq!(s["reclaimed_bytes"], 0);

    // The scheduled purge respects the grace period.
    let r = archive::purge_due(&e, false, false).unwrap();
    assert_eq!(state(&e, &id), "quarantined", "{r:?}");

    let items = archive::reclaim_candidates(&e).unwrap();
    assert_eq!(items.len(), 1);
    assert!(!items[0].purgeable_now);
    assert!(items[0].purgeable_at > items[0].quarantined_at);
    let qpath = PathBuf::from(&items[0].quarantine_path);
    assert!(qpath.exists());

    let rep = archive::reclaim_now(&e, Some(std::slice::from_ref(&id))).unwrap();
    assert_eq!(rep.purged.len(), 1, "{rep:?}");
    assert!(rep.kept.is_empty());
    assert!(rep.estimated_freed_bytes >= 300_000);
    assert!(rep.avail_before.is_some() && rep.avail_after.is_some());
    assert_eq!(state(&e, &id), "evicted");
    assert!(!qpath.exists());
    let s = tierstore::status::status_json(&e).unwrap()["space"].clone();
    assert_eq!(s["quarantine"]["items"], 0);
    assert!(s["reclaimed_bytes"].as_u64().unwrap() >= 300_000);
    // Still restorable from the cloud copy.
    restore(&e, &id, None).unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), data(2, 300_000));
}

// Purge deletes only at the exact quarantine location; a tampered DB path is refused.
#[test]
fn p02b_purge_refuses_unexpected_quarantine_path() {
    let t = quarantined_env();
    let (_p, id, _) = archive_evicted(&t, "data/q.bin", 30, 50_000);
    let e = t.engine();
    let real_q: String = e.db().query_row("SELECT quarantine_path FROM artifacts WHERE id=?1", [&id], |r| r.get(0)).unwrap();
    // Same content planted elsewhere under another `.tierstore` dir, then the DB is pointed at it.
    let decoy = t.root.join("other/.tierstore/x");
    std::fs::create_dir_all(decoy.parent().unwrap()).unwrap();
    std::fs::copy(&real_q, &decoy).unwrap();
    e.db().execute("UPDATE artifacts SET quarantine_path=?1 WHERE id=?2", [decoy.to_str().unwrap(), &id]).unwrap();
    let rep = archive::reclaim_now(&e, Some(std::slice::from_ref(&id))).unwrap();
    assert!(rep.purged.is_empty() && rep.kept.len() == 1, "{rep:?}");
    assert!(decoy.exists() && Path::new(&real_q).exists());
    // A symlinked quarantine directory is refused too.
    e.db().execute("UPDATE artifacts SET quarantine_path=?1 WHERE id=?2", [&real_q, &id]).unwrap();
    let qdir = Path::new(&real_q).parent().unwrap().to_path_buf();
    let moved = t.base.join("moved-q");
    std::fs::rename(&qdir, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &qdir).unwrap();
    let rep = archive::reclaim_now(&e, Some(std::slice::from_ref(&id))).unwrap();
    assert!(rep.purged.is_empty(), "{rep:?}");
    assert!(moved.join(&id).exists());
}

// Purge re-verifies the cloud copy; if it is gone the bytes stay in quarantine.
#[test]
fn p02_purge_keeps_quarantine_when_remote_copy_missing() {
    let t = quarantined_env();
    let (p, id, c) = archive_evicted(&t, "data/set.bin", 3, 100_000);
    for o in t.remote_objects() {
        std::fs::remove_file(o).unwrap();
    }
    let e = t.engine();
    let rep = archive::reclaim_now(&e, Some(std::slice::from_ref(&id))).unwrap();
    assert!(rep.purged.is_empty());
    assert_eq!(rep.kept.len(), 1, "{rep:?}");
    assert_eq!(state(&e, &id), "quarantined");
    let items = archive::reclaim_candidates(&e).unwrap();
    assert_eq!(std::fs::read(&items[0].quarantine_path).unwrap(), c, "local bytes untouched");
    // The quarantine fast path still restores it.
    let o = restore(&e, &id, None).unwrap();
    assert_eq!(o.method, "from_quarantine");
    assert_eq!(std::fs::read(&p).unwrap(), c);
}

#[test]
fn p03_reclaim_rejects_ids_not_in_quarantine() {
    let t = quarantined_env();
    let p = t.write("a/keep.bin", &data(4, 50_000), 60);
    let e = t.engine();
    let q = archive::queue_archive(&e, &p, false).unwrap();
    drain(&e);
    assert!(archive::reclaim_now(&e, Some(std::slice::from_ref(&q.artifact_id))).is_err(), "archived-but-local is not reclaimable");
    assert!(archive::reclaim_now(&e, Some(&["nope".to_string()])).is_err());
    assert!(p.exists());
}

// CLI: `reclaim` without --yes is a preview only.
#[test]
fn p04_cli_reclaim_preview_then_yes() {
    let t = quarantined_env();
    let (_p, id, _) = archive_evicted(&t, "m/x.mov", 5, 120_000);
    let o = run(&t, &["reclaim"]);
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(out.contains("not a backup"), "{out}");
    assert_eq!(state(&t.engine(), &id), "quarantined", "preview must not purge");
    let o = run(&t, &["reclaim", "--yes"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(state(&t.engine(), &id), "evicted");
}

#[test]
fn p05_keep_both_path_names() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("weights.bin");
    assert_eq!(restore::keep_both_path(&p), d.path().join("weights (restored).bin"));
    std::fs::write(d.path().join("weights (restored).bin"), b"x").unwrap();
    assert_eq!(restore::keep_both_path(&p), d.path().join("weights (restored 2).bin"));
    assert_eq!(restore::keep_both_path(&d.path().join("Makefile")), d.path().join("Makefile (restored)"));
}

// A different file at the destination is a conflict (never overwritten); --keep-both restores beside it.
#[test]
fn p06_restore_conflict_and_keep_both_cli() {
    let t = T::new();
    let (p, id, c) = archive_evicted(&t, "docs/r.pdf", 6, 80_000);
    std::fs::write(&p, b"user's new file").unwrap();
    let e = t.engine();
    let err = restore(&e, &id, None).unwrap_err();
    assert_eq!(agent::error_info(&err)["code"], "conflict");
    let o = run(&t, &["restore", p.to_str().unwrap()]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("--keep-both"));
    let o = run(&t, &["restore", "--keep-both", p.to_str().unwrap()]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(std::fs::read(&p).unwrap(), b"user's new file");
    assert_eq!(std::fs::read(t.root.join("docs/r (restored).pdf")).unwrap(), c);
}

// Restore refuses (typed insufficient_space) before downloading into a nearly full volume.
#[test]
fn p07_restore_insufficient_space_is_typed() {
    let t = T::new();
    let (p, id, c) = archive_evicted(&t, "big/w.safetensors", 7, 60_000);
    let e = t.engine();
    assert_eq!(state(&e, &id), "evicted");
    tierstore::db::kv_set(&e.db(), "fault_avail", "1000").unwrap();
    let o = t.cmd().args(["restore", p.to_str().unwrap()]).env("TIERSTORE_ALLOW_FAULTS", "1").output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("insufficient local space"), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!p.exists());
    assert_eq!(state(&e, &id), "evicted");
    // The hook is inert unless explicitly allowed.
    let o = run(&t, &["restore", p.to_str().unwrap()]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(std::fs::read(&p).unwrap(), c);
    let err = anyhow::Error::new(restore::NoSpace { needed: 10, avail: 1 });
    assert_eq!(agent::error_info(&err)["code"], "insufficient_space");
}

// A verified local copy with the same content is reused instead of downloading; a sibling that
// changed since it was archived is not trusted.
#[test]
fn p08_restore_reuses_verified_local_copy() {
    let t = T::new();
    let pair = |n: u64, da: &str, db: &str| {
        let c = data(n, 150_000);
        let a = t.write(da, &c, 60);
        let b = t.write(db, &c, 60);
        let e = t.engine();
        let qa = archive::queue_archive(&e, &a, true).unwrap();
        archive::queue_archive(&e, &b, false).unwrap();
        drain(&e);
        assert!(!a.exists() && b.exists());
        (a, b, qa.artifact_id, c)
    };
    let (a1, _b1, id1, c1) = pair(8, "x/a.bin", "y/b.bin");
    let (a2, b2, id2, _c2) = pair(9, "x/a2.bin", "y/b2.bin");
    for o in t.remote_objects() {
        std::fs::remove_file(o).unwrap();
    }
    let e = t.engine();
    let o = restore(&e, &id1, None).unwrap();
    assert_eq!(o.method, "local_copy");
    assert_eq!(std::fs::read(&a1).unwrap(), c1);
    std::fs::write(&b2, data(99, 150_000)).unwrap();
    assert!(restore(&e, &id2, None).is_err(), "changed sibling must not be used (and the cloud copy is gone)");
    assert!(!a2.exists());
}

// Agent error codes are stable and actionable.
#[test]
fn p09_mcp_error_codes() {
    let t = T::new();
    let e = Arc::new(t.engine_as("mcp"));
    let code = |name: &str, args: Value| -> String {
        let err = tierstore::mcp::call_tool(&e, name, &args).unwrap_err();
        let i = agent::error_info(&err);
        assert!(i["next_action"].as_str().map(|s| !s.is_empty()).unwrap_or(false));
        i["code"].as_str().unwrap().to_string()
    };
    assert_eq!(code("archive_file", json!({"path": t.root.join("x").to_str().unwrap()})), "permission_denied");
    assert_eq!(code("project_preflight", json!({"path": t.outside.to_str().unwrap()})), "outside_roots");
    assert_eq!(code("retrieve_file", json!({"path": t.root.join("nope.bin").to_str().unwrap()})), "not_found");
    assert_eq!(code("project_preflight", json!({"path": 5})), "invalid_arguments");
    let err = setup::set_rclone_backend(&mut t.engine(), "bad remote", false).unwrap_err();
    assert_ne!(agent::error_info(&err)["code"], "backend_in_use");
}

// project_preflight: lists what is not on disk, checks fit, restores with a lease, reserves space,
// and leases are released by path.
#[test]
fn p10_project_preflight_restore_and_release() {
    let t = T::new();
    t.write("proj/Cargo.toml", b"[package]\nname='p'", 1);
    let (w, _, c) = archive_evicted(&t, "proj/data/w.bin", 10, 90_000);
    let e = Arc::new(t.engine_as("mcp"));
    let dir = t.root.join("proj");
    let r = tierstore::mcp::call_tool(&e, "project_preflight", &json!({"path": dir.to_str().unwrap()})).unwrap();
    let s = r.to_string();
    assert!(s.contains("w.bin"), "{s}");
    assert!(!w.exists(), "dry preflight restores nothing");
    let r = tierstore::mcp::call_tool(&e, "project_preflight", &json!({"path": dir.to_str().unwrap(), "restore": true, "reserve_bytes": 1024})).unwrap();
    assert_eq!(std::fs::read(&w).unwrap(), c, "{r}");
    let leases: i64 = e.db().query_row("SELECT COUNT(*) FROM leases", [], |x| x.get(0)).unwrap();
    assert!(leases >= 1);
    let p = agent::preflight(&t.engine(), &dir, false, 0, 0, false).unwrap();
    assert!(p.needs_restore.is_empty(), "everything is on disk now");
    assert!(p.fits);
    // Another holder's lease survives an agent's path release; the agent's own leases go.
    restore::acquire_lease(&t.engine_as("cli"), &w.to_string_lossy(), None, 60).unwrap();
    let r = tierstore::mcp::call_tool(&e, "release_lease", &json!({"path": dir.to_str().unwrap()})).unwrap();
    assert!(r["released"].as_u64().unwrap() >= 1, "{r}");
    let holders: Vec<String> = {
        let db = e.db();
        let mut st = db.prepare("SELECT holder FROM leases").unwrap();
        let v = st.query_map([], |x| x.get(0)).unwrap().map(|x| x.unwrap()).collect();
        v
    };
    assert_eq!(holders, vec!["cli".to_string()]);
    let n = restore::release_leases_under(&t.engine(), &dir, false).unwrap();
    assert_eq!(n, 1);
    let leases: i64 = e.db().query_row("SELECT COUNT(*) FROM leases", [], |x| x.get(0)).unwrap();
    assert_eq!(leases, 0);
    // outside the roots is refused
    assert!(agent::preflight(&t.engine(), &t.outside, false, 0, 0, false).is_err());
}

// `restore-dir` and `preflight` accept a project name from `tier projects`.
#[test]
fn p11_restore_by_project_name() {
    let t = T::new();
    t.write("myproj/package.json", b"{}", 1);
    let (w, _, c) = archive_evicted(&t, "myproj/assets/big.psd", 11, 70_000);
    run_json(&t, &["scan"]);
    let pf = run_json(&t, &["preflight", "myproj"]);
    assert!(pf.to_string().contains("big.psd"), "{pf}");
    let o = run(&t, &["restore-dir", "myproj"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(std::fs::read(&w).unwrap(), c);
    assert!(!run(&t, &["restore-dir", "no-such-project"]).status.success());
}

fn fake_rclone_env(folder: &str) -> T {
    let root = std::env::temp_dir().join(format!("tierstore-p2-fake-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    std::env::set_var("FAKE_RCLONE_ROOT", std::fs::canonicalize(&root).unwrap());
    let bin = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake-rclone");
    let folder = folder.to_string();
    T::with(move |c| {
        c.backend.kind = "rclone".into();
        c.backend.rcd = false; // tests/fake-rclone implements the CLI subset, not `rclone rcd`
        c.backend.remote = Some(format!("fake:{folder}"));
        c.backend.rclone_bin = Some(bin.to_string_lossy().into());
        c.backend.path = None;
    })
}

// Setup report and backend selection: names only, no silent replacement.
#[test]
fn p12_setup_report_and_backend_selection() {
    let t = fake_rclone_env("p12");
    let e = t.engine();
    let r = setup::report(&e, false);
    let item = |id: &str| r["items"].as_array().unwrap().iter().find(|i| i["id"] == id).cloned().unwrap_or_else(|| panic!("{id}: {r}"));
    assert_eq!(item("rclone")["ok"], true, "{r}");
    assert!(item("rclone")["detail"].as_str().unwrap().contains("fake"));
    assert_eq!(item("backend")["ok"], true);
    assert_eq!(item("roots")["ok"], true);
    assert!(r["next_action"].is_string());

    let mut e = t.engine();
    assert!(setup::set_rclone_backend(&mut e, "fake:p12", false).unwrap().contains("unchanged"));
    assert!(setup::set_rclone_backend(&mut e, "nosuch:x", false).is_err(), "unknown remote name");
    assert!(setup::set_rclone_backend(&mut e, "fake", false).is_err(), "needs name:folder");
    let err = setup::set_rclone_backend(&mut e, "fake:other", false).unwrap_err();
    assert_eq!(agent::error_info(&err)["code"], "backend_in_use");
    assert_eq!(t.engine().cfg.backend.remote.as_deref(), Some("fake:p12"), "unchanged after refusal");
    setup::set_rclone_backend(&mut e, "fake:other", true).unwrap();
    assert_eq!(t.engine().cfg.backend.remote.as_deref(), Some("fake:other"));

    // From the local-backend default, the CLI refuses too.
    let t2 = T::new();
    let o = run(&t2, &["setup", "--remote", "x:y"]);
    assert!(!o.status.success());
    assert_eq!(t2.engine().cfg.backend.kind, "local");
}

#[test]
fn p13_service_plist_and_program_choice() {
    let home = tempfile::tempdir().unwrap();
    let prog = Path::new("/Users/x/.local/bin/tier");
    let pl = tierstore::service::render_plist(prog, Path::new("/tmp/l.log"), Some("/tmp/th & <x>"));
    assert_eq!(tierstore::service::plist_program(&pl).as_deref(), Some("/Users/x/.local/bin/tier"));
    assert!(pl.contains("&amp;") && pl.contains("&lt;x&gt;"), "XML-escaped: {pl}");
    assert!(tierstore::service::is_build_dir(Path::new("/r/target/debug/tier")));
    assert!(!tierstore::service::is_build_dir(prog));
    // Test binaries live under target/: refuse to point launchd at a build dir...
    assert!(tierstore::service::choose_program(home.path(), None).is_err());
    // ...prefer the stable install once it exists...
    let stable = tierstore::service::stable_install_path(home.path());
    std::fs::create_dir_all(stable.parent().unwrap()).unwrap();
    std::fs::write(&stable, b"#!/bin/sh\n").unwrap();
    assert_eq!(tierstore::service::choose_program(home.path(), None).unwrap(), stable);
    // ...and honour an explicit path.
    let explicit = home.path().join("custom-tier");
    std::fs::write(&explicit, b"#!/bin/sh\n").unwrap();
    assert_eq!(tierstore::service::choose_program(home.path(), Some(&explicit)).unwrap(), std::fs::canonicalize(&explicit).unwrap());
    assert!(tierstore::service::choose_program(home.path(), Some(Path::new("/nonexistent/tier"))).is_err());
}

// `tier integrate` inspects first, changes only with --apply, and is idempotent.
#[test]
fn p14_integrate_is_idempotent_and_dry_by_default() {
    // Full coverage lives in tests/onboard.rs; this keeps the phase-2 guarantees.
    let t = T::new();
    let home = t.base.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let claude_json = home.join(".claude.json");
    std::fs::write(&claude_json, r#"{"mcpServers": {"other": {"command": "x"}, "tierstore": {"command": "/old/tier", "args": ["mcp"]}}}"#).unwrap();
    let integ = |apply: bool| -> Value {
        let mut c = t.cmd();
        c.env("HOME", &home).env_remove("CODEX_HOME").args(["--json", "integrate", "claude-code"]);
        if apply {
            c.arg("--apply");
        }
        let o = c.output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let v: Value = serde_json::from_slice(&o.stdout).unwrap();
        v[0].clone()
    };
    let before = std::fs::read_to_string(&claude_json).unwrap();
    let r = integ(false);
    assert_eq!(r["applied"], false);
    assert_eq!(r["changes"][0]["action"], "update", "{r}");
    assert_eq!(std::fs::read_to_string(&claude_json).unwrap(), before, "dry run writes nothing");
    assert_eq!(integ(true)["applied"], true);
    let r = integ(true);
    assert!(r["changes"].as_array().unwrap().iter().all(|c| c["action"] == "unchanged"), "second --apply is a no-op: {r}");
    let cj: Value = serde_json::from_str(&std::fs::read_to_string(&claude_json).unwrap()).unwrap();
    assert_eq!(cj["mcpServers"]["other"]["command"], "x", "unrelated entries preserved");
    assert_eq!(cj["mcpServers"]["tierstore"]["command"], env!("CARGO_BIN_EXE_tier"), "stale command replaced in place");
}

// The session-start hook never fails and gives agents a disk brief.
#[test]
fn p15_session_hook_brief() {
    let t = T::new();
    let o = run(&t, &["hook", "session-start"]);
    assert!(o.status.success());
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    let ctx = v["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
    assert!(ctx.contains("ensure_local"), "{ctx}");
    // A broken data dir still yields valid (empty-ish) output, never an error exit.
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_tier")).args(["hook", "session-start"]).env("TIERSTORE_HOME", "/nonexistent/x").output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

// `tier ui` explains when no daemon runs; `--start` starts one and returns a working URL.
#[test]
fn p16_ui_start() {
    let t = T::new();
    let o = run(&t, &["ui"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("--start"));
    let o = run(&t, &["ui", "--start"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let url = String::from_utf8_lossy(&o.stdout).trim().to_string();
    assert!(url.starts_with("http://127.0.0.1:") && url.contains("#token="), "{url}");
    let info: Value = serde_json::from_slice(&std::fs::read(t.data.join("daemon.json")).unwrap()).unwrap();
    let pid = info["pid"].as_i64().unwrap() as i32;
    assert_eq!(info["version"], tierstore::VERSION);
    // A second call reuses the running daemon.
    let o2 = run(&t, &["ui", "--start"]);
    assert_eq!(String::from_utf8_lossy(&o2.stdout).trim(), url);
    unsafe { libc::kill(pid, libc::SIGTERM) };
    for _ in 0..50 {
        if unsafe { libc::kill(pid, 0) } != 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn fake_fail(folder: &str, mode: Option<&str>) {
    let f = PathBuf::from(std::env::var("FAKE_RCLONE_ROOT").unwrap()).join(format!("fail-{folder}"));
    match mode {
        Some(m) => std::fs::write(f, m).unwrap(),
        None => {
            let _ = std::fs::remove_file(f);
        }
    }
}

// A requested live check that fails must make readiness false; the report separates configured,
// last-known (cached) and freshly verified state, and never shows token values.
#[test]
fn p17_setup_readiness_requires_fresh_check() {
    let t = fake_rclone_env("p17");
    let e = t.engine();
    let blocking = |r: &Value| r["blocking"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect::<Vec<_>>();

    // success
    let r = setup::report(&e, true);
    assert_eq!(r["backend"]["configured"], true, "{r}");
    assert_eq!(r["backend"]["verification"], "requested");
    assert_eq!(r["backend"]["verified"]["ok"], true, "{r}");
    assert!(!blocking(&r).contains(&"connectivity".to_string()), "{r}");
    // Only environment items (no installed binary/service inside tests) may block.
    assert!(blocking(&r).iter().all(|b| b == "install" || b == "service"), "{r}");

    // offline (DNS failure): not ready, classified as network, last-known still reports the earlier success
    fake_fail("p17", Some("offline"));
    let r = setup::report(&e, true);
    assert_eq!(r["ready"], false);
    assert_eq!(r["readiness"], "not_ready");
    assert!(blocking(&r).contains(&"connectivity".to_string()), "{r}");
    assert_eq!(r["backend"]["verified"]["ok"], false);
    assert_eq!(r["backend"]["verified"]["category"], "network", "{r}");
    assert_eq!(r["backend"]["last_known"]["connectivity"]["ok"], true, "last-known is the previous run's result: {r}");

    // auth failure: classified as auth, secrets redacted everywhere in the report
    fake_fail("p17", Some("auth"));
    let r = setup::report(&e, true);
    assert_eq!(r["ready"], false);
    assert_eq!(r["backend"]["verified"]["category"], "auth", "{r}");
    let s = r.to_string();
    assert!(!s.contains("FAKESECRET") && !s.contains("FAKEREFRESH"), "token leaked: {s}");
    assert_eq!(r["backend"]["last_known"]["connectivity"]["category"], "network");

    // skipped check: readiness never claims verification; last-known shows the failed auth check
    let r = setup::report(&e, false);
    assert_eq!(r["backend"]["verification"], "skipped");
    assert!(r["backend"]["verified"].is_null());
    assert_ne!(r["readiness"], "ready_verified");
    assert_eq!(r["backend"]["last_known"]["connectivity"]["ok"], false);
    fake_fail("p17", None);

    // missing remote: backend item and the fresh check both fail, classified as missing_remote
    let t2 = T::with(|c| {
        c.backend.kind = "rclone".into();
        c.backend.rcd = false; // tests/fake-rclone implements the CLI subset, not `rclone rcd`
        c.backend.remote = Some("nosuch:p17".into());
        c.backend.rclone_bin = Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake-rclone").to_string_lossy().into());
        c.backend.path = None;
    });
    let r = setup::report(&t2.engine(), true);
    assert_eq!(r["ready"], false);
    let b = blocking(&r);
    assert!(b.contains(&"backend".to_string()) && b.contains(&"connectivity".to_string()), "{r}");
    assert_eq!(r["backend"]["verified"]["category"], "missing_remote", "{r}");

    // CLI JSON agrees (this is the reported bug: ready=true with a failed live check)
    fake_fail("p17", Some("offline"));
    let j = run_json(&t, &["setup"]);
    assert_eq!(j["ready"], false, "{j}");
    assert_eq!(j["backend"]["verified"]["category"], "network");
    let j = run_json(&t, &["setup", "--offline"]);
    assert_eq!(j["backend"]["verification"], "skipped");
    fake_fail("p17", None);
}

#[test]
fn p17b_redact_tokens() {
    let m = r#"oauth2: {"access_token":"ya29.abc","token_type":"Bearer","refresh_token":"1//xyz"} client_secret=shh&x=1 token: tok123"#;
    let r = setup::redact(m);
    for bad in ["ya29.abc", "1//xyz", "shh", "tok123"] {
        assert!(!r.contains(bad), "{bad} in {r}");
    }
    assert!(r.contains("token_type"), "non-secret keys kept: {r}");
    assert_eq!(setup::diagnose("Get \"https://www.googleapis.com/\": not in this command's allowed_domains").0, "network");
}

// Interrupted rclone upload/download (fault-injected fake rclone): the original is never touched,
// nothing unverified is promoted, no partial file appears at the final path, and a retry succeeds.
#[test]
fn p18_rclone_interrupted_upload_and_download() {
    let t = fake_rclone_env("p18");
    let c = data(180, 600_000);
    let p = t.write("big/blob.bin", &c, 60);
    let e = t.engine();

    fake_fail("p18", Some("partial_upload"));
    let q = archive::queue_archive(&e, &p, true).unwrap();
    drain(&e);
    assert_eq!(std::fs::read(&p).unwrap(), c, "original untouched after interrupted upload");
    assert_ne!(common::state(&e, &q.artifact_id), "evicted");
    let objects = PathBuf::from(std::env::var("FAKE_RCLONE_ROOT").unwrap()).join("data/p18/objects");
    assert!(!objects.exists() || walk_count(&objects) == 0, "no unverified object promoted");

    fake_fail("p18", None);
    e.db().execute("UPDATE transfers SET next_attempt_at=0", []).unwrap();
    drain(&e);
    assert_eq!(common::state(&e, &q.artifact_id), "evicted");
    assert!(!p.exists());

    fake_fail("p18", Some("partial_download"));
    assert!(common::restore(&e, &q.artifact_id, None).is_err());
    assert!(!p.exists(), "no partial file at final path");
    let leftovers: Vec<_> = std::fs::read_dir(p.parent().unwrap()).unwrap().flatten().collect();
    assert!(leftovers.is_empty(), "temp files cleaned: {leftovers:?}");
    assert_eq!(common::state(&e, &q.artifact_id), "evicted");

    fake_fail("p18", None);
    common::restore(&e, &q.artifact_id, None).unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), c, "byte-identical after retry");
}

fn walk_count(d: &Path) -> usize {
    std::fs::read_dir(d).map(|it| it.flatten().map(|x| if x.path().is_dir() { walk_count(&x.path()) } else { 1 }).sum()).unwrap_or(0)
}

// Managed roots survive loss of the database (local roots.json backup, re-validated), so a rebuild
// from manifests can restore immediately; the rebuild reports paths outside every root.
#[test]
fn p19_roots_survive_db_loss_and_rebuild() {
    let t = quarantined_env();
    let (p, id, c) = archive_evicted(&t, "keep/x.bin", 190, 200_000);
    let e = t.engine();
    archive::purge_due(&e, true, false).unwrap();
    assert!(!p.exists());
    assert!(t.data.join("roots.json").exists());
    drop(e);
    for f in ["state.db", "state.db-wal", "state.db-shm"] {
        let _ = std::fs::remove_file(t.data.join(f));
    }
    let e = t.engine();
    assert_eq!(e.guard.roots().len(), 1, "root re-imported from roots.json");
    let r = tierstore::recovery::rebuild_from_remote(&e).unwrap();
    assert_eq!(r.imported, 1);
    assert_eq!(r.outside_roots, 0);
    restore(&e, &id, None).unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), c);

    // Without the backup, the rebuild says which paths need their root re-added.
    drop(e);
    for f in ["state.db", "state.db-wal", "state.db-shm", "roots.json"] {
        let _ = std::fs::remove_file(t.data.join(f));
    }
    let e = t.engine();
    assert!(e.guard.roots().is_empty());
    let r = tierstore::recovery::rebuild_from_remote(&e).unwrap();
    assert_eq!(r.outside_roots, 1);
    assert!(r.note.unwrap().contains("tier roots add"));
}

// An agent releasing leases by a non-canonical spelling of the path (/var vs /private/var) works.
#[test]
fn p20_release_lease_by_symlinked_path() {
    let t = T::new();
    let p = t.write("proj/a.bin", &data(200, 1000), 1);
    let e = Arc::new(t.engine_as("mcp:test"));
    tierstore::mcp::call_tool(&e, "acquire_lease", &json!({"path": p.to_str().unwrap(), "minutes": 5})).unwrap();
    let dir = p.parent().unwrap().to_string_lossy().to_string();
    let alias = dir.strip_prefix("/private").map(String::from).unwrap_or(dir.clone());
    let r = tierstore::mcp::call_tool(&e, "release_lease", &json!({"path": alias})).unwrap();
    assert_eq!(r["released"], 1, "{r} (alias {alias})");
}

// 2026-07-28 clients (Codex/rmcp) require caching hints on server/discover and tools/list;
// without them the handshake is rejected.
#[test]
fn p21_mcp_modern_results_carry_cache_hints() {
    let meta = json!({"io.modelcontextprotocol/protocolVersion": tierstore::mcp::MODERN, "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "1"}});
    for method in ["server/discover", "tools/list"] {
        let r = tierstore::mcp::handle_message(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": {"_meta": meta}})).unwrap();
        let res = &r["result"];
        assert_eq!(res["resultType"], "complete", "{method}: {r}");
        assert!(res["ttlMs"].as_u64().is_some(), "{method} ttlMs: {r}");
        assert!(matches!(res["cacheScope"].as_str(), Some("public" | "private")), "{method} cacheScope: {r}");
    }
    let d = tierstore::mcp::handle_message(&json!({"jsonrpc": "2.0", "id": 2, "method": "server/discover", "params": {"_meta": meta}})).unwrap();
    assert!(d["result"]["supportedVersions"].as_array().unwrap().iter().any(|v| v == tierstore::mcp::MODERN));
    assert!(d["result"]["capabilities"].is_object());
}

// Under launchd/GUI apps PATH lacks ~/.local/bin; the stable install path still counts.
#[test]
fn p22_install_item_uses_stable_path_without_path_env() {
    let t = T::new();
    let o = t.cmd().env("PATH", "/usr/bin:/bin").args(["--json", "setup", "--offline"]).output().unwrap();
    let r: Value = serde_json::from_slice(&o.stdout).unwrap();
    let it = r["items"].as_array().unwrap().iter().find(|i| i["id"] == "install").unwrap().clone();
    // In the test environment HOME is the real one; the item must not claim "not found" when the
    // stable binary exists, and must say why it is not on PATH.
    let stable = tierstore::service::stable_install_path(&tierstore::service::home().unwrap());
    if stable.is_file() {
        assert!(it["detail"].as_str().unwrap().contains("not on this process's PATH"), "{it}");
    } else {
        assert_eq!(it["ok"], false);
    }
}
