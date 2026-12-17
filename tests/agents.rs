//! Agent layer through the MCP session: tokens and scopes (fail closed), ensure_local with
//! session leases, propose → approve (person or rule) → execute as the agent, undo, path state,
//! per-agent journal, direct eviction gating. Local backend, temp dirs only.

mod common;
use common::*;
use serde_json::json;
use tierstore::config::ApprovalRule;
use tierstore::mcp::Session;
use tierstore::{access, archive, proposals};

fn evicted(t: &T, rel: &str, seed: u64, size: usize) -> (std::path::PathBuf, String, Vec<u8>) {
    let c = data(seed, size);
    let p = t.write(rel, &c, 120);
    let e = t.engine();
    let id = archive::queue_archive(&e, &p, true).unwrap().artifact_id;
    drain(&e);
    assert_eq!(state(&e, &id), "evicted");
    (p, id, c)
}

fn code(v: &serde_json::Value) -> String {
    v["error"]["code"].as_str().unwrap_or("").to_string()
}

#[test]
fn a01_scopes_fail_closed() {
    let t = T::new();
    let (p, _, _) = evicted(&t, "m/w.bin", 1, 50_000);
    let e = t.engine();
    let ro = access::add(&e, "reader", &access::parse_scopes("read").unwrap(), None).unwrap();
    // read-only token: status yes, restore no
    let mut s = Session::new(&t.data, "claude-code", Some(&ro));
    assert!(!s.call("storage_status", json!({})).0);
    let (err, v) = s.call("retrieve_file", json!({"path": p}));
    assert!(err);
    assert_eq!(code(&v), "permission_denied");
    let (err, v) = s.call("ensure_local", json!({"paths": [p]}));
    assert!(err && code(&v) == "permission_denied");
    // unknown and revoked tokens: nothing at all
    let mut bad = Session::new(&t.data, "x", Some("tsk_not-a-real-token"));
    let (err, v) = bad.call("storage_status", json!({}));
    assert!(err && code(&v) == "permission_denied", "{v}");
    access::revoke(&e, "reader").unwrap();
    let mut s2 = Session::new(&t.data, "claude-code", Some(&ro));
    assert!(s2.call("storage_status", json!({})).0);
    // no token: defaults (restore yes, archive no)
    let mut anon = Session::new(&t.data, "codex", None);
    let (err, v) = anon.call("archive_file", json!({"path": p}));
    assert!(err && code(&v) == "permission_denied");
    assert!(!anon.call("path_state", json!({"paths": [p]})).0);
    // the scope table covers every tool
    for tool in tierstore::mcp::tool_list() {
        access::tool_scope(tool["name"].as_str().unwrap()).unwrap();
    }
}

#[test]
fn a02_ensure_local_restores_verifies_and_leases_for_the_session() {
    let t = T::new();
    let (p, id, c) = evicted(&t, "proj/data/big.bin", 2, 80_000);
    let keep = t.write("proj/src/main.rs", b"fn main() {}", 1);
    let mut s = Session::new(&t.data, "claude-code", None);
    let (err, v) = s.call("ensure_local", json!({"paths": [p, keep]}));
    assert!(!err, "{v}");
    assert_eq!(v["all_local"], true, "{v}");
    assert_eq!(v["results"][0]["status"], "restored");
    assert_eq!(std::fs::read(&p).unwrap(), c);
    let e = t.engine();
    assert!(archive::is_held(&e.db(), &p.to_string_lossy(), Some(&id)).unwrap(), "leased while the session lasts");
    // A leased file is never evicted, even by a person's direct command.
    assert!(archive::evict(&e, &id).is_err());
    s.end();
    assert!(!archive::is_held(&e.db(), &p.to_string_lossy(), Some(&id)).unwrap(), "lease released with the session");
    // Directory form restores everything under it.
    let (p2, _, c2) = evicted(&t, "proj/data/more.bin", 3, 30_000);
    let mut s = Session::new(&t.data, "claude-code", None);
    let (_, v) = s.call("ensure_local", json!({"paths": [t.root.join("proj")]}));
    assert_eq!(v["results"][0]["status"], "local", "{v}");
    assert_eq!(std::fs::read(&p2).unwrap(), c2);
}

