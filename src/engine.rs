//! Engine: one handle over config, database, path guard and backend. Cheap to open; every
//! process (CLI, daemon, each MCP server) opens its own and they coordinate through SQLite
//! transactions and file locks.

use crate::backend::Backend;
use crate::config::Config;
use crate::paths::Guard;
use anyhow::{Context, Result};
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

pub struct Engine {
    pub data_dir: PathBuf,
    pub cfg: Config,
    conn: Mutex<Connection>,
    /// Thread currently holding `conn` (0 = none): turns a same-thread re-entrant `db()` call,
    /// which would deadlock forever, into an immediate panic naming the bug.
    conn_owner: AtomicU64,
    pub guard: Guard,
    pub backend: Option<Arc<dyn Backend>>,
    pub actor: String,
}

impl Engine {
    pub fn open(actor: &str) -> Result<Engine> {
        Self::open_at(&crate::config::data_dir(), actor)
    }

    pub fn open_at(data_dir: &Path, actor: &str) -> Result<Engine> {
        std::fs::create_dir_all(data_dir).with_context(|| format!("create {}", data_dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700));
        }
        let data_dir = std::fs::canonicalize(data_dir)?;
        let cfg = Config::load(&data_dir.join("config.toml"))?;
        let conn = crate::db::open(&data_dir.join("state.db"))?;
        restore_roots_backup(&conn, &data_dir);
        let roots = load_roots(&conn)?;
        let guard = Guard::new(roots, &cfg.protected, &cfg.exclude, data_dir.clone())?;
        let mut bcfg = cfg.backend.clone();
        if bcfg.kind == "rclone" && !matches!(actor, "daemon" | "test") {
            bcfg.rcd = false;
        }
        let backend: Option<Arc<dyn Backend>> =
            match crate::backend::from_config(&bcfg, &data_dir.join("run"), cfg.transfers.upload_kbps, cfg.transfers.download_kbps) {
                Ok(b) => b.map(Arc::from),
                Err(e) => {
                    // An unavailable provider must not break local operations.
                    eprintln!("warning: backend unavailable: {e:#}");
                    None
                }
            };
        Ok(Engine { data_dir, cfg, conn: Mutex::new(conn), conn_owner: AtomicU64::new(0), guard, backend, actor: actor.to_string() })
    }

    pub fn db(&self) -> Db<'_> {
        let me = thread_tag();
        assert!(
            self.conn_owner.load(Ordering::Acquire) != me,
            "Engine::db() re-entered on the same thread: a DB guard is still alive in this statement (split it into two statements)"
        );
        let g = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        self.conn_owner.store(me, Ordering::Release);
        Db { g, owner: &self.conn_owner }
    }

    pub fn backend(&self) -> Result<&Arc<dyn Backend>> {
        self.backend.as_ref().context("no cloud backend configured (see `tier backend --help`)")
    }

    pub fn config_path(&self) -> PathBuf {
        self.data_dir.join("config.toml")
    }

    pub fn lock_path(&self, name: &str) -> PathBuf {
        self.data_dir.join("locks").join(name)
    }

    /// Persist a new config and refresh the in-memory copy (guard and backend included).
    pub fn set_config(&mut self, c: Config) -> Result<()> {
        c.save(&self.config_path())?;
        crate::journal::log(&self.db(), &self.actor, "config_changed", None, None, serde_json::json!({}))?;
        self.reload()
    }

    pub fn reload(&mut self) -> Result<()> {
        self.cfg = Config::load(&self.config_path())?;
        let roots = load_roots(&self.db())?;
        self.guard = Guard::new(roots, &self.cfg.protected, &self.cfg.exclude, self.data_dir.clone())?;
        let mut bcfg = self.cfg.backend.clone();
        if bcfg.kind == "rclone" && !matches!(self.actor.as_str(), "daemon" | "test") {
            bcfg.rcd = false;
        }
        self.backend =
            crate::backend::from_config(&bcfg, &self.data_dir.join("run"), self.cfg.transfers.upload_kbps, self.cfg.transfers.download_kbps)?.map(Arc::from);
        Ok(())
    }

    pub fn add_root(&mut self, p: &Path, allow_home: bool) -> Result<PathBuf> {
        let c = crate::paths::validate_root(p, allow_home)?;
        anyhow::ensure!(!c.starts_with(&self.data_dir), "refusing the tierstore data directory");
        anyhow::ensure!(
            !self.data_dir.starts_with(&c),
            "managed root would contain the tierstore data directory ({}); choose a narrower folder",
            self.data_dir.display()
        );
        {
            let db = self.db();
            for r in load_roots(&db)? {
                anyhow::ensure!(!(c.starts_with(&r) || r.starts_with(&c)) || c == r, "overlaps existing root {}", r.display());
            }
            db.execute("INSERT OR IGNORE INTO roots(path, added_at) VALUES(?1, ?2)", rusqlite::params![c.to_string_lossy(), crate::util::now()])?;
            crate::journal::log(&db, &self.actor, "root_added", Some(&c.to_string_lossy()), None, serde_json::json!({}))?;
            save_roots_backup(&db, &self.data_dir);
        }
        self.reload()?;
        Ok(c)
    }

    pub fn remove_root(&mut self, p: &Path) -> Result<()> {
        let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        {
            let db = self.db();
            let n = db.execute("DELETE FROM roots WHERE path=?1", [c.to_string_lossy()])?;
            anyhow::ensure!(n == 1, "not a managed root: {}", c.display());
            crate::journal::log(&db, &self.actor, "root_removed", Some(&c.to_string_lossy()), None, serde_json::json!({}))?;
            save_roots_backup(&db, &self.data_dir);
        }
        self.reload()
    }

    pub fn root_id(&self, root: &Path) -> Result<i64> {
        Ok(self.db().query_row("SELECT id FROM roots WHERE path=?1", [root.to_string_lossy()], |r| r.get(0))?)
    }

    pub fn log(&self, op: &str, path: Option<&str>, artifact: Option<&str>, detail: serde_json::Value) {
        let db = self.db();
        if let Err(e) = crate::journal::log(&db, &self.actor, op, path, artifact, detail) {
            eprintln!("journal write failed: {e:#}");
        }
        crate::journal::bytes_moved(&db, op);
    }
}

