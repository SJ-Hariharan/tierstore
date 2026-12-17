//! Resilience tests: auth/quota circuit breaker + alerts + auto-recovery, parallel restore_many,
//! concurrent multi-agent MCP sessions sharing a root, and offline degradation.

mod common;
use common::*;
use serde_json::json;
use std::path::PathBuf;
use tierstore::mcp::Session;
use tierstore::{access, alerts, archive, context, restore, transfer};

fn fake_root() -> PathBuf {
    static ONCE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| {
        let d = std::env::temp_dir().join(format!("tierstore-resilience-rclone-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let d = std::fs::canonicalize(d).unwrap();
        std::env::set_var("FAKE_RCLONE_ROOT", &d);
        d
    })
    .clone()
}

fn rclone_env(folder: &str) -> T {
    let _ = fake_root();
    let bin = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake-rclone");
    let folder = folder.to_string();
    T::with(move |c| {
        c.backend.kind = "rclone".into();
        c.backend.rcd = false;
        c.backend.remote = Some(format!("fake:{folder}"));
        c.backend.rclone_bin = Some(bin.to_string_lossy().into());
        c.backend.path = None;
        c.approvals.notify = false;
    })
}

#[test]
fn res01_auth_expiry_circuit_breaker_alerts_and_recovers() {
    let t = rclone_env("res_auth");
    let fail_file = fake_root().join("fail-res_auth");
    std::fs::write(&fail_file, "auth").unwrap();

    let p = t.write("a/model.bin", &data(1, 50_000), 60);
    let e = t.engine();
    let aid = archive::queue_archive(&e, &p, true).unwrap().artifact_id;

    // Drain hits Auth error -> trips circuit breaker, does NOT burn attempts, raises alert!
    drain(&e);
    assert!(p.exists(), "local file untouched on auth failure");
    assert_eq!(state(&e, &aid), "queued");
    assert!(transfer::is_cloud_blocked(&e), "cloud_blocked must be set");
    let attempts: i64 = e.db().query_row("SELECT attempts FROM transfers WHERE artifact_id=?1", [&aid], |r| r.get(0)).unwrap();
    assert_eq!(attempts, 0, "auth error must not burn retry attempts");
    let active_alerts = alerts::active(&e).unwrap();
    assert_eq!(active_alerts.len(), 1);
    assert_eq!(active_alerts[0].kind, "cloud_auth");
    assert_eq!(active_alerts[0].severity, "critical");

    // Second drain while blocked does zero uploads (circuit breaker prevents retry storm).
    drain(&e);
    let attempts2: i64 = e.db().query_row("SELECT attempts FROM transfers WHERE artifact_id=?1", [&aid], |r| r.get(0)).unwrap();
    assert_eq!(attempts2, 0);

    // Status exposes the active alert.
    let st = tierstore::status::status_json(&e).unwrap();
    assert_eq!(st["alerts"].as_array().unwrap().len(), 1);
    assert_eq!(st["cloud_blocked"]["kind"], "auth");

    // User reconnects auth -> setup live check clears circuit breaker and resolves alert!
    std::fs::remove_file(&fail_file).unwrap();
    let rep = tierstore::setup::report(&e, true);
    assert_eq!(rep["backend"]["verified"]["ok"], true);
    assert!(!transfer::is_cloud_blocked(&e));
    assert!(alerts::active(&e).unwrap().is_empty());

    // Now drain completes archival and eviction cleanly.
    drain(&e);
    assert_eq!(state(&e, &aid), "evicted");
}

#[test]
fn res02_quota_circuit_breaker_pauses_and_alerts() {
    let t = rclone_env("QUOTAFULL");
    let p = t.write("q/big.tar", &data(2, 50_000), 60);
    let e = t.engine();
    let aid = archive::queue_archive(&e, &p, false).unwrap().artifact_id;
    drain(&e);
    assert!(p.exists());
    assert!(transfer::is_cloud_blocked(&e));
    let al = alerts::active(&e).unwrap();
    assert_eq!(al.len(), 1);
    assert_eq!(al[0].kind, "cloud_quota");
    let _ = aid;
}

#[test]
fn res03_parallel_restore_many_and_restore_count() {
    let t = T::with(|c| {
        c.transfers.concurrency = 4;
    });
    let e = t.engine();
    let mut items = vec![];
    for i in 0..6 {
        let content = data(100 + i, 40_000 + i as usize * 1000);
        let p = t.write(&format!("batch/f{i}.bin"), &content, 90);
        let aid = archive::queue_archive(&e, &p, true).unwrap().artifact_id;
        items.push((p, aid, content));
    }
    drain(&e);
    assert!(items.iter().all(|(p, aid, _)| !p.exists() && state(&e, aid) == "evicted"));

    let arts = restore::artifacts_under(&e, &t.root.join("batch")).unwrap();
    assert_eq!(arts.len(), 6);
    let rep = restore::restore_many(&e, &arts, 30);
    assert_eq!(rep.restored.len(), 6, "{rep:?}");
    assert!(rep.conflicts.is_empty() && rep.failed.is_empty());
    for (p, aid, content) in &items {
        assert_eq!(std::fs::read(p).unwrap(), *content);
        let rc: i64 = e.db().query_row("SELECT restore_count FROM artifacts WHERE id=?1", [aid], |r| r.get(0)).unwrap();
        assert_eq!(rc, 1);
    }
}

#[test]
fn res04_multi_agent_concurrent_mcp_sessions_and_offline_mode() {
    let t = rclone_env("res_multi");
    let fail_file = fake_root().join("fail-res_multi");
    let _ = std::fs::remove_file(&fail_file);

    let p1 = t.write("shared/d1.parquet", &data(50, 60_000), 90);
    let p2 = t.write("shared/d2.parquet", &data(51, 60_000), 90);
    let e = t.engine();
    let id1 = archive::queue_archive(&e, &p1, true).unwrap().artifact_id;
    let id2 = archive::queue_archive(&e, &p2, true).unwrap().artifact_id;
    drain(&e);
    assert_eq!(state(&e, &id1), "evicted");
    assert_eq!(state(&e, &id2), "evicted");

    let tok_claude = access::add(&e, "claude-code", &e.cfg.mcp.default_scopes, None).unwrap();
    let tok_codex = access::add(&e, "codex", &e.cfg.mcp.default_scopes, None).unwrap();
    let tok_agy = access::add(&e, "antigravity", &e.cfg.mcp.default_scopes, None).unwrap();

    // Concurrent ensure_local from 3 different agents on the same files (single-flight + shared visibility).
    let d_claude = t.data.clone();
    let d_codex = t.data.clone();
    let d_agy = t.data.clone();
    let p1c = p1.clone();
    let p1x = p1.clone();
    let p2a = p2.clone();

    let h1 = std::thread::spawn(move || {
        let mut s = Session::new(&d_claude, "claude-code", Some(&tok_claude));
        let (err, v) = s.call("ensure_local", json!({"paths": [p1c]}));
        assert!(!err && v["all_local"] == true, "{v}");
        s
    });
    let h2 = std::thread::spawn(move || {
        let mut s = Session::new(&d_codex, "codex", Some(&tok_codex));
        let (err, v) = s.call("ensure_local", json!({"paths": [p1x]}));
        assert!(!err && v["all_local"] == true, "{v}");
        s
    });
    let h3 = std::thread::spawn(move || {
        let mut s = Session::new(&d_agy, "antigravity", Some(&tok_agy));
        let (err, v) = s.call("annotate_path", json!({"target_type": "file", "path": p2a, "summary": "shared dataset 2"}));
        assert!(!err, "{v}");
        s
    });

    let mut s1 = h1.join().unwrap();
    let s2 = h2.join().unwrap();
    let mut s3 = h3.join().unwrap();

    // Cross-agent visibility: claude sees antigravity's annotation via storage_history!
    let (err, hv) = s1.call("storage_history", json!({"path": p2}));
    assert!(!err, "{hv}");
    assert!(hv["entries"].as_array().unwrap().iter().any(|x| x["actor"] == "agent:antigravity"));
    // Both s1 and s2 hold leases on p1; ending s1 still keeps s2's lease protecting p1!
    s1.end();
    assert!(archive::is_held(&e.db(), &p1.to_string_lossy(), Some(&id1)).unwrap());
    s2.end();
    assert!(!archive::is_held(&e.db(), &p1.to_string_lossy(), Some(&id1)).unwrap());

    // Offline mode: local operations (storage_status, project_context, path_state) work; downloading p2 fails cleanly with code `offline`.
    std::fs::write(&fail_file, "offline").unwrap();
    let (err, stv) = s3.call("storage_status", json!({}));
    assert!(!err, "{stv}");
    let (err, dlv) = s3.call("ensure_local", json!({"paths": [p2]}));
    assert!(!err, "ensure_local returns per-item error status");
    assert_eq!(dlv["all_local"], false);
    assert_eq!(dlv["results"][0]["error"]["code"], "offline", "{dlv}");
    let _ = std::fs::remove_file(&fail_file);
    let _ = context::project_context(&e, &t.root.join("shared")).unwrap();
}
