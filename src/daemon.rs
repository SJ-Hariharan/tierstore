//! Background daemon: filesystem watcher (FSEvents via `notify`), debounced incremental
//! classification, periodic reconciliation, transfer workers, quarantine purge, pressure
//! management, opt-in automatic rules, and the local UI server. Independent of any AI agent.

use crate::engine::Engine;
use anyhow::{Context, Result};
use notify::{RecursiveMode, Watcher};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

pub type Shared = Arc<RwLock<Arc<Engine>>>;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

pub fn current(s: &Shared) -> Arc<Engine> {
    s.read().unwrap_or_else(|p| p.into_inner()).clone()
}

fn signature(e: &Engine) -> String {
    let m = std::fs::metadata(e.config_path()).and_then(|m| m.modified()).map(|t| format!("{t:?}")).unwrap_or_default();
    let roots = crate::engine::load_roots(&e.db()).map(|r| format!("{r:?}")).unwrap_or_default();
    format!("{m}|{roots}")
}

pub struct Options {
    pub ui: bool,
    pub ui_port: u16,
}

pub fn run(opts: Options) -> Result<()> {
    let data = crate::config::data_dir();
    std::fs::create_dir_all(data.join("locks"))?;
    let _lock = crate::fsutil::try_lock_exclusive(&data.join("locks").join("daemon.lock"))?.context("another tierstore daemon is already running")?;
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    let e = Arc::new(Engine::open("daemon")?);
    let shared: Shared = Arc::new(RwLock::new(e.clone()));
    let started = crate::util::now();
    let rep = crate::recovery::recover(&e)?;
    eprintln!("tierstore daemon: recovery {}", serde_json::to_string(&rep)?);
    if let Err(err) = crate::recovery::clean_staging(&e) {
        eprintln!("tierstore daemon: staging cleanup skipped: {err:#}");
    }

    let mut handles = vec![];
    // Transfer workers.
    for _ in 0..e.cfg.transfers.concurrency {
        let s = shared.clone();
        handles.push(std::thread::spawn(move || {
            while !STOP.load(Ordering::Relaxed) {
                let e = current(&s);
                if e.backend.is_some() && crate::power::upload_deferred(&e).is_none() {
                    let _ = crate::transfer::drain(&e, &STOP);
                }
                // Sleep until the next due transfer (max 3 s), interruptibly.
                let wait = crate::transfer::next_due_in(&e).ok().flatten().unwrap_or(3).clamp(1, 3);
                sleep_interruptible(Duration::from_secs(wait as u64));
            }
        }));
    }
    // Watcher + debouncer.
    {
        let s = shared.clone();
        handles.push(std::thread::spawn(move || watch_loop(s)));
    }
    // UI.
    let mut ui_port = None;
    if opts.ui {
        let s = shared.clone();
        let (port, h) = crate::server::start(s, opts.ui_port)?;
        ui_port = Some(port);
        handles.push(h);
    }
    let info = serde_json::json!({"pid": std::process::id(), "started_at": started, "ui_port": ui_port, "version": crate::VERSION,
        "exe": std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_default()});
    crate::fsutil::write_atomic(&data.join("daemon.json"), info.to_string().as_bytes(), 0o600)?;
    e.log("daemon_started", None, None, info.clone());
    eprintln!("tierstore daemon running (pid {}, ui port {:?})", std::process::id(), ui_port);

    // Scheduler on the main thread.
    let mut sig = signature(&e);
    let mut last_auto = Instant::now() - Duration::from_secs(3600);
    let mut last_reconcile = Instant::now();
    let mut last_cloud_probe = Instant::now();
    let mut last_cloud_refresh = Instant::now() - Duration::from_secs(300);
    // Warm cloud status cache asynchronously on startup without delaying daemon readiness.
    {
        let s = shared.clone();
        std::thread::spawn(move || {
            let e = current(&s);
            if e.backend.is_some() {
                let _ = crate::status::refresh_cloud_status(&e);
            }
        });
    }
    // Release the startup Arc so config reloads drop the old Engine (and any legacy rclone rcd) immediately.
    drop(e);
    while !STOP.load(Ordering::Relaxed) {
        sleep_interruptible(Duration::from_secs(30));
        if STOP.load(Ordering::Relaxed) {
            break;
        }
        let e = current(&shared);
        let ns = signature(&e);
        if ns != sig {
            match Engine::open("daemon") {
                Ok(ne) => {
                    *shared.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(ne);
                    sig = ns;
                    eprintln!("tierstore daemon: configuration reloaded");
                }
                Err(err) => {
                    eprintln!("tierstore daemon: config reload failed (keeping previous): {err:#}")
                }
            }
        }
        let e = current(&shared);
        let _ = e.db().execute("DELETE FROM leases WHERE expires_at <= ?1", [crate::util::now()]);
        let _ = e.db().execute("DELETE FROM reservations WHERE expires_at <= ?1", [crate::util::now()]);
        match crate::recovery::requeue_dead_workers(&e) {
            Ok(n) if n > 0 => eprintln!("tierstore daemon: re-queued {n} transfer(s) left by exited processes"),
            Err(err) => eprintln!("requeue: {err:#}"),
            _ => {}
        }
        if let Err(err) = crate::archive::purge_due(&e, false, true) {
            eprintln!("purge: {err:#}");
        }
        if let Err(err) = crate::policy::relieve_pressure(&e) {
            eprintln!("pressure: {err:#}");
        }
        if crate::transfer::is_cloud_blocked(&e) && last_cloud_probe.elapsed() >= Duration::from_secs(600) {
            last_cloud_probe = Instant::now();
            let _ = crate::transfer::probe_and_clear_cloud_block(&e);
        }
        if e.backend.is_some() && last_cloud_refresh.elapsed() >= Duration::from_secs(300) {
            last_cloud_refresh = Instant::now();
            let s_bg = shared.clone();
            std::thread::spawn(move || {
                let eb = current(&s_bg);
                let _ = crate::status::refresh_cloud_status(&eb);
            });
        }
        if e.cfg.automation.enabled && last_auto.elapsed() >= Duration::from_secs(600) {
            last_auto = Instant::now();
            if let Err(err) = crate::policy::evaluate_auto(&e) {
                eprintln!("auto policy: {err:#}");
            }
        }
        if last_reconcile.elapsed() >= Duration::from_secs(e.cfg.automation.reconcile_hours.max(1) * 3600)
            || crate::db::kv_get(&e.db(), "rescan_requested").ok().flatten().is_some()
        {
            last_reconcile = Instant::now();
            let _ = e.db().execute("DELETE FROM kv WHERE key='rescan_requested'", []);
            if let Err(err) = crate::scan::scan_all(&e) {
                eprintln!("reconcile scan: {err:#}");
            }
        }
    }
    eprintln!("tierstore daemon stopping");
    let e = current(&shared);
    e.log("daemon_stopped", None, None, serde_json::json!({}));
    let _ = std::fs::remove_file(data.join("daemon.json"));
    // Running transfers notice STOP via their cancel flag at the next progress tick; give them a moment.
    std::thread::sleep(Duration::from_millis(500));
    Ok(())
}

