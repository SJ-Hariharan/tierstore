//! Multi-factor decision engine & sensitivity guard tests:
//! active vs idle project protection, reproducible > evict > archive_evict ranking,
//! restore-thrash damping, local_only & authoritative & critical guards, dependency
//! protection, expanded virtualenv/cargo-home detection, and agent bloat reporting.

mod common;
use common::*;
use serde_json::json;
use tierstore::mcp::Session;
use tierstore::{archive, classify, context, policy, repro, scan, scoring};

const KB: usize = 1024;

#[test]
fn i01_reproducible_outranks_evict_outranks_archive_evict_when_idle() {
    let t = T::with(|c| {
        c.archive.active_project_days = 7;
        c.archive.inactive_days = 30;
        c.archive.min_size_bytes = 1024;
    });

    // 1. Idle Rust project with target/ (100 KB, idle 45d)
    let rproj = t.root.join("idle_rust");
    std::fs::create_dir_all(rproj.join("target/debug")).unwrap();
    std::fs::write(rproj.join("Cargo.toml"), b"[package]\nname=\"idle\"\nversion=\"0.1.0\"\n").unwrap();
    std::fs::write(rproj.join("target/debug/bin"), data(1, 100 * KB)).unwrap();
    for p in [rproj.join("Cargo.toml"), rproj.join("target/debug/bin"), rproj.join("target/debug"), rproj.join("target"), rproj.clone()] {
        age(&p, 45);
    }

    // 2. Archived dataset (100 KB, idle 45d)
    let arch = t.write("data/archived.parquet", &data(2, 100 * KB), 45);
    let e = t.engine();
    let aid = archive::queue_archive(&e, &arch, false).unwrap().artifact_id;
    drain(&e);
    assert_eq!(state(&e, &aid), "archived");

    // 3. Cold unarchived video (100 KB, idle 45d)
    let cold = t.write("dl/cold.mp4", &data(3, 100 * KB), 45);
    let ts45 = std::time::SystemTime::now() - std::time::Duration::from_secs(45 * 86_400);
    std::fs::File::open(&cold).unwrap().set_times(std::fs::FileTimes::new().set_accessed(ts45).set_modified(ts45)).unwrap();

    scan::scan_all(&e).unwrap();
    let ranked = scoring::rank_candidates(&e, None, 10).unwrap();
    let actions: Vec<&str> = ranked.iter().map(|c| c.recommended_action.as_str()).collect();
    assert_eq!(actions, vec!["clean", "evict", "archive_evict"], "{ranked:?}");
}

#[test]
fn i02_active_project_and_restore_thrash_penalized() {
    let t = T::with(|c| {
        c.archive.active_project_days = 7;
        c.archive.restore_cooldown_days = 0; // test thrash damping even outside cooldown
    });

    // Active project with a large file vs idle project with a smaller file.
    let active_f = t.write("active_proj/models/big.gguf", &data(10, 200 * KB), 40);
    t.write("active_proj/Cargo.toml", b"[package]\nname=\"a\"\nversion=\"0.1.0\"\n", 0);
    t.write("active_proj/src_touch.rs", b"fn main() {}", 0); // recent project activity (0 days)

    let idle_f = t.write("idle_proj/models/small.gguf", &data(11, 100 * KB), 40);
    t.write("idle_proj/Cargo.toml", b"[package]\nname=\"b\"\nversion=\"0.1.0\"\n", 40);

    let e = t.engine();
    let a_id = archive::queue_archive(&e, &active_f, false).unwrap().artifact_id;
    let i_id = archive::queue_archive(&e, &idle_f, false).unwrap().artifact_id;
    drain(&e);
    scan::scan_all(&e).unwrap();

    // Idle project file (0.1 MB * 1.0 active_mult) outranks active project (0.2 MB * 0.1 active_mult).
    let ranked = scoring::rank_candidates(&e, None, 10).unwrap();
    let paths: Vec<&str> = ranked.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec![idle_f.to_string_lossy().as_ref(), active_f.to_string_lossy().as_ref()], "{ranked:?}");

    // Simulate repeated restores on idle_f (restore_count = 3) -> drops below an un-thrashed sibling.
    let sibling = t.write("idle_proj/models/steady.gguf", &data(12, 100 * KB), 40);
    let _s_id = archive::queue_archive(&e, &sibling, false).unwrap().artifact_id;
    drain(&e);
    e.db().execute("UPDATE artifacts SET restore_count = 3 WHERE id = ?1", [&i_id]).unwrap();
    let _ = a_id;

    let ranked2 = scoring::rank_candidates(&e, None, 10).unwrap();
    let idle_pos = ranked2.iter().position(|r| r.path == idle_f.to_string_lossy()).unwrap();
    let steady_pos = ranked2.iter().position(|r| r.path == sibling.to_string_lossy()).unwrap();
    assert!(steady_pos < idle_pos, "restore-thrashed file should rank lower than steady file: {ranked2:?}");
}