#[test]
fn a03_person_approval_runs_as_agent_and_never_purges_on_the_spot() {
    let t = T::new(); // quarantine_hours = 0
    let f = t.write("dl/old.iso", &data(4, 120_000), 200);
    let e = t.engine();
    let id = archive::queue_archive(&e, &f, false).unwrap().artifact_id;
    drain(&e);
    let mut s = Session::new(&t.data, "codex", None);
    let (err, v) = s.call("propose_action", json!({"action": "evict", "paths": [f], "reason": "free space"}));
    assert!(!err, "{v}");
    assert_eq!(v["state"], "pending", "no rules configured: a person decides");
    assert_eq!(v["bytes_reclaimed"], 120_000);
    assert!(f.exists(), "proposing changes nothing");
    let pid = v["proposal_id"].as_str().unwrap().to_string();
    let p = proposals::decide(&t.engine(), &pid, true).unwrap(); // CLI actor approves
    assert_eq!(p.state, "executed");
    assert!(!f.exists());
    assert_eq!(state(&e, &id), "quarantined", "approved by a person, executed as the agent: grace period applies");
    let (_, v) = s.call("proposal_status", json!({"proposal_id": pid}));
    assert_eq!(v["state"], "executed");
    // undo
    let (err, v) = s.call("undo_eviction", json!({"path": f}));
    assert!(!err, "{v}");
    assert!(f.exists());
    // journal shows the agent's own actions only
    let (_, v) = s.call("my_journal", json!({}));
    let ops: Vec<&str> = v["entries"].as_array().unwrap().iter().map(|x| x["op"].as_str().unwrap()).collect();
    assert!(ops.contains(&"proposal_created") && ops.contains(&"undo_eviction") && ops.contains(&"evict_quarantined"), "{ops:?}");
    assert!(v["entries"].as_array().unwrap().iter().all(|x| x["actor"] == "mcp:codex"));
}

#[test]
fn a04_rule_auto_approves_safe_class_then_archive_and_evict_after_verification() {
    let t = T::with(|c| {
        c.approvals.rules = vec![ApprovalRule {
            name: "cold-downloads".into(),
            action: "archive_evict".into(),
            globs: vec!["**/dl/**".into()],
            min_idle_days: 30,
            max_files: 50,
            ..Default::default()
        }]
    });
    let old = t.write("dl/a.zip", &data(5, 90_000), 120);
    let new = t.write("dl/b.zip", &data(6, 90_000), 3);
    let mut s = Session::new(&t.data, "claude-code", None);
    let (_, v) = s.call("propose_action", json!({"action": "archive_evict", "paths": [old]}));
    assert_eq!(v["state"], "executed", "{v}");
    assert_eq!(v["auto_approved_by"], "cold-downloads");
    // propose_action starts a background drain; drain here too and wait for the state to settle.
    drain(&t.engine_as("daemon"));
    let e = t.engine();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut a = archive::resolve(&e.db(), &old.to_string_lossy(), None).unwrap();
    while a.state != "quarantined" && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
        a = archive::resolve(&e.db(), &old.to_string_lossy(), None).unwrap();
    }
    assert_eq!(a.state, "quarantined", "error: {:?}", a.error);
    // Recently used file: the rule does not match; a person must decide.
    let (_, v) = s.call("propose_action", json!({"action": "archive_evict", "paths": [new]}));
    assert_eq!(v["state"], "pending", "{v}");
    assert!(new.exists());
}

#[test]
fn a05_ineligible_items_are_reported_and_never_run() {
    let t = T::with(|c| {
        c.approvals.rules = vec![ApprovalRule { name: "any".into(), action: "evict".into(), min_idle_days: 0, ..Default::default() }];
    });
    let pinned = t.write("k/pinned.bin", &data(7, 40_000), 100);
    let e = t.engine();
    let id = archive::queue_archive(&e, &pinned, false).unwrap().artifact_id;
    drain(&e);
    let a = archive::load(&e.db(), &id).unwrap();
    tierstore::restore::set_pin(&e, &a, true).unwrap();
    let unarchived = t.write("k/new.bin", &data(8, 40_000), 100);
    let mut s = Session::new(&t.data, "agent", None);
    let (_, v) = s.call("propose_action", json!({"action": "evict", "paths": [pinned, unarchived, t.root.join(".env")]}));
    assert_eq!(v["eligible_files"], 0, "{v}");
    assert_eq!(v["state"], "pending", "a rule never approves a proposal with nothing eligible");
    assert!(pinned.exists() && unarchived.exists());
}

