//! Reproducible artifact lifecycle (register -> clean -> quarantine -> undo -> purge ->
//! regenerate with cloud input restoration), MCP shell/allowlist rejection, project continuity
//! context, explain_path, cross-agent storage_history, and manifest provenance rebuild.

mod common;
use common::*;
use serde_json::json;
use tierstore::mcp::Session;
use tierstore::{access, archive, context, proposals, recovery, repro, scan};

#[test]
fn r01_register_clean_purge_and_regenerate_with_archived_input_restore() {
    let t = T::with(|c| {
        c.mcp.allow_regenerate = true;
        c.archive.quarantine_hours = 0;
    });
    let proj = t.root.join("pipeline");
    std::fs::create_dir_all(&proj).unwrap();
    let raw_in = t.write("pipeline/raw.txt", b"hello-tierstore-repro-input\n", 90);
    let out_file = proj.join("processed.txt");
    let script = proj.join("build.py");
    std::fs::write(&script, b"import pathlib, sys\nraw = pathlib.Path('raw.txt').read_text()\npathlib.Path('processed.txt').write_text(raw.upper())\n")
        .unwrap();
    // Run once initially to produce processed.txt
    let st = std::process::Command::new("python3").arg("build.py").current_dir(&proj).status().unwrap();
    assert!(st.success());
    assert_eq!(std::fs::read_to_string(&out_file).unwrap(), "HELLO-TIERSTORE-REPRO-INPUT\n");

    // Archive and evict the raw input file to cloud!
    let e = t.engine();
    let in_aid = archive::queue_archive(&e, &raw_in, true).unwrap().artifact_id;
    drain(&e);
    assert_eq!(state(&e, &in_aid), "evicted");
    assert!(!raw_in.exists());

    // Register processed.txt as reproducible depending on raw.txt, using python3 -m ...? Wait:
    // For CLI / engine registration, `python3 build.py` is allowed when not strict_mcp, OR for MCP
    // let's test `python3 -m`? Here test engine/CLI registration + MCP inspection + CLI/MCP regen!
    // Wait: let's test MCP `register_reproducible` with `make` (allowed in MCP allowlist!) AND test
    // MCP rejection of `sh` and `python3 -c`!
    std::fs::write(proj.join("Makefile"), b"processed.txt: raw.txt\n\tpython3 build.py\n").unwrap();

    let mut reg_scopes = access::parse_scopes("read,reserve,lease,propose,restore,annotate,regenerate").unwrap();
    let tok = access::add(&e, "claude-code", &reg_scopes, None).unwrap();
    let _ = &mut reg_scopes;

    let mut s = Session::new(&t.data, "claude-code", Some(&tok));
    // Shell binaries and inline python -c are refused by register_reproducible.
    let (err, v) = s.call("register_reproducible", json!({"path": out_file, "recipe_argv": ["sh", "-c", "cp raw.txt processed.txt"], "workdir": proj}));
    assert!(err, "shell binary must be rejected: {v}");
    let (err, v) = s.call("register_reproducible", json!({"path": out_file, "recipe_argv": ["python3", "-c", "print(1)"], "workdir": proj}));
    assert!(err, "python3 -c must be rejected: {v}");

    // Valid allowlisted tool (`make processed.txt`) succeeds.
    let (err, rv) = s.call(
        "register_reproducible",
        json!({
            "path": out_file,
            "category": "dataset",
            "recipe_argv": ["make", "processed.txt"],
            "workdir": proj,
            "inputs": [raw_in],
            "regen_cost_secs": 5,
            "note": "uppercased raw.txt"
        }),
    );
    assert!(!err, "{rv}");
    assert_eq!(rv["state"], "present");

    // Clean into quarantine via proposal + person approval.
    let (err, pv) = s.call("propose_action", json!({"action": "clean", "paths": [out_file], "reason": "reproducible output"}));
    assert!(!err, "{pv}");
    assert_eq!(pv["eligible_files"], 1, "{pv}");
    let pid = pv["proposal_id"].as_str().unwrap().to_string();
    proposals::decide(&t.engine(), &pid, true).unwrap();
    assert!(!out_file.exists());
    assert_eq!(repro::get(&e, &out_file.to_string_lossy()).unwrap().state, "quarantined");

    // Purge quarantine so the file is genuinely gone locally.
    let pr = archive::purge_due(&t.engine(), true, false).unwrap();
    assert_eq!(pr.cleanups, 1);
    assert_eq!(repro::get(&e, &out_file.to_string_lossy()).unwrap().state, "cleaned");

    // Dry-run regenerate_artifact shows missing archived input & plan.
    let (err, plan) = s.call("regenerate_artifact", json!({"id_or_path": out_file, "execute": false, "restore_inputs": false}));
    assert!(!err, "{plan}");
    assert_eq!(plan["status"], "plan");
    assert_eq!(plan["missing_inputs"].as_array().unwrap().len(), 1);

    // Execute regeneration via MCP: restores missing raw.txt from cloud, runs `make processed.txt`, verifies output!
    let (err, out) = s.call("regenerate_artifact", json!({"id_or_path": out_file, "execute": true, "restore_inputs": true}));
    assert!(!err, "{out}");
    assert_eq!(out["status"], "regenerated", "{out}");
    assert!(raw_in.exists(), "evicted input was restored before regeneration");
    assert_eq!(std::fs::read_to_string(&out_file).unwrap(), "HELLO-TIERSTORE-REPRO-INPUT\n");
    assert_eq!(repro::get(&e, &out_file.to_string_lossy()).unwrap().state, "present");
}

