//! Budgets and automatic policy on the local backend: automation only quarantines (never purges
//! before the grace period, whatever quarantine_hours says), coldest files first, over-budget
//! archival of cold files, pause, pins/leases, protected libraries, and `clean` rules as
//! proposals only.

mod common;
use common::*;
use std::path::PathBuf;
use tierstore::config::Rule;
use tierstore::{archive, policy, restore, scan};

const KB: usize = 1024;

fn set_atime_days_ago(p: &std::path::Path, days: u64) {
    let t = std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400);
    std::fs::File::open(p).unwrap().set_times(std::fs::FileTimes::new().set_accessed(t).set_modified(t)).unwrap();
}

/// Managed-roots budget small enough to be exceeded by the synthetic files.
fn budget_env(max: u64) -> T {
    T::with(move |c| {
        c.budgets.max_managed_bytes = max;
        c.budgets.hysteresis_bytes = 0;
        c.automation.pressure_eviction = true;
        c.automation.enabled = true;
        c.automation.archive_cold_when_over_budget = true;
        c.archive.inactive_days = 30;
        c.archive.min_size_bytes = 1024;
        c.automation.min_grace_hours = 24;
        c.rules = vec![];
    })
}

fn archived(t: &T, rel: &str, seed: u64, size: usize, age: i64) -> (PathBuf, String) {
    let p = t.write(rel, &data(seed, size), age);
    let e = t.engine();
    let id = archive::queue_archive(&e, &p, false).unwrap().artifact_id;
    drain(&e);
    assert_eq!(state(&e, &id), "archived");
    (p, id)
}

#[test]
fn pol01_automation_quarantines_and_waits_for_grace_even_with_zero_quarantine_hours() {
    let t = budget_env(100 * KB as u64); // quarantine_hours = 0 from the test defaults
    let (p, id) = archived(&t, "data/old.bin", 1, 400 * KB, 200);
    let d = t.engine_as("daemon");
    let r = policy::relieve_pressure(&d).unwrap();
    assert_eq!(r.evicted, 1, "{r:?}");
    assert!(!p.exists());
    assert_eq!(state(&d, &id), "quarantined", "automation never purges on the spot");
    // The daemon's purge honours automation.min_grace_hours (24 h), not quarantine_hours (0).
    let pr = archive::purge_due(&d, false, true).unwrap();
    assert_eq!(pr.artifacts, 0);
    assert_eq!(state(&d, &id), "quarantined");
    // Quarantined bytes count as leaving: a second pass does not evict more.
    let r2 = policy::relieve_pressure(&d).unwrap();
    assert_eq!(r2.evicted, 0, "{r2:?}");
    // A person can still free the space now.
    let h = t.engine();
    let pr = archive::purge_due(&h, true, false).unwrap();
    assert_eq!(pr.artifacts, 1);
    assert_eq!(state(&h, &id), "evicted");
}

#[test]
fn pol02_coldest_first_size_times_idle_time() {
    let t = budget_env(0);
    let (_, small_old) = archived(&t, "a/small-old.bin", 2, 40 * KB, 100);
    let (_, big_new) = archived(&t, "a/big-new.bin", 3, 200 * KB, 40);
    let (_, big_old) = archived(&t, "a/big-old.bin", 4, 200 * KB, 300);
    let e = t.engine();
    let c = policy::cold_candidates(&e, 10).unwrap();
    let order: Vec<&str> = c.iter().map(|x| x.artifact_id.as_deref().unwrap()).collect();
    // 200 KB × 300 d > 200 KB × 40 d > 40 KB × 100 d
    assert_eq!(order, vec![big_old.as_str(), big_new.as_str(), small_old.as_str()]);
    assert!(c.iter().all(|x| x.next_step == "evict"));
}

#[test]
fn pol03_over_budget_archives_cold_files_then_evicts_only_after_verification() {
    let t = budget_env(300 * KB as u64);
    let cold = t.write("dl/cold-video.mp4", &data(5, 500 * KB), 120);
    set_atime_days_ago(&cold, 120); // just written, so its access time is "now" until we age it
    let warm = t.write("dl/recent.mp4", &data(6, 200 * KB), 2); // younger than inactive_days
    let d = t.engine_as("daemon");
    scan::scan_all(&d).unwrap();
    let r = policy::relieve_pressure(&d).unwrap();
    assert_eq!(r.archive_queued, 1, "{r:?}");
    assert_eq!(r.evicted, 0, "nothing was archived yet");
    assert!(cold.exists(), "queuing for archival never touches the file");
    // The transfer worker uploads, verifies, then evicts into quarantine (not purged).
    drain(&d);
    let a = archive::resolve(&d.db(), &cold.to_string_lossy(), None).unwrap();
    assert_eq!(a.state, "quarantined");
    assert!(!cold.exists());
    assert!(warm.exists(), "recently used file left alone");
    assert!(archive::resolve(&d.db(), &warm.to_string_lossy(), None).is_err(), "warm file not even archived");
}