#[test]
fn a06_path_state_and_usage_views() {
    let t = T::new();
    let (p, _, _) = evicted(&t, "v/cloud.bin", 9, 20_000);
    let local = t.write("v/here.txt", b"hello", 1);
    let e = t.engine();
    tierstore::scan::scan_all(&e).unwrap();
    let mut s = Session::new(&t.data, "agent", None);
    let (_, v) = s.call("path_state", json!({"paths": [p, local, "/etc/hosts"]}));
    assert_eq!(v["paths"][0]["state"], "cloud_only");
    assert_eq!(v["paths"][1]["state"], "not_archived");
    assert_eq!(v["paths"][2]["state"], "not_managed");
    let (err, v) = s.call("disk_usage", json!({}));
    assert!(!err, "{v}");
    assert!(v["trees"][0]["children"].as_array().unwrap().iter().any(|c| c["path"].as_str().unwrap().ends_with("/v")));
    let (err, v) = s.call("space_report", json!({}));
    assert!(!err, "{v}");
    assert!(v["budgets"]["local"].is_object());
    let (err, _) = s.call("cold_candidates", json!({"limit": 5}));
    assert!(!err);
    let (err, v) = s.call("drive_usage", json!({}));
    assert!(!err, "{v}");
}

#[test]
fn a07_direct_eviction_needs_scope_and_switch() {
    let t = T::new();
    let f = t.write("x/f.bin", &data(10, 30_000), 100);
    let e = t.engine();
    let id = archive::queue_archive(&e, &f, false).unwrap().artifact_id;
    drain(&e);
    let tok = access::add(&e, "janitor", &access::parse_scopes("read,evict").unwrap(), None).unwrap();
    let mut s = Session::new(&t.data, "c", Some(&tok));
    let (err, v) = s.call("evict_file", json!({"path": f}));
    assert!(err && code(&v) == "permission_denied", "mcp.allow_evict is off: {v}");
    let mut e2 = t.engine();
    let mut c = e2.cfg.clone();
    c.mcp.allow_evict = true;
    e2.set_config(c).unwrap();
    let mut s = Session::new(&t.data, "c", Some(&tok));
    let (err, v) = s.call("evict_file", json!({"path": f}));
    assert!(!err, "{v}");
    assert_eq!(state(&e2, &id), "quarantined", "an agent's eviction is never purged on the spot");
    let mut anon = Session::new(&t.data, "c", None);
    let (err, v) = anon.call("evict_file", json!({"path": f}));
    assert!(err && code(&v) == "permission_denied", "{v}");
}

#[test]
fn a08_daemon_requeues_uploads_left_by_exited_sessions_only() {
    let t = T::new();
    let e = t.engine();
    let f1 = t.write("o/a.bin", &data(20, 10_000), 50);
    let f2 = t.write("o/b.bin", &data(21, 10_000), 50);
    let a1 = archive::queue_archive(&e, &f1, false).unwrap().artifact_id;
    let a2 = archive::queue_archive(&e, &f2, false).unwrap().artifact_id;
    // A worker that has exited (an MCP session that ended mid-upload) and one that is alive (us).
    let mut c = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let dead = c.id() as i64;
    c.wait().unwrap();
    let me = std::process::id() as i64;
    for (aid, pid) in [(&a1, dead), (&a2, me)] {
        e.db().execute("UPDATE transfers SET state='running', worker_pid=?1 WHERE artifact_id=?2", rusqlite::params![pid, aid]).unwrap();
        e.db().execute("UPDATE artifacts SET state='uploading' WHERE id=?1", [aid]).unwrap();
    }
    let n = tierstore::recovery::requeue_dead_workers(&e).unwrap();
    assert_eq!(n, 1);
    let ts = |aid: &str| -> String { e.db().query_row("SELECT state FROM transfers WHERE artifact_id=?1", [aid], |r| r.get(0)).unwrap() };
    assert_eq!(ts(&a1), "queued");
    assert_eq!(state(&e, &a1), "queued");
    assert_eq!(ts(&a2), "running", "a live worker is never disturbed");
    assert_eq!(state(&e, &a2), "uploading");
}

