//! Crash matrix: a real process crash (`_exit`, see src/failpoint.rs) at every durable step of
//! archive, evict, purge, restore and clean, then recovery in a fresh process.
//!
//! Invariant checked after every crash + recovery, for every synthetic file:
//!   *if its bytes are gone from their path, they are in quarantine with a registry row, or a
//!   verified remote copy exists and the registry restores it (checked by actually restoring).*
//! Then the user-level command is re-run, recovery runs again, every file that is not on disk is
//! restored to its original path, and every byte is compared with the original.
//!
//! Run: `cargo test crash_matrix` (prints the matrix table).

mod common;
use common::*;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use tierstore::failpoint::{ALL, CRASH_EXIT};

/// A synthetic file the invariant is checked for.
#[derive(Clone)]
struct F {
    path: PathBuf,
    content: Vec<u8>,
}

/// A regenerable directory (no remote copy by design: it must be at its path or in quarantine).
#[derive(Clone)]
struct D {
    path: PathBuf,
}

struct Ctx {
    files: Vec<F>,
    dirs: Vec<D>,
    /// The command whose crash is being tested (args to `tier`).
    op: Vec<String>,
    /// Commands that finish the user's intent after recovery (re-run of the operation).
    finish: Vec<Vec<String>>,
}

struct Scenario {
    name: &'static str,
    quarantine_hours: u64,
    /// Pack small files into bundles (archive.bundle_small_files).
    bundle: bool,
    prepare: fn(&T) -> Ctx,
}

fn s(x: &Path) -> String {
    x.to_string_lossy().into_owned()
}

fn file(t: &T, rel: &str, seed: u64, len: usize) -> F {
    let content = data(seed, len);
    let path = t.write(rel, &content, 90);
    F { path, content }
}

/// Archive (and drain) in-process: the starting state of later scenarios.
fn archive_now(t: &T, f: &F) -> String {
    let e = t.engine();
    let o = tierstore::archive::queue_archive(&e, &f.path, false).unwrap();
    drain(&e);
    assert_eq!(state(&e, &o.artifact_id), "archived");
    o.artifact_id
}

fn evict_now(t: &T, aid: &str) {
    let e = t.engine();
    tierstore::archive::evict(&e, aid).unwrap();
}

/// Queue several small files and drain once, so they are packed into one bundle.
fn archive_bundle_now(t: &T, fs: &[F], evict: bool) -> Vec<String> {
    let e = t.engine();
    let ids: Vec<String> = fs.iter().map(|f| tierstore::archive::queue_archive(&e, &f.path, evict).unwrap().artifact_id).collect();
    drain(&e);
    for id in &ids {
        let a = tierstore::archive::load(&e.db(), id).unwrap();
        assert!(a.bundle_id.is_some(), "expected a bundle member");
    }
    ids
}

fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "archive_bundle_evict_purge",
            quarantine_hours: 0,
            bundle: true,
            prepare: |t| {
                let fs = vec![file(t, "g/a.txt", 21, 9_000), file(t, "g/b.txt", 22, 15_000), file(t, "g/c.txt", 23, 4_000)];
                let mut op = vec!["archive".to_string()];
                op.extend(fs.iter().map(|f| s(&f.path)));
                op.extend(["--evict".to_string(), "--wait".to_string()]);
                let mut finish = vec![];
                for f in &fs {
                    finish.push(vec!["archive".into(), s(&f.path), "--evict".into(), "--wait".into()]);
                    finish.push(vec!["evict".into(), s(&f.path), "--yes".into()]);
                }
                Ctx { op, finish, files: fs, dirs: vec![] }
            },
        },
        Scenario {
            name: "restore_bundle_member",
            quarantine_hours: 0,
            bundle: true,
            prepare: |t| {
                let fs = vec![file(t, "h/a.txt", 24, 7_000), file(t, "h/b.txt", 25, 12_000), file(t, "h/c.txt", 26, 3_000)];
                archive_bundle_now(t, &fs, true);
                Ctx { op: vec!["restore".into(), s(&fs[1].path)], finish: vec![], files: fs, dirs: vec![] }
            },
        },
        Scenario {
            name: "archive",
            quarantine_hours: 24,
            bundle: false,
            prepare: |t| {
                let a = file(t, "a/model.bin", 1, 300_000);
                let b = file(t, "a/data.bin", 2, 70_000);
                Ctx {
                    op: vec!["archive".into(), s(&a.path), s(&b.path), "--wait".into()],
                    finish: vec![vec!["archive".into(), s(&a.path), s(&b.path), "--wait".into()]],
                    files: vec![a, b],
                    dirs: vec![],
                }
            },
        },
        Scenario {
            name: "archive_evict_purge",
            quarantine_hours: 0,
            bundle: false,
            prepare: |t| {
                let a = file(t, "b/checkpoint.bin", 3, 250_000);
                Ctx {
                    op: vec!["archive".into(), s(&a.path), "--evict".into(), "--wait".into()],
                    finish: vec![vec!["archive".into(), s(&a.path), "--evict".into(), "--wait".into()], vec!["evict".into(), s(&a.path), "--yes".into()]],
                    files: vec![a],
                    dirs: vec![],
                }
            },
        },
        Scenario {
            name: "evict_to_quarantine",
            quarantine_hours: 24,
            bundle: false,
            prepare: |t| {
                let a = file(t, "c/video.mov", 4, 200_000);
                archive_now(t, &a);
                Ctx { op: vec!["evict".into(), s(&a.path), "--yes".into()], finish: vec![], files: vec![a], dirs: vec![] }
            },
        },
        Scenario {
            name: "purge",
            quarantine_hours: 24,
            bundle: false,
            prepare: |t| {
                let a = file(t, "d/old.iso", 5, 180_000);
                let id = archive_now(t, &a);
                evict_now(t, &id);
                Ctx {
                    op: vec!["purge".into(), "--now".into(), "--yes".into()],
                    finish: vec![vec!["purge".into(), "--now".into(), "--yes".into()]],
                    files: vec![a],
                    dirs: vec![],
                }
            },
        },
        Scenario {
            name: "restore_download",
            quarantine_hours: 0,
            bundle: false,
            prepare: |t| {
                let a = file(t, "e/weights.bin", 6, 220_000);
                let id = archive_now(t, &a);
                evict_now(t, &id); // quarantine_hours = 0: purged, cloud only
                Ctx { op: vec!["restore".into(), s(&a.path)], finish: vec![], files: vec![a], dirs: vec![] }
            },
        },
        Scenario {
            name: "restore_from_quarantine",
            quarantine_hours: 24,
            bundle: false,
            prepare: |t| {
                let a = file(t, "f/notes.pdf", 7, 90_000);
                let id = archive_now(t, &a);
                evict_now(t, &id);
                Ctx { op: vec!["restore".into(), s(&a.path)], finish: vec![], files: vec![a], dirs: vec![] }
            },
        },
        Scenario {
            name: "restore_local_copy",
            quarantine_hours: 0,
            bundle: false,
            prepare: |t| {
                let a = file(t, "g/one.bin", 8, 120_000);
                let b = F { path: t.write("g/two.bin", &a.content, 90), content: a.content.clone() };
                let ida = archive_now(t, &a);
                archive_now(t, &b);
                evict_now(t, &ida);
                Ctx { op: vec!["restore".into(), s(&a.path)], finish: vec![], files: vec![a, b], dirs: vec![] }
            },
        },
        Scenario {
            name: "clean_regenerable_dir",
            quarantine_hours: 24,
            bundle: false,
            prepare: |t| {
                let proj = t.root.join("web");
                std::fs::create_dir_all(proj.join("node_modules/pkg")).unwrap();
                std::fs::write(proj.join("package.json"), b"{}").unwrap();
                std::fs::write(proj.join("package-lock.json"), b"{}").unwrap();
                std::fs::write(proj.join("node_modules/pkg/index.js"), data(9, 50_000)).unwrap();
                let d = proj.join("node_modules");
                Ctx { op: vec!["clean".into(), "run".into(), s(&d), "--yes".into()], finish: vec![], files: vec![], dirs: vec![D { path: d }] }
            },
        },
        Scenario {
            name: "clean_undo",
            quarantine_hours: 24,
            bundle: false,
            prepare: |t| {
                let proj = t.root.join("app");
                std::fs::create_dir_all(proj.join("node_modules/x")).unwrap();
                std::fs::write(proj.join("package.json"), b"{}").unwrap();
                std::fs::write(proj.join("package-lock.json"), b"{}").unwrap();
                std::fs::write(proj.join("node_modules/x/a.js"), data(10, 40_000)).unwrap();
                let d = proj.join("node_modules");
                let id = tierstore::archive::clean_dir(&t.engine(), &d).unwrap();
                Ctx { op: vec!["clean".into(), "undo".into(), id], finish: vec![], files: vec![], dirs: vec![D { path: d }] }
            },
        },
        Scenario {
            name: "repro_clean_file",
            quarantine_hours: 24,
            bundle: false,
            prepare: |t| {
                let f = file(t, "build/output.bin", 11, 35_000);
                let e = t.engine();
                tierstore::repro::register(
                    &e,
                    tierstore::repro::RegisterOpts {
                        path: f.path.clone(),
                        category: "build_artifact".into(),
                        recipe_argv: vec!["make".into(), "output.bin".into()],
                        recipe_display: None,
                        workdir: f.path.parent().map(|p| p.to_path_buf()),
                        inputs: vec![],
                        regen_cost_secs: 5,
                        note: None,
                    },
                )
                .unwrap();
                Ctx { op: vec!["repro".into(), "clean".into(), s(&f.path), "--yes".into()], finish: vec![], files: vec![], dirs: vec![D { path: f.path }] }
            },
        },
    ]
}