#[test]
fn i03_local_only_critical_authoritative_and_dependency_guards() {
    let t = T::new();
    let secret_data = t.write("clinical/raw.parquet", &data(20, 80 * KB), 90);
    let critical_model = t.write("prod/weights.safetensors", &data(21, 80 * KB), 90);
    let active_proj = t.root.join("active_app");
    std::fs::create_dir_all(&active_proj).unwrap();
    std::fs::write(active_proj.join("Cargo.toml"), b"[package]\nname=\"app\"\nversion=\"0.1.0\"\n").unwrap();
    std::fs::write(active_proj.join("main.rs"), b"fn main() {}").unwrap();
    let dep_data = t.write("shared_data/base.parquet", &data(22, 80 * KB), 90);

    let e = t.engine();
    scan::scan_all(&e).unwrap();

    // Mark clinical/raw.parquet as local_only -> queue_archive must refuse.
    context::annotate(
        &e,
        context::AnnotateOpts {
            target_type: "file".into(),
            target_path: secret_data.clone(),
            importance: None,
            sensitivity: Some("local_only".into()),
            provenance: Some("IRB dataset".into()),
            summary: None,
            dependencies: vec![],
            tags: vec!["phi".into()],
        },
    )
    .unwrap();
    let err = archive::queue_archive(&e, &secret_data, false).unwrap_err();
    assert!(format!("{err:#}").contains("local_only"), "{err:#}");

    // Mark prod/weights.safetensors as critical -> never appears in candidates or pressure eviction.
    let cid = archive::queue_archive(&e, &critical_model, false).unwrap().artifact_id;
    drain(&e);
    context::annotate(
        &e,
        context::AnnotateOpts {
            target_type: "artifact".into(),
            target_path: critical_model.clone(),
            importance: Some("critical".into()),
            sensitivity: Some("authoritative".into()),
            provenance: None,
            summary: None,
            dependencies: vec![],
            tags: vec![],
        },
    )
    .unwrap();

    // Mark active_app as depending on shared_data/base.parquet -> base.parquet protected from eviction/archival.
    context::annotate(
        &e,
        context::AnnotateOpts {
            target_type: "project".into(),
            target_path: active_proj.clone(),
            importance: None,
            sensitivity: None,
            provenance: None,
            summary: None,
            dependencies: vec![dep_data.clone()],
            tags: vec![],
        },
    )
    .unwrap();

    let cands = policy::cold_candidates(&e, 20).unwrap();
    assert!(!cands.iter().any(|c| c.path == secret_data.to_string_lossy()), "local_only leaked into candidates");
    assert!(!cands.iter().any(|c| c.path == critical_model.to_string_lossy()), "critical leaked into candidates");
    assert!(!cands.iter().any(|c| c.path == dep_data.to_string_lossy()), "active dependency leaked into candidates");
    let _ = cid;
}

#[test]
fn i04_expanded_venv_cargo_home_and_agent_bloat_suggestions() {
    let t = T::new();
    let py = t.root.join("ml");
    std::fs::create_dir_all(py.join(".venv-bench/lib")).unwrap();
    std::fs::write(py.join("pyproject.toml"), b"[project]\nname=\"ml\"\n").unwrap();
    std::fs::write(py.join("uv.lock"), b"version = 1\n").unwrap();
    std::fs::write(py.join(".venv-bench/pyvenv.cfg"), b"home = /usr/bin\n").unwrap();
    std::fs::write(py.join(".venv-bench/lib/pkg.py"), data(30, 20 * KB)).unwrap();

    let rs = t.root.join("rs");
    std::fs::create_dir_all(rs.join(".cargo-home/registry")).unwrap();
    std::fs::write(rs.join("Cargo.toml"), b"[package]\nname=\"rs\"\nversion=\"0.1.0\"\n").unwrap();
    std::fs::write(rs.join(".cargo-home/registry/crate.crate"), data(31, 20 * KB)).unwrap();

    let e = t.engine();
    scan::scan_all(&e).unwrap();
    let reps = repro::list(&e, None, None, 20).unwrap();
    let venv = reps.iter().find(|r| r.path.ends_with(".venv-bench")).expect(".venv-bench detected");
    assert_eq!(venv.recipe, "uv sync --frozen");
    assert_eq!(venv.recipe_argv, vec!["uv", "sync", "--frozen"]);
    let ch = reps.iter().find(|r| r.path.ends_with(".cargo-home")).expect(".cargo-home detected");
    assert_eq!(ch.recipe, "cargo fetch");

    // Agent bloat suggestions in a synthetic HOME.
    let fake_home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(fake_home.path().join(".claude/projects")).unwrap();
    std::fs::write(fake_home.path().join(".claude/projects/session.jsonl"), data(32, 16 * KB)).unwrap();
    std::fs::create_dir_all(fake_home.path().join(".codex/sessions")).unwrap();
    std::fs::write(fake_home.path().join(".codex/sessions/thread.jsonl"), data(33, 16 * KB)).unwrap();
    std::fs::create_dir_all(fake_home.path().join(".gemini/antigravity/brain")).unwrap();
    std::fs::write(fake_home.path().join(".gemini/antigravity/brain/a.md"), data(34, 16 * KB)).unwrap();

    let suggestions = policy::cache_suggestions(fake_home.path());
    let names: Vec<&str> = suggestions.iter().map(|s| s.name.as_str()).collect();
    assert!(names.contains(&"Claude Code session transcripts"), "{names:?}");
    assert!(names.contains(&"Codex session logs"), "{names:?}");
    assert!(names.contains(&"Antigravity brain artifacts"), "{names:?}");

    // Ensure classify::infer_recipe doesn't fail on empty sets.
    assert!(classify::infer_recipe("unknown", &py, &Default::default()).is_none());
    let mut s = Session::new(&t.data, "claude-code", None);
    let (err, r) = s.call("list_reproducibles", json!({}));
    assert!(!err, "{r}");
    assert_eq!(r["reproducibles"].as_array().unwrap().len(), 2);
}