#[test]
fn a09_recovery_never_trusts_an_unverified_file_in_quarantine() {
    let t = T::new();
    let e = t.engine();
    let c = data(30, 50_000);
    let p = t.write("r/keep.bin", &c, 120);
    let id = archive::queue_archive(&e, &p, false).unwrap().artifact_id;
    drain(&e);
    assert_eq!(state(&e, &id), "archived");
    // Crash mid-eviction: the original is gone and a different file sits at the quarantine path.
    let qdir = p.parent().unwrap().parent().unwrap().join(".tierstore/quarantine");
    std::fs::create_dir_all(&qdir).unwrap();
    let q = qdir.join(&id);
    std::fs::write(&q, b"not the archived bytes").unwrap();
    std::fs::remove_file(&p).unwrap();
    e.db().execute("UPDATE artifacts SET state='evicting', quarantine_path=?1 WHERE id=?2", rusqlite::params![q.to_string_lossy(), id]).unwrap();
    tierstore::recovery::recover(&e).unwrap();
    assert_eq!(state(&e, &id), "evicted", "restorable from the verified remote copy");
    let qp: Option<String> = e.db().query_row("SELECT quarantine_path FROM artifacts WHERE id=?1", [&id], |r| r.get(0)).unwrap();
    assert_eq!(qp, None);
    archive::purge_due(&e, true, true).unwrap();
    assert_eq!(std::fs::read(&q).unwrap(), b"not the archived bytes", "purge never removes a file that is not ours");
    // The real content comes back from the remote.
    let mut s = Session::new(&t.data, "t", None);
    let (err, v) = s.call("ensure_local", json!({"paths": [p.to_string_lossy()]}));
    assert!(!err, "{v}");
    assert_eq!(std::fs::read(&p).unwrap(), c);
}

#[test]
fn a10_person_only_cli_commands_refused_in_agent_shells() {
    let t = T::new();
    for (k, args) in [
        ("CLAUDECODE", vec!["approve", "x"]),
        ("CODEX_THREAD_ID", vec!["policy", "set", "mcp.allow_evict", "true"]),
        ("ANTIGRAVITY_AGENT", vec!["repro", "regenerate", "x", "--yes"]),
        ("CLAUDECODE", vec!["reclaim", "--yes"]),
    ] {
        let o = t.cmd().env(k, "1").args(&args).output().unwrap();
        assert!(!o.status.success(), "{args:?}");
        assert!(String::from_utf8_lossy(&o.stderr).contains("decision for a person"), "{args:?}");
    }
    let o = t.cmd().env("CLAUDECODE", "1").args(["--json", "approvals"]).output().unwrap();
    assert!(o.status.success(), "read-only commands stay available to agents");
    let o = t.cmd().args(["policy", "set", "mcp.require_token", "true"]).output().unwrap();
    assert!(o.status.success(), "a person's shell is not affected");
}