#[test]
fn r02_mcp_allow_regenerate_gate_and_scope_enforcement() {
    let t = T::new(); // mcp.allow_regenerate = false
    let proj = t.root.join("p");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("Makefile"), b"out.txt:\n\techo ok > out.txt\n").unwrap();
    let out = proj.join("out.txt");
    let e = t.engine();
    repro::register(
        &e,
        repro::RegisterOpts {
            path: out.clone(),
            category: "build_artifact".into(),
            recipe_argv: vec!["make".into(), "out.txt".into()],
            recipe_display: None,
            workdir: Some(proj.clone()),
            inputs: vec![],
            regen_cost_secs: 2,
            note: None,
        },
    )
    .unwrap();
    e.db().execute("UPDATE reproducibles SET state='cleaned' WHERE path=?1", [out.to_string_lossy()]).unwrap();

    // Default token lacks `regenerate` scope.
    let tok_no_scope = access::add(&e, "c1", &access::parse_scopes("read,restore").unwrap(), None).unwrap();
    let mut s1 = Session::new(&t.data, "c1", Some(&tok_no_scope));
    let (err, v) = s1.call("regenerate_artifact", json!({"id_or_path": out, "execute": true}));
    assert!(err && v["error"]["code"] == "permission_denied", "{v}");

    // Even with `regenerate` scope, mcp.allow_regenerate = false blocks execution.
    let tok_with_scope = access::add(&e, "c2", &access::parse_scopes("read,restore,regenerate").unwrap(), None).unwrap();
    let mut s2 = Session::new(&t.data, "c2", Some(&tok_with_scope));
    let (err, v) = s2.call("regenerate_artifact", json!({"id_or_path": out, "execute": true}));
    assert!(err && v["error"]["code"] == "permission_denied", "{v}");
    // Inspecting (execute=false) works.
    let (err, v) = s2.call("regenerate_artifact", json!({"id_or_path": out, "execute": false}));
    assert!(!err && v["status"] == "plan", "{v}");
}