fn tier(t: &T, args: &[String], failpoint: Option<&str>, trace: Option<&Path>) -> std::process::Output {
    let mut c: Command = t.cmd();
    c.args(args);
    if failpoint.is_some() || trace.is_some() {
        c.env("TIERSTORE_ALLOW_FAULTS", "1");
    }
    if let Some(fp) = failpoint {
        c.env("TIERSTORE_FAILPOINTS", fp);
    }
    if let Some(tr) = trace {
        c.env("TIERSTORE_FAILPOINT_TRACE", tr);
    }
    c.output().unwrap()
}

fn ok(t: &T, args: &[&str]) {
    let o = tier(t, &args.iter().map(|x| x.to_string()).collect::<Vec<_>>(), None, None);
    assert!(o.status.success(), "tier {args:?} failed: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
}

fn same_file(p: &Path, content: &[u8]) -> bool {
    std::fs::symlink_metadata(p).map(|m| m.is_file()).unwrap_or(false) && std::fs::read(p).map(|b| b == content).unwrap_or(false)
}

/// The invariant. Returns a short description of where each file's bytes are.
fn check_invariant(t: &T, ctx: &Ctx, label: &str) -> Vec<String> {
    let e = t.engine();
    let mut where_ = vec![];
    for (i, f) in ctx.files.iter().enumerate() {
        // No partial file ever appears at a final path, and never a different file.
        if let Ok(m) = std::fs::symlink_metadata(&f.path) {
            assert!(m.is_file(), "{label}: non-file at {}", f.path.display());
            assert!(same_file(&f.path, &f.content), "{label}: {} holds different bytes", f.path.display());
            where_.push("local".into());
            continue;
        }
        let a =
            tierstore::archive::resolve(&e.db(), &s(&f.path), None).unwrap_or_else(|_| panic!("{label}: {} is gone and not in the registry", f.path.display()));
        assert!(
            !matches!(a.state.as_str(), "evicting" | "restoring" | "uploading"),
            "{label}: transient state {} survived recovery for {}",
            a.state,
            f.path.display()
        );
        if let Some(q) = a.quarantine_path.as_deref().filter(|q| same_file(Path::new(q), &f.content)) {
            assert_eq!(a.state, "quarantined", "{label}: bytes in quarantine {q} but row says {}", a.state);
            where_.push("quarantine".into());
        } else {
            // Local bytes are gone: a verified remote copy must exist (its own object, or its
            // byte range of a bundle object) ...
            let r = tierstore::archive::remote_ref(&e.db(), &a).unwrap_or_else(|x| panic!("{label}: {} has no remote reference: {x:#}", f.path.display()));
            let verified: i64 = e.db().query_row("SELECT COUNT(*) FROM objects WHERE content_id=?1", [&r.object_cid], |r| r.get(0)).unwrap();
            assert_eq!(verified, 1, "{label}: {} is gone locally and no verified remote object is recorded", f.path.display());
            let obj = std::fs::read(t.remote.join(&r.key)).unwrap_or_default();
            let off = r.offset.unwrap_or(0) as usize;
            assert!(obj.get(off..off + f.content.len()) == Some(&f.content[..]), "{label}: remote copy for {} missing or wrong", f.path.display());
            if r.offset.is_none() {
                assert_eq!(obj.len(), f.content.len(), "{label}: remote object for {} has the wrong size", f.path.display());
            }
            assert_eq!(a.state, "evicted", "{label}: cloud-only file {} has state {}", f.path.display(), a.state);
            where_.push("remote".into());
        }
        // ... and the registry can restore it (to a scratch path; the original stays as is).
        let scratch = t.root.join(".crash-check").join(format!("{i}"));
        let o = tier(t, &["restore".into(), a.id.clone(), "--to".into(), s(&scratch)], None, None);
        assert!(o.status.success(), "{label}: registry could not restore {}: {}", f.path.display(), String::from_utf8_lossy(&o.stderr));
        assert!(same_file(&scratch, &f.content), "{label}: restored bytes differ for {}", f.path.display());
        std::fs::remove_file(&scratch).unwrap();
    }
    for d in &ctx.dirs {
        if d.path.exists() {
            where_.push("dir-local".into());
            continue;
        }
        let q: Option<String> = e.db().query_row("SELECT quarantine_path FROM cleanups WHERE path=?1 AND state='quarantined'", [s(&d.path)], |r| r.get(0)).ok();
        let q = q.unwrap_or_else(|| panic!("{label}: {} gone with no quarantined cleanup row", d.path.display()));
        assert!(Path::new(&q).exists(), "{label}: cleanup row for {} points at a missing quarantine", d.path.display());
        where_.push("dir-quarantine".into());
    }
    // Nothing half-written is left next to any final path.
    for f in &ctx.files {
        for ent in std::fs::read_dir(f.path.parent().unwrap()).unwrap().flatten() {
            assert!(!ent.file_name().to_string_lossy().starts_with(".tierstore-partial-"), "{label}: partial file left: {:?}", ent.path());
        }
    }
    where_
}

/// After recovery and re-running the operation: put every file back and compare every byte.
fn check_nothing_lost(t: &T, ctx: &Ctx, label: &str) {
    for f in &ctx.files {
        if !f.path.exists() {
            let o = tier(t, &["restore".into(), s(&f.path)], None, None);
            assert!(o.status.success(), "{label}: final restore of {} failed: {}", f.path.display(), String::from_utf8_lossy(&o.stderr));
        }
        assert!(same_file(&f.path, &f.content), "{label}: {} lost or changed", f.path.display());
    }
    for d in &ctx.dirs {
        if !d.path.exists() {
            let id: String = t.engine().db().query_row("SELECT id FROM cleanups WHERE path=?1 AND state='quarantined'", [s(&d.path)], |r| r.get(0)).unwrap();
            ok(t, &["clean", "undo", &id]);
        }
        assert!(d.path.exists(), "{label}: {} lost", d.path.display());
    }
}

fn env(sc: &Scenario) -> T {
    let (q, bundle) = (sc.quarantine_hours, sc.bundle);
    T::with(move |c| {
        c.archive.quarantine_hours = q;
        c.archive.bundle_small_files = bundle;
    })
}

/// Run one scenario unarmed, recording the failpoints it passes.
fn trace(sc: &Scenario) -> Vec<String> {
    let t = env(sc);
    let ctx = (sc.prepare)(&t);
    let tr = t.base.join("trace.txt");
    let o = tier(&t, &ctx.op, None, Some(&tr));
    assert!(o.status.success(), "{}: unarmed run failed: {}", sc.name, String::from_utf8_lossy(&o.stderr));
    let mut seen = vec![];
    for l in std::fs::read_to_string(&tr).unwrap_or_default().lines() {
        if !seen.iter().any(|x: &String| x == l) {
            seen.push(l.to_string());
        }
    }
    check_invariant(&t, &ctx, &format!("{} (no crash)", sc.name));
    check_nothing_lost(&t, &ctx, &format!("{} (no crash)", sc.name));
    seen
}

fn crash_case(sc: &Scenario, fp: &str) -> String {
    let t = env(sc);
    let ctx = (sc.prepare)(&t);
    let label = format!("{} @ {fp}", sc.name);
    let o = tier(&t, &ctx.op, Some(fp), None);
    assert_eq!(o.status.code(), Some(CRASH_EXIT), "{label}: process did not crash at the failpoint: {}", String::from_utf8_lossy(&o.stderr));
    ok(&t, &["recover"]);
    let after_crash = check_invariant(&t, &ctx, &label);
    for f in &ctx.finish {
        // A re-run only makes sense for files still at their path (an evicted file is not re-archived).
        if f.iter().any(|a| a.starts_with(&s(&t.root)) && !Path::new(a).exists()) {
            continue;
        }
        let o = tier(&t, f, None, None);
        assert!(o.status.success(), "{label}: re-running {f:?} failed: {}", String::from_utf8_lossy(&o.stderr));
    }
    ok(&t, &["recover"]);
    check_invariant(&t, &ctx, &format!("{label} (after re-run)"));
    check_nothing_lost(&t, &ctx, &label);
    after_crash.join(",")
}

#[test]
fn crash_matrix() {
    let mut covered: BTreeSet<String> = BTreeSet::new();
    let mut table = vec!["| scenario | failpoint | bytes after crash+recover | result |".to_string(), "|---|---|---|---|".to_string()];
    let mut cases = 0;
    for sc in scenarios() {
        let points = trace(&sc);
        assert!(!points.is_empty(), "{}: reached no failpoint", sc.name);
        for fp in &points {
            assert!(ALL.contains(&fp.as_str()), "unlisted failpoint {fp}");
            let w = crash_case(&sc, fp);
            table.push(format!("| {} | `{}` | {} | pass |", sc.name, fp, w));
            covered.insert(fp.clone());
            cases += 1;
        }
    }
    let missing: Vec<&&str> = ALL.iter().filter(|p| !covered.contains(**p)).collect();
    println!("\nCrash matrix: {cases} crash cases, {}/{} failpoints covered\n{}", covered.len(), ALL.len(), table.join("\n"));
    if let Ok(p) = std::env::var("CRASH_MATRIX_REPORT") {
        std::fs::write(p, format!("{}\n\n{cases} crash cases, {}/{} failpoints covered\n", table.join("\n"), covered.len(), ALL.len())).unwrap();
    }
    assert!(missing.is_empty(), "failpoints never reached by any scenario: {missing:?}");
}

#[test]
fn crash_matrix_unarmed_points_are_noops() {
    // Without TIERSTORE_ALLOW_FAULTS a named failpoint must never fire.
    let t = T::new();
    let f = file(&t, "z/x.bin", 11, 50_000);
    let mut c = t.cmd();
    c.args(["archive", &s(&f.path), "--wait"]).env("TIERSTORE_FAILPOINTS", "upload.after_promote");
    let o = c.output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(state(&t.engine(), &tierstore::archive::resolve(&t.engine().db(), &s(&f.path), None).unwrap().id), "archived");
}