#[test]
fn pol04_pause_stops_every_automatic_action() {
    let t = budget_env(100 * KB as u64);
    let (p, id) = archived(&t, "data/x.bin", 7, 400 * KB, 200);
    let h = t.engine();
    archive::set_paused(&h, true, Some("test")).unwrap();
    let d = t.engine_as("daemon");
    assert_eq!(policy::relieve_pressure(&d).unwrap().evicted, 0);
    assert!(policy::evaluate_auto(&d).unwrap().queued == 0);
    assert!(p.exists());
    // Explicit human eviction still works while paused; automatic purge does not run.
    let h2 = T::with(|_| {}); // unrelated env: make sure pause is per installation
    drop(h2);
    let mut h = t.engine();
    let mut c = h.cfg.clone();
    c.archive.quarantine_hours = 1;
    h.set_config(c).unwrap();
    archive::evict(&h, &id).unwrap();
    assert_eq!(state(&h, &id), "quarantined");
    let d = t.engine_as("daemon");
    assert_eq!(archive::purge_due(&d, true, true).unwrap().artifacts, 0);
    archive::set_paused(&h, false, None).unwrap();
    assert!(!archive::automation_paused(&h));
}

#[test]
fn pol05_pinned_and_leased_files_are_never_evicted_by_automation() {
    let t = budget_env(50 * KB as u64);
    let (p1, id1) = archived(&t, "k/pinned.bin", 8, 300 * KB, 200);
    let (p2, id2) = archived(&t, "k/leased.bin", 9, 300 * KB, 200);
    let h = t.engine();
    let a1 = archive::load(&h.db(), &id1).unwrap();
    restore::set_pin(&h, &a1, true).unwrap();
    restore::acquire_lease(&h, &p2.to_string_lossy(), Some(&id2), 60).unwrap();
    let d = t.engine_as("daemon");
    let r = policy::relieve_pressure(&d).unwrap();
    assert_eq!(r.evicted, 0, "{r:?}");
    assert!(!r.target_met);
    assert!(r.warning.is_some());
    assert!(p1.exists() && p2.exists());
    assert_eq!(state(&d, &id1), "archived");
    assert_eq!(state(&d, &id2), "archived");
}

#[test]
fn pol06_media_libraries_and_apps_are_protected() {
    let t = T::new();
    let e = t.engine();
    for rel in ["Pics/My.photoslibrary/database/Photos.sqlite", "Apps/Tool.app/Contents/MacOS/tool", "Music/Lib.musiclibrary/Library.musicdb"] {
        let p = t.write(rel, &data(10, 20 * KB), 400);
        let err = archive::queue_archive(&e, &p, true).unwrap_err();
        assert!(format!("{err:#}").contains("protected"), "{rel}: {err:#}");
    }
}

#[test]
fn pol07_clean_rules_only_propose_never_delete() {
    let t = T::with(|c| {
        c.automation.enabled = true;
        c.archive.clean_inactive_days = 1;
        c.rules = vec![Rule { name: "deps".into(), glob: "**".into(), action: "clean".into(), auto: true, inactive_days: 1, ..Default::default() }];
    });
    let pkg = t.root.join("proj");
    std::fs::create_dir_all(pkg.join("node_modules/left-pad")).unwrap();
    std::fs::write(pkg.join("package.json"), b"{}").unwrap();
    std::fs::write(pkg.join("package-lock.json"), b"{}").unwrap();
    std::fs::write(pkg.join("node_modules/left-pad/index.js"), data(11, 30 * KB)).unwrap();
    for p in [
        pkg.join("package.json"),
        pkg.join("package-lock.json"),
        pkg.join("node_modules/left-pad/index.js"),
        pkg.join("node_modules/left-pad"),
        pkg.join("node_modules"),
        pkg.clone(),
    ] {
        age(&p, 30);
    }
    let d = t.engine_as("daemon");
    scan::scan_all(&d).unwrap();
    let r = policy::evaluate_auto(&d).unwrap();
    assert_eq!(r.cleaned, 0);
    assert!(pkg.join("node_modules/left-pad/index.js").exists());
    assert!(r.proposed_cleanups.iter().any(|p| p.ends_with("node_modules")), "{r:?}");
}

#[test]
fn pol08_status_reports_budgets() {
    let t = budget_env(100 * KB as u64);
    archived(&t, "s/a.bin", 12, 200 * KB, 100);
    let e = t.engine();
    let v = tierstore::status::status_json(&e).unwrap();
    let b = &v["budgets"];
    assert_eq!(b["local"]["managed_roots"]["max_bytes"], 100 * KB as u64);
    assert_eq!(b["local"]["managed_roots"]["over_budget"], true);
    assert_eq!(b["cloud"]["tierstore_bytes"], 200 * KB as u64);
    assert_eq!(b["automation"]["paused"], false);
    assert_eq!(b["automation"]["min_grace_hours"], 24);
}