fn sleep_interruptible(d: Duration) {
    let end = Instant::now() + d;
    while Instant::now() < end && !STOP.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn watch_loop(s: Shared) {
    let (tx, rx) = std::sync::mpsc::channel::<PathBuf>();
    let mut watched: Vec<PathBuf> = vec![];
    let mut watcher: Option<notify::RecommendedWatcher> = None;
    let mut pending: HashSet<PathBuf> = HashSet::new();
    let mut first_event: Option<Instant> = None;
    let mut last_event = Instant::now();
    let mut last_roots_check = Instant::now() - Duration::from_secs(60);
    while !STOP.load(Ordering::Relaxed) {
        if last_roots_check.elapsed() > Duration::from_secs(30) {
            last_roots_check = Instant::now();
            let e = current(&s);
            let roots = e.guard.roots().to_vec();
            if roots != watched || watcher.is_none() {
                let tx2 = tx.clone();
                match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                    if let Ok(ev) = res {
                        for p in ev.paths {
                            let _ = tx2.send(p);
                        }
                    }
                }) {
                    Ok(mut w) => {
                        for r in &roots {
                            if let Err(err) = w.watch(r, RecursiveMode::Recursive) {
                                eprintln!("watch {}: {err}", r.display());
                            }
                        }
                        watcher = Some(w);
                        watched = roots;
                    }
                    Err(err) => {
                        eprintln!("watcher unavailable ({err}); relying on periodic reconciliation")
                    }
                }
            }
        }
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(p) => {
                let skip = p.components().any(|c| matches!(c.as_os_str().to_str(), Some(".git") | Some(".tierstore")))
                    || p.file_name().and_then(|n| n.to_str()).map(|n| n.starts_with(".tierstore-")).unwrap_or(false);
                if !skip {
                    if pending.is_empty() {
                        first_event = Some(Instant::now());
                    }
                    pending.insert(p);
                    last_event = Instant::now();
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => break,
        }
        // Debounce: 2 s of quiet, or at most 15 s after the first event of a burst.
        let due = !pending.is_empty()
            && (last_event.elapsed() >= Duration::from_secs(2) || first_event.map(|f| f.elapsed() >= Duration::from_secs(15)).unwrap_or(false));
        if due {
            let e = current(&s);
            if pending.len() > 20_000 {
                let _ = crate::db::kv_set(&e.db(), "rescan_requested", "1");
            } else {
                for p in pending.iter() {
                    if let Err(err) = crate::scan::refresh_path(&e, p) {
                        eprintln!("refresh: {err:#}");
                    }
                }
            }
            pending.clear();
            first_event = None;
        }
    }
    drop(watcher);
}
