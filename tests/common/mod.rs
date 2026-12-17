#![allow(dead_code)]
//! Isolated test environment: temp data dir, managed root and local backend. Never touches the
//! user's real directories.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tierstore::backend::local::{Faults, LocalBackend};
use tierstore::config::Config;
use tierstore::Engine;

pub struct T {
    pub _dir: tempfile::TempDir,
    pub base: PathBuf,
    pub data: PathBuf,
    pub root: PathBuf,
    pub remote: PathBuf,
    pub outside: PathBuf,
}

pub const DAY: i64 = 86_400;

impl T {
    pub fn new() -> T {
        Self::with(|_| {})
    }

    pub fn with(f: impl FnOnce(&mut Config)) -> T {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let data = base.join("data");
        let root = base.join("root");
        let remote = base.join("remote");
        let outside = base.join("outside");
        for d in [&data, &root, &remote, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        let mut c = Config::default();
        c.backend.kind = "local".into();
        c.backend.path = Some(remote.to_string_lossy().into());
        c.archive.min_size_bytes = 1024;
        c.archive.dedupe_min_bytes = 1024;
        c.archive.quarantine_hours = 0;
        c.budgets.min_free_bytes = 0;
        c.budgets.hysteresis_bytes = 0;
        c.budgets.cloud_min_free_bytes = 0;
        c.archive.bundle_small_files = false;
        c.approvals.notify = false;
        f(&mut c);
        c.save(&data.join("config.toml")).unwrap();
        let t = T { _dir: dir, base, data, root, remote, outside };
        let mut e = t.engine();
        e.add_root(&t.root, false).unwrap();
        t
    }

    pub fn engine(&self) -> Engine {
        Engine::open_at(&self.data, "test").unwrap()
    }

    pub fn engine_as(&self, actor: &str) -> Engine {
        Engine::open_at(&self.data, actor).unwrap()
    }

    pub fn engine_faults(&self, faults: &str) -> Engine {
        let mut e = self.engine();
        e.backend = Some(Arc::new(LocalBackend::new(&self.remote, Faults::parse(faults)).unwrap()));
        e
    }

    /// Write a file under the root with the given content and age (mtime days ago).
    pub fn write(&self, rel: &str, content: &[u8], age_days: i64) -> PathBuf {
        let p = self.root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, content).unwrap();
        age(&p, age_days);
        p
    }

    pub fn remote_objects(&self) -> Vec<PathBuf> {
        let mut v = vec![];
        let base = self.remote.join("objects");
        if let Ok(rd) = std::fs::read_dir(&base) {
            for d in rd.flatten() {
                for f in std::fs::read_dir(d.path()).unwrap().flatten() {
                    v.push(f.path());
                }
            }
        }
        v
    }

    pub fn cmd(&self) -> std::process::Command {
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_tier"));
        c.env("TIERSTORE_HOME", &self.data);
        c.env_remove("TIERSTORE_FAULTS");
        c.env_remove("TIERSTORE_ALLOW_FAULTS");
        // The CLI here plays the person; strip the markers of the agent shell the tests may run in.
        for k in ["CLAUDECODE", "CODEX_THREAD_ID", "CODEX_TOOL_CALL_ID", "ANTIGRAVITY_AGENT"] {
            c.env_remove(k);
        }
        c
    }
}

pub fn age(p: &Path, days: i64) {
    if days > 0 {
        tierstore::fsutil::set_mtime(p, (tierstore::util::now() - days * DAY) * 1_000_000_000).unwrap();
    }
}

/// Deterministic pseudo-random bytes.
pub fn data(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

pub fn drain(e: &Engine) -> u64 {
    let stop = AtomicBool::new(false);
    tierstore::transfer::drain(e, &stop).unwrap()
}

pub fn restore(e: &Engine, id: &str, dest: Option<&Path>) -> anyhow::Result<tierstore::restore::RestoreOutcome> {
    let cancel = AtomicBool::new(false);
    let ctl = tierstore::backend::noop_ctl(&cancel);
    tierstore::restore::restore(e, id, &tierstore::restore::Opts { dest, lease_minutes: 0, ctl: &ctl })
}

pub fn state(e: &Engine, id: &str) -> String {
    tierstore::archive::load(&e.db(), id).unwrap().state
}

pub fn git(dir: &Path, args: &[&str]) {
    let o = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
}

pub fn git_init(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    // empty template: no sample hooks
    git(dir, &["init", "-q", "--template=", "-b", "main"]);
}