#[test]
fn r03_project_context_explain_path_cross_agent_history_and_manifest_provenance() {
    let t = T::new();
    let proj = t.root.join("ml_exp");
    std::fs::create_dir_all(proj.join("target/debug")).unwrap();
    std::fs::write(proj.join("Cargo.toml"), b"[package]\nname=\"ml_exp\"\nversion=\"0.1.0\"\n").unwrap();
    std::fs::write(proj.join("target/debug/bench"), data(1, 40_000)).unwrap();
    let ds = t.write("ml_exp/results/run1.parquet", &data(2, 60_000), 60);
    for p in [proj.join("Cargo.toml"), proj.join("target/debug/bench"), proj.join("target/debug"), proj.join("target")] {
        age(&p, 30);
    }

    let e = t.engine();
    scan::scan_all(&e).unwrap();

    // Claude annotates provenance on run1.parquet
    let tok_claude = access::add(&e, "claude-code", &e.cfg.mcp.default_scopes, None).unwrap();
    let tok_codex = access::add(&e, "codex", &e.cfg.mcp.default_scopes, None).unwrap();
    let mut sc = Session::new(&t.data, "claude-code", Some(&tok_claude));
    let (err, av) = sc.call(
        "annotate_path",
        json!({
            "target_type": "artifact",
            "path": ds,
            "importance": "high",
            "provenance": "Experiment #42 baseline output",
            "summary": "60KB parquet baseline metrics",
            "tags": ["experiment", "baseline"]
        }),
    );
    assert!(!err, "{av}");

    // Archive + evict run1.parquet (manifest should record provenance/summary/tags).
    let aid = archive::queue_archive(&e, &ds, true).unwrap().artifact_id;
    drain(&e);
    assert_eq!(state(&e, &aid), "evicted");

    // Codex opens a fresh session and queries project_context, optimize_project, explain_path, storage_history!
    let mut sx = Session::new(&t.data, "codex", Some(&tok_codex));
    let (err, ctx) = sx.call("project_context", json!({"path": proj}));
    assert!(!err, "{ctx}");
    assert_eq!(ctx["cloud_only_files"].as_array().unwrap().len(), 1, "{ctx}");
    assert_eq!(ctx["cloud_only_files"][0]["provenance"], "Experiment #42 baseline output");
    assert_eq!(ctx["reproducibles"].as_array().unwrap().len(), 1);

    let (err, opt) = sx.call("optimize_project", json!({"path": proj}));
    assert!(!err, "{opt}");
    assert_eq!(opt["clean_reproducible"].as_array().unwrap().len(), 1, "{opt}");

    let (err, exp) = sx.call("explain_path", json!({"path": ds}));
    assert!(!err, "{exp}");
    assert_eq!(exp["state"]["state"], "cloud_only");
    assert_eq!(exp["annotations"][0]["summary"], "60KB parquet baseline metrics");

    let (err, hist) = sx.call("storage_history", json!({"path": proj}));
    assert!(!err, "{hist}");
    let actors: Vec<&str> = hist["entries"].as_array().unwrap().iter().map(|x| x["actor"].as_str().unwrap()).collect();
    assert!(actors.contains(&"agent:claude-code"), "cross-agent history should include claude-code: {actors:?}");

    // Wipe annotations and artifacts locally, rebuild from remote manifests -> provenance survives!
    e.db().execute("DELETE FROM annotations", []).unwrap();
    e.db().execute("DELETE FROM artifacts", []).unwrap();
    let rep = recovery::rebuild_from_remote(&e).unwrap();
    assert_eq!(rep.imported, 1);
    let exp2 = context::explain_path(&e, &ds).unwrap();
    assert_eq!(exp2["annotations"][0]["provenance"], "Experiment #42 baseline output", "{exp2}");
    assert_eq!(exp2["annotations"][0]["tags"], json!(["experiment", "baseline"]));
}

