//! SQLite schema, migrations and connection setup. WAL mode so the daemon, CLI, MCP servers and
//! UI can share one database concurrently; every multi-step mutation runs in a transaction.
//!
//! Migrations: `MIGRATIONS[i]` takes the schema from version `i` to `i + 1`. Version 1 is the
//! original schema (frozen: never edit it, add a migration instead). On open, a database older
//! than `SCHEMA_VERSION` is first copied with `VACUUM INTO` to `state.db.v<N>.bak`, then upgraded
//! in one `BEGIN IMMEDIATE` transaction, all under an exclusive file lock (`state.db.migrate.lock`)
//! with the version re-read inside it, so two processes opening at once cannot both migrate. A database newer than this binary is refused, never touched.

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use std::path::Path;
use std::time::Duration;

/// Schema version this binary writes. Equals `MIGRATIONS.len()`.
pub const SCHEMA_VERSION: i64 = 5;

/// Ordered migrations: index 0 creates v1, …, index 4 upgrades v4 → v5.
const MIGRATIONS: &[&str] = &[SCHEMA_V1, V2, V3, V4, V5];

/// v4 → v5: memory knowledge graph links, superseding chain, and FTS5 trigram index for hybrid RRF recall.
const V5: &str = r#"
ALTER TABLE memories ADD COLUMN superseded_by TEXT;

CREATE TABLE IF NOT EXISTS memory_links (
  from_id TEXT NOT NULL,
  to_id TEXT NOT NULL,
  relation TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  PRIMARY KEY(from_id, to_id, relation)
);
CREATE INDEX IF NOT EXISTS memory_links_to ON memory_links(to_id);

CREATE VIRTUAL TABLE IF NOT EXISTS search_trigram USING fts5(
  entity_type UNINDEXED,
  entity_id UNINDEXED,
  text,
  tokenize='trigram'
);
"#;

/// v3 → v4: native Google Drive node cache, compression/FastCDC chunking metadata, resumable
/// upload URIs, zero-LLM content digests, episodic agent memories, and unified FTS5 search index.
const V4: &str = r#"
CREATE TABLE IF NOT EXISTS drive_nodes (
  remote_root TEXT NOT NULL,
  key_path TEXT NOT NULL,
  file_id TEXT NOT NULL,
  is_dir INTEGER NOT NULL,
  md5 TEXT,
  size INTEGER,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY(remote_root, key_path)
);

ALTER TABLE objects ADD COLUMN compression TEXT NOT NULL DEFAULT 'none';
ALTER TABLE objects ADD COLUMN stored_size INTEGER;
ALTER TABLE objects ADD COLUMN chunks_json TEXT;

CREATE TABLE IF NOT EXISTS chunks (
  chunk_id TEXT PRIMARY KEY,
  remote_key TEXT NOT NULL,
  raw_size INTEGER NOT NULL,
  stored_size INTEGER NOT NULL,
  compression TEXT NOT NULL,
  md5 TEXT,
  verified_at INTEGER NOT NULL
);

ALTER TABLE transfers ADD COLUMN resume_uri TEXT;