/// Managed roots are the user's explicit authorisation, so they are kept in a small local backup
/// (`<data>/roots.json`, never uploaded) as well as the database. A fresh or rebuilt database
/// re-imports them; each path is validated again (whole-home and missing paths are skipped).
pub fn save_roots_backup(conn: &Connection, data_dir: &Path) {
    if let Ok(r) = load_roots(conn) {
        let v: Vec<String> = r.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        let tmp = data_dir.join("roots.json.tmp");
        if std::fs::write(&tmp, serde_json::to_vec_pretty(&v).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, data_dir.join("roots.json"));
        }
    }
}

fn restore_roots_backup(conn: &Connection, data_dir: &Path) {
    let empty = load_roots(conn).map(|r| r.is_empty()).unwrap_or(false);
    let Some(list) = std::fs::read(data_dir.join("roots.json")).ok().and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok()) else { return };
    if !empty || list.is_empty() {
        return;
    }
    let mut restored = vec![];
    for p in list {
        if let Ok(c) = crate::paths::validate_root(Path::new(&p), false) {
            if !c.starts_with(data_dir) && !data_dir.starts_with(&c) {
                let _ = conn.execute("INSERT OR IGNORE INTO roots(path, added_at) VALUES(?1, ?2)", rusqlite::params![c.to_string_lossy(), crate::util::now()]);
                restored.push(c.to_string_lossy().into_owned());
            }
        }
    }
    if !restored.is_empty() {
        let _ = crate::journal::log(conn, "system", "roots_restored_from_backup", None, None, serde_json::json!({"roots": restored}));
    }
}

pub fn load_roots(conn: &Connection) -> Result<Vec<PathBuf>> {
    let mut st = conn.prepare("SELECT path FROM roots ORDER BY path")?;
    let v = st.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
    Ok(v.into_iter().map(PathBuf::from).collect())
}

/// The engine's connection, held for as long as this guard lives.
pub struct Db<'a> {
    g: MutexGuard<'a, Connection>,
    owner: &'a AtomicU64,
}

impl Drop for Db<'_> {
    fn drop(&mut self) {
        self.owner.store(0, Ordering::Release);
    }
}

impl std::ops::Deref for Db<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.g
    }
}

impl std::ops::DerefMut for Db<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.g
    }
}

fn thread_tag() -> u64 {
    thread_local!(static TAG: u64 = {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    });
    TAG.with(|t| *t)
}