#[test]
fn r04_quarantined_repro_ensure_local_deleted_dir_and_root_catalog() {
    let t = T::with(|c| {
        c.archive.quarantine_hours = 24;
    });
    // Build a multi-project root: rustproj (with target/) + dataproj (with evicted dir + unscoped file)
    let rust_proj = t.root.join("rustproj");
    std::fs::create_dir_all(rust_proj.join("target/debug")).unwrap();
    std::fs::write(rust_proj.join("Cargo.toml"), b"[package]\nname=\"rustproj\"\nversion=\"0.1.0\"\n").unwrap();
    let bin = t.write("rustproj/target/debug/app", &data(10, 40_000), 60);

    let data_proj = t.root.join("dataproj");
    std::fs::create_dir_all(data_proj.join("models")).unwrap();
    std::fs::create_dir_all(data_proj.join("data")).unwrap();
    let ds1_bytes = data(11, 45_000);
    let ds2_bytes = data(12, 48_000);
    let ds1 = t.write("dataproj/data/shard1.parquet", &ds1_bytes, 90);
    let ds2 = t.write("dataproj/data/shard2.parquet", &ds2_bytes, 90);
    let unscoped = t.write("loose/extra.bin", &data(13, 30_000), 90);

    let e = t.engine();
    scan::scan_all(&e).unwrap();

    // Verify scan wrote <root>/.tierstore/catalog.json grouped by projects!
    let cat_path = t.root.join(".tierstore/catalog.json");
    assert!(cat_path.is_file(), "catalog.json should be written by scan_root");

    // 1) Clean `rustproj/target` into quarantine -> path_state & ensure_local auto-undo it and lease it!
    let target_dir = rust_proj.join("target");
    repro::clean(&e, &target_dir.to_string_lossy()).unwrap();
    assert!(!target_dir.exists());

    let mut s = Session::new(&t.data, "claude-code", None);
    let (err, ps) = s.call("path_state", json!({"paths": [target_dir]}));
    assert!(!err && ps["paths"][0]["state"] == "reproducible_quarantined", "{ps}");

    let (err, el) = s.call("ensure_local", json!({"paths": [target_dir]}));
    assert!(!err && el["all_local"] == true, "{el}");
    assert_eq!(el["results"][0]["status"], "restored_from_quarantine");
    assert!(el["results"][0]["lease_id"].is_string());
    assert!(bin.exists());

    // 2) Clean + purge `rustproj/target` -> path_state & ensure_local report `reproducible_cleaned` with recipe!
    // Release session lease first via fresh session or direct release
    assert!(!s.call("release_lease", json!({"path": target_dir})).0);
    repro::clean(&e, &target_dir.to_string_lossy()).unwrap();
    archive::purge_due(&t.engine(), true, false).unwrap();

    let (err, ps2) = s.call("path_state", json!({"paths": [target_dir]}));
    assert!(!err && ps2["paths"][0]["state"] == "reproducible_cleaned", "{ps2}");
    let (err, el2) = s.call("ensure_local", json!({"paths": [target_dir]}));
    assert!(!err && el2["all_local"] == false, "{el2}");
    assert_eq!(el2["results"][0]["status"], "reproducible_cleaned");
    assert_eq!(el2["results"][0]["recipe"], "cargo build");

    // 3) Archive, evict, purge `dataproj/data/*` AND remove the now-empty `dataproj/data` dir ->
    //    path_state & ensure_local recreate the missing dir and restore both files at exact paths!
    for f in [&ds1, &ds2, &unscoped] {
        archive::queue_archive(&e, f, true).unwrap();
    }
    drain(&e);
    archive::purge_due(&t.engine(), true, false).unwrap();
    std::fs::remove_dir(data_proj.join("data")).unwrap();
    assert!(!data_proj.join("data").exists());

    let (err, pdir) = s.call("path_state", json!({"paths": [data_proj.join("data")]}));
    assert!(!err && pdir["paths"][0]["kind"] == "dir" && pdir["paths"][0]["state"] == "cloud_only" && pdir["paths"][0]["evicted_files_under"] == 2, "{pdir}");

    let (err, ed) = s.call("ensure_local", json!({"paths": [data_proj.join("data")]}));
    assert!(!err && ed["all_local"] == true, "{ed}");
    assert_eq!(ed["results"][0]["kind"], "dir");
    assert_eq!(ed["results"][0]["restored"], 2);
    assert_eq!(std::fs::read(&ds1).unwrap(), ds1_bytes);
    assert_eq!(std::fs::read(&ds2).unwrap(), ds2_bytes);

    // 4) project_context on root returns projects_index, relative_path, restore_hint; catalog.json is organized!
    let (err, ctx) = s.call("project_context", json!({"path": t.root}));
    assert!(!err, "{ctx}");
    let idx = ctx["projects_index"].as_array().unwrap();
    assert!(idx.len() >= 2, "expected both rustproj and dataproj in projects_index: {idx:?}");
    let co = ctx["cloud_only_files"].as_array().unwrap();
    assert!(co.iter().any(|x| x["relative_path"] == "loose/extra.bin" && x["restore_hint"].is_string()), "{co:?}");
    let rep_list = ctx["reproducibles"].as_array().unwrap();
    assert!(rep_list.iter().any(|x| x["relative_path"] == "rustproj/target" && x["restore_hint"].is_string()), "{rep_list:?}");

    let cat: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&cat_path).unwrap()).unwrap();
    assert_eq!(cat["version"], 1);
    assert!(cat["projects"].as_array().unwrap().len() >= 2, "{cat}");
    assert!(!cat["unscoped"].as_array().unwrap().is_empty(), "{cat}");
}