CREATE TABLE IF NOT EXISTS digests (
  path TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  project TEXT,
  title TEXT,
  summary TEXT NOT NULL,
  metadata_json TEXT NOT NULL DEFAULT '{}',
  content_hash TEXT,
  updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS digests_project ON digests(project);

CREATE TABLE IF NOT EXISTS memories (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  project TEXT,
  title TEXT NOT NULL,
  content TEXT NOT NULL,
  tags TEXT NOT NULL DEFAULT '[]',
  paths TEXT NOT NULL DEFAULT '[]',
  actor TEXT NOT NULL,
  confidence REAL NOT NULL DEFAULT 1.0,
  pinned INTEGER NOT NULL DEFAULT 0,
  expires_at INTEGER,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS memories_project ON memories(project);
CREATE INDEX IF NOT EXISTS memories_kind ON memories(kind);

CREATE VIRTUAL TABLE IF NOT EXISTS search_fts USING fts5(
  entity_type UNINDEXED,
  entity_id UNINDEXED,
  project,
  path,
  title,
  body,
  tags,
  tokenize='porter unicode61'
);
"#;

/// v2 → v3: restore thrashing counter, sensitivity classification, reproducible artifact registry,
/// agent annotations/provenance, and operational alerts (auth/quota escalation).
const V3: &str = r#"
ALTER TABLE artifacts ADD COLUMN restore_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE artifacts ADD COLUMN sensitivity TEXT NOT NULL DEFAULT 'normal';

CREATE TABLE IF NOT EXISTS reproducibles (
  id TEXT PRIMARY KEY,
  path TEXT NOT NULL UNIQUE,
  kind TEXT NOT NULL,                -- file | dir
  category TEXT NOT NULL,
  recipe TEXT NOT NULL,              -- human-readable command/instruction
  recipe_argv TEXT NOT NULL DEFAULT '[]',
  workdir TEXT,
  inputs TEXT NOT NULL DEFAULT '[]', -- JSON array of dependency paths
  regen_cost_secs INTEGER NOT NULL DEFAULT 60,
  size INTEGER NOT NULL DEFAULT 0,
  state TEXT NOT NULL DEFAULT 'present', -- present | quarantined | cleaned | regenerating | failed
  cleanup_id TEXT,
  verified_inputs_hash TEXT,
  source TEXT NOT NULL,              -- auto | cli | agent:<name>
  note TEXT,
  last_cleaned_at INTEGER,
  last_regenerated_at INTEGER,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS reproducibles_state ON reproducibles(state);

CREATE TABLE IF NOT EXISTS annotations (
  id TEXT PRIMARY KEY,
  target_type TEXT NOT NULL,         -- file | project | artifact | reproducible
  target_path TEXT NOT NULL,
  importance TEXT,                   -- critical | high | normal | low | disposable
  sensitivity TEXT,                  -- normal | local_only | authoritative
  provenance TEXT,
  summary TEXT,
  dependencies TEXT NOT NULL DEFAULT '[]', -- JSON array of paths
  tags TEXT NOT NULL DEFAULT '[]',         -- JSON array of strings
  actor TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  UNIQUE(target_type, target_path)
);
CREATE INDEX IF NOT EXISTS annotations_path ON annotations(target_path);

CREATE TABLE IF NOT EXISTS alerts (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,                -- cloud_auth | cloud_quota | pressure | remote_corrupt | ...
  severity TEXT NOT NULL,            -- info | warning | critical
  message TEXT NOT NULL,
  next_action TEXT NOT NULL,
  detail TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  resolved_at INTEGER
);
CREATE INDEX IF NOT EXISTS alerts_active ON alerts(kind, resolved_at);
CREATE UNIQUE INDEX IF NOT EXISTS idx_alerts_active_kind ON alerts(kind) WHERE resolved_at IS NULL;
"#;

/// v1 → v2: agent identities and scopes, proposals (propose → approve), archive bundles,
/// last-access times for the cold-data score, and an index for per-agent journals.
const V2: &str = r#"
ALTER TABLE files ADD COLUMN atime INTEGER;
ALTER TABLE artifacts ADD COLUMN bundle_id TEXT;
ALTER TABLE artifacts ADD COLUMN bundle_offset INTEGER;
CREATE INDEX IF NOT EXISTS artifacts_bundle ON artifacts(bundle_id);
CREATE INDEX IF NOT EXISTS journal_actor ON journal(actor, id);

-- Many small files packed into one remote object. A member artifact keeps its own content id;
-- its bytes are at [bundle_offset, bundle_offset + size) of the bundle object.
CREATE TABLE IF NOT EXISTS bundles (
  id TEXT PRIMARY KEY,
  content_id TEXT,                   -- BLAKE3 of the packed object, once built
  md5 TEXT,
  size INTEGER NOT NULL DEFAULT 0,
  members INTEGER NOT NULL DEFAULT 0,
  state TEXT NOT NULL,               -- queued | archived | failed
  manifest_key TEXT,
  error TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

-- Agent clients. The token itself is never stored, only its BLAKE3.
CREATE TABLE IF NOT EXISTS agents (
  id TEXT PRIMARY KEY,               -- e.g. claude-code, codex, antigravity
  token_hash TEXT NOT NULL UNIQUE,
  scopes TEXT NOT NULL,              -- JSON array of scope names
  note TEXT,
  created_at INTEGER NOT NULL,
  revoked_at INTEGER,
  last_seen_at INTEGER
);

-- Risky actions proposed by agents or by the policy engine, with their dry run.
CREATE TABLE IF NOT EXISTS proposals (
  id TEXT PRIMARY KEY,
  agent TEXT NOT NULL,
  action TEXT NOT NULL,              -- archive | archive_evict | evict | clean
  items TEXT NOT NULL,               -- JSON array of {path, size, ...}
  bytes INTEGER NOT NULL,            -- bytes the action would reclaim locally
  risk TEXT NOT NULL,
  reason TEXT,
  state TEXT NOT NULL,               -- pending | approved | rejected | executed | failed | expired
  rule TEXT,                         -- auto-approval rule that matched, if any
  decided_by TEXT,
  decided_at INTEGER,
  result TEXT,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS proposals_state ON proposals(state, created_at);
"#;

const SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS kv (key TEXT PRIMARY KEY, value TEXT NOT NULL);

CREATE TABLE IF NOT EXISTS roots (
  id INTEGER PRIMARY KEY,
  path TEXT NOT NULL UNIQUE,
  added_at INTEGER NOT NULL,
  last_scan_at INTEGER,
  scan_gen INTEGER NOT NULL DEFAULT 0
);

-- Every scanned file, plus aggregate rows (kind='dir') for regenerable directories
-- (node_modules, target, venvs) which are tracked as one unit.
CREATE TABLE IF NOT EXISTS files (
  id INTEGER PRIMARY KEY,
  root_id INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
  path TEXT NOT NULL UNIQUE,
  kind TEXT NOT NULL,                -- file | dir
  size INTEGER NOT NULL,             -- logical bytes
  alloc_size INTEGER NOT NULL,       -- allocated bytes (st_blocks*512)
  nlink INTEGER NOT NULL DEFAULT 1,
  dev INTEGER NOT NULL DEFAULT 0,
  ino INTEGER NOT NULL DEFAULT 0,
  mtime INTEGER NOT NULL,
  ctime INTEGER NOT NULL,
  file_count INTEGER NOT NULL DEFAULT 1,
  category TEXT NOT NULL,
  action TEXT NOT NULL,
  reason TEXT NOT NULL,
  project_id INTEGER,
  content_id TEXT,                   -- BLAKE3, only when hashed (dedupe)
  hashed_mtime INTEGER,
  scan_gen INTEGER NOT NULL,
  seen_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS files_root ON files(root_id);
CREATE INDEX IF NOT EXISTS files_size ON files(size DESC);
CREATE INDEX IF NOT EXISTS files_cat ON files(category);
CREATE INDEX IF NOT EXISTS files_cid ON files(content_id);

CREATE TABLE IF NOT EXISTS projects (
  id INTEGER PRIMARY KEY,
  path TEXT NOT NULL UNIQUE,
  kind TEXT NOT NULL,
  size INTEGER NOT NULL DEFAULT 0,
  regenerable_bytes INTEGER NOT NULL DEFAULT 0,
  last_activity INTEGER NOT NULL DEFAULT 0,
  git TEXT,                          -- JSON GitState
  updated_at INTEGER NOT NULL
);

-- Cloud objects, content addressed. A row exists only once the remote bytes were verified.
CREATE TABLE IF NOT EXISTS objects (
  content_id TEXT PRIMARY KEY,
  size INTEGER NOT NULL,
  md5 TEXT NOT NULL,
  backend TEXT NOT NULL,
  remote_key TEXT NOT NULL,
  remote_id TEXT,
  verified_at INTEGER NOT NULL,
  verify_method TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS artifacts (
  id TEXT PRIMARY KEY,               -- random uuid-like hex
  path TEXT NOT NULL,                -- original absolute path
  name TEXT NOT NULL,
  root_id INTEGER,
  project TEXT,
  version INTEGER NOT NULL,
  content_id TEXT NOT NULL,
  md5 TEXT NOT NULL,
  size INTEGER NOT NULL,
  mode INTEGER NOT NULL,
  mtime_ns INTEGER NOT NULL,
  dev INTEGER NOT NULL,
  ino INTEGER NOT NULL,
  ctime_ns INTEGER NOT NULL,
  state TEXT NOT NULL,
  evict_requested INTEGER NOT NULL DEFAULT 0,
  pinned INTEGER NOT NULL DEFAULT 0,
  quarantine_path TEXT,
  quarantined_at INTEGER,
  evicted_at INTEGER,
  manifest_key TEXT,
  error TEXT,
  actor TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  restored_at INTEGER
);
CREATE INDEX IF NOT EXISTS artifacts_path ON artifacts(path);
CREATE INDEX IF NOT EXISTS artifacts_state ON artifacts(state);
CREATE INDEX IF NOT EXISTS artifacts_cid ON artifacts(content_id);

CREATE TABLE IF NOT EXISTS transfers (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,                -- upload | download
  artifact_id TEXT NOT NULL,
  path TEXT NOT NULL,
  bytes_total INTEGER NOT NULL,
  bytes_done INTEGER NOT NULL DEFAULT 0,
  state TEXT NOT NULL,               -- queued | running | paused | done | failed | cancelled | skipped
  attempts INTEGER NOT NULL DEFAULT 0,
  next_attempt_at INTEGER NOT NULL DEFAULT 0,
  worker_pid INTEGER,
  control TEXT,                      -- requested: pause | cancel
  error TEXT,
  dedup INTEGER NOT NULL DEFAULT 0,  -- 1 when no bytes were sent because content already existed
  created_at INTEGER NOT NULL,
  started_at INTEGER,
  updated_at INTEGER NOT NULL,
  finished_at INTEGER
);
CREATE INDEX IF NOT EXISTS transfers_state ON transfers(state, next_attempt_at);

CREATE TABLE IF NOT EXISTS restores (
  id TEXT PRIMARY KEY,
  artifact_id TEXT NOT NULL,
  dest TEXT NOT NULL,
  temp_path TEXT,
  state TEXT NOT NULL,               -- running | done | failed | conflict
  actor TEXT NOT NULL,
  error TEXT,
  started_at INTEGER NOT NULL,
  finished_at INTEGER,
  worker_pid INTEGER
);

CREATE TABLE IF NOT EXISTS cleanups (
  id TEXT PRIMARY KEY,
  path TEXT NOT NULL,
  quarantine_path TEXT NOT NULL,
  size INTEGER NOT NULL,
  category TEXT NOT NULL,
  state TEXT NOT NULL,               -- moving | quarantined | purged | undone
  actor TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  purged_at INTEGER
);

CREATE TABLE IF NOT EXISTS leases (
  id TEXT PRIMARY KEY,
  artifact_id TEXT,
  path TEXT NOT NULL,
  holder TEXT NOT NULL,
  expires_at INTEGER NOT NULL,
  created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS reservations (
  id TEXT PRIMARY KEY,
  holder TEXT NOT NULL,
  bytes INTEGER NOT NULL,
  path TEXT,
  expires_at INTEGER NOT NULL,
  created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS plans (
  id TEXT PRIMARY KEY,
  created_at INTEGER NOT NULL,
  body TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS journal (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  actor TEXT NOT NULL,
  op TEXT NOT NULL,
  path TEXT,
  artifact_id TEXT,
  detail TEXT
);
CREATE INDEX IF NOT EXISTS journal_ts ON journal(ts);

CREATE TABLE IF NOT EXISTS savings (
  day TEXT PRIMARY KEY,              -- YYYY-MM-DD (UTC)
  reclaimed_bytes INTEGER NOT NULL DEFAULT 0
);
"#;

pub fn open(path: &Path) -> Result<Connection> {
    let mut conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(30))?;
    let v = version(&conn)?;
    anyhow::ensure!(v >= 0, "{} has negative schema version {v}; refusing to open. The database was not modified.", path.display());
    anyhow::ensure!(
        v <= SCHEMA_VERSION,
        "{} has schema version {v}, newer than this tier understands ({SCHEMA_VERSION}); install a newer tier. The database was not modified.",
        path.display()
    );
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    migrate(&mut conn, path)?;
    Ok(conn)
}

/// Schema version of an open database: 0 for an empty file, else `kv.schema_version`
/// (a v1 database always has it).
pub fn version(conn: &Connection) -> Result<i64> {
    let has_kv: bool = conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='kv'", [], |r| r.get::<_, i64>(0))? > 0;
    if !has_kv {
        return Ok(0);
    }
    let v: Option<String> = conn.query_row("SELECT value FROM kv WHERE key='schema_version'", [], |r| r.get(0)).optional()?;
    match v {
        Some(v) => v.trim().parse::<i64>().with_context(|| format!("unreadable schema_version {v:?}")),
        // kv exists but no version row: a v1 database created before the row was written.
        None => Ok(1),
    }
}

fn migrate(conn: &mut Connection, path: &Path) -> Result<()> {
    debug_assert_eq!(MIGRATIONS.len() as i64, SCHEMA_VERSION);
    let v = version(conn)?;
    anyhow::ensure!(
        v <= SCHEMA_VERSION,
        "{} has schema version {v}, newer than this tier understands ({SCHEMA_VERSION}); install a newer tier. The database was not modified.",
        path.display()
    );
    if v == SCHEMA_VERSION {
        return Ok(());
    }
    // One migrator at a time across processes (VACUUM INTO cannot run inside a transaction, so
    // the backup needs its own lock); everyone else waits, then sees the new version.
    let lock_path = path.with_extension("db.migrate.lock");
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path)?;
    fs2::FileExt::lock_exclusive(&lock).context("waiting for the migration lock")?;
    let v = version(conn)?;
    if v == SCHEMA_VERSION {
        return Ok(());
    }
    if v >= 1 {
        // Copy before changing anything. VACUUM INTO writes a consistent snapshot even with WAL.
        let bak = path.with_extension(format!("db.v{v}.bak"));
        if !bak.exists() {
            conn.execute("VACUUM INTO ?1", [bak.to_string_lossy()]).with_context(|| format!("backing up the database to {}", bak.display()))?;
        }
    }
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let cur = version(&tx)?; // another process may have migrated while we waited for the lock
    anyhow::ensure!((0..=SCHEMA_VERSION).contains(&cur), "schema version {cur} is invalid or newer than this tier ({SCHEMA_VERSION})");
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(cur as usize) {
        tx.execute_batch(sql).with_context(|| format!("schema migration to v{}", i + 1))?;
        tx.execute("INSERT INTO kv(key,value) VALUES('schema_version', ?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [(i as i64 + 1).to_string()])?;
    }
    tx.commit()?;
    Ok(())
}

/// Integrity check (`PRAGMA quick_check`). Returns Ok(true) when healthy.
pub fn healthy(conn: &Connection) -> Result<bool> {
    let s: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    Ok(s == "ok")
}

pub fn kv_get(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn.query_row("SELECT value FROM kv WHERE key=?1", [key], |r| r.get(0)).optional()?)
}

pub fn kv_set(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute("INSERT INTO kv(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [key, value])?;
    Ok(())
}

/// UTC day string for a unix timestamp (no chrono dependency).
pub fn day_string(ts: i64) -> String {
    let days = ts.div_euclid(86_400);
    // civil_from_days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn add_savings(conn: &Connection, bytes: u64) -> Result<()> {
    let day = day_string(crate::util::now());
    conn.execute(
        "INSERT INTO savings(day, reclaimed_bytes) VALUES(?1, ?2) ON CONFLICT(day) DO UPDATE SET reclaimed_bytes = reclaimed_bytes + excluded.reclaimed_bytes",
        rusqlite::params![day, bytes as i64],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn days() {
        assert_eq!(super::day_string(0), "1970-01-01");
        assert_eq!(super::day_string(1_765_065_600), "2025-12-07");
    }
}