#[test]
fn a14_propose_clean_auto_approves_quarantines_and_undoes() {
    let t = T::with(|c| {
        c.approvals.rules = vec![ApprovalRule {
            name: "idle-builds".into(),
            action: "clean".into(),
            globs: vec!["**/target".into(), "**/node_modules".into()],
            min_idle_days: 7,
            max_files: 20,
            max_bytes: 100 << 20,
            ..Default::default()
        }];
    });
    let proj = t.root.join("rustproj");
    std::fs::create_dir_all(proj.join("target/debug")).unwrap();
    std::fs::write(proj.join("Cargo.toml"), b"[package]\nname=\"x\"\nversion=\"0.1.0\"\n").unwrap();
    std::fs::write(proj.join("target/debug/app"), data(77, 80_000)).unwrap();
    for p in [proj.join("Cargo.toml"), proj.join("target/debug/app"), proj.join("target/debug"), proj.join("target"), proj.clone()] {
        age(&p, 30);
    }
    tierstore::scan::scan_all(&t.engine()).unwrap();
    let mut s = Session::new(&t.data, "claude-code", None);
    let (err, v) = s.call("propose_action", json!({"action": "clean", "paths": [proj.join("target")], "reason": "idle cargo target"}));
    assert!(!err, "{v}");
    assert_eq!(v["state"], "executed", "{v}");
    assert_eq!(v["auto_approved_by"], "idle-builds");
    assert_eq!(v["bytes_uploaded"], 0);
    assert!(!proj.join("target").exists(), "moved to quarantine");
    // Dry-run regenerate_artifact (execute=false) is strictly read-only and reports quarantine plan.
    let (err, plan) = s.call("regenerate_artifact", json!({"id_or_path": proj.join("target"), "execute": false}));
    assert!(!err, "{plan}");
    assert_eq!(plan["status"], "plan", "{plan}");
    assert_eq!(plan["can_undo_quarantine"], true, "{plan}");
    assert!(!proj.join("target").exists(), "execute=false must not mutate quarantine");
    // Execute fast-path undo via regenerate_artifact with `regenerate` scope (quarantined -> no build command needed)
    let scopes = tierstore::access::parse_scopes("read,restore,regenerate").unwrap();
    let tok = tierstore::access::add(&t.engine(), "regen-agent", &scopes, None).unwrap();
    let mut s_regen = Session::new(&t.data, "regen-agent", Some(&tok));
    let (err, rv) = s_regen.call("regenerate_artifact", json!({"id_or_path": proj.join("target"), "execute": true}));
    assert!(!err, "{rv}");
    assert_eq!(rv["status"], "restored_from_quarantine", "{rv}");
    assert!(proj.join("target/debug/app").exists());
}

#[test]
fn a11_every_tool_has_complete_annotations_and_only_evict_is_destructive() {
    for t in tierstore::mcp::tool_list() {
        let n = t["name"].as_str().unwrap();
        let a = &t["annotations"];
        assert_eq!(a["openWorldHint"], false, "{n}");
        if a["readOnlyHint"] == true {
            continue;
        }
        assert_eq!(a["destructiveHint"], n == "evict_file", "{n}");
    }
}

#[test]
fn a12_proposing_an_already_evicted_file_says_so() {
    let t = T::new();
    let (p, _id, _) = evicted(&t, "z/gone.bin", 40, 20_000);
    let mut s = Session::new(&t.data, "t", None);
    let (err, v) = s.call("propose_action", json!({"action": "archive_evict", "paths": [p.to_string_lossy()]}));
    assert!(!err, "{v}");
    let note = v["items"][0]["note"].as_str().unwrap_or_default().to_string();
    assert!(note.starts_with("not on disk (evicted)"), "{note}");
    assert_eq!(v["eligible_files"], 0);
}

#[test]
fn a13_retry_makes_a_backed_off_transfer_due_now() {
    let t = T::new();
    let e = t.engine();
    let f = t.write("b/x.bin", &data(50, 10_000), 50);
    let aid = archive::queue_archive(&e, &f, false).unwrap().artifact_id;
    let tid: String = e.db().query_row("SELECT id FROM transfers WHERE artifact_id=?1", [&aid], |r| r.get(0)).unwrap();
    e.db().execute("UPDATE transfers SET next_attempt_at=strftime('%s','now')+3600, error='Transient: offline' WHERE id=?1", [&tid]).unwrap();
    assert_eq!(tierstore::transfer::control(&e, &tid, "retry").unwrap(), "queued");
    let due: i64 = e.db().query_row("SELECT next_attempt_at FROM transfers WHERE id=?1", [&tid], |r| r.get(0)).unwrap();
    assert_eq!(due, 0);
    drain(&e);
    assert_eq!(state(&e, &aid), "archived");
}
