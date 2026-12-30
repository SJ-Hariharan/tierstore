//! Schema migrations, tested against `tests/fixtures/v1-state.db`: a real database written by the
//! previous release (tier 0.1.0, commit ed56b1d) with two archived files (one quarantined), a
//! lease, scanned files and journal entries.

use rusqlite::Connection;
use std::path::{Path, PathBuf};

fn fixture_copy(dir: &Path) -> PathBuf {
    let p = dir.join("state.db");
    std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/v1-state.db"), &p).unwrap();
    p
}

fn counts(c: &Connection) -> (i64, i64, i64, i64) {
    let q = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    (q("SELECT COUNT(*) FROM artifacts"), q("SELECT COUNT(*) FROM journal"), q("SELECT COUNT(*) FROM leases"), q("SELECT COUNT(*) FROM objects"))
}

#[test]
fn migrates_v1_fixture_preserving_data() {
    let d = tempfile::tempdir().unwrap();
    let p = fixture_copy(d.path());
    let before = counts(&Connection::open(&p).unwrap());
    let states_before: Vec<(String, String)> = {
        let c = Connection::open(&p).unwrap();
        let mut st = c.prepare("SELECT id, state FROM artifacts ORDER BY id").unwrap();
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        v
    };
    assert_eq!(tierstore::db::version(&Connection::open(&p).unwrap()).unwrap(), 1);

    let c = tierstore::db::open(&p).unwrap();
    assert_eq!(tierstore::db::version(&c).unwrap(), tierstore::db::SCHEMA_VERSION);
    assert_eq!(counts(&c), before, "no rows lost");
    let states_after: Vec<(String, String)> = {
        let mut st = c.prepare("SELECT id, state FROM artifacts ORDER BY id").unwrap();
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        v
    };
    assert_eq!(states_after, states_before);
    // New columns and tables exist and old rows read through the current row mapper.
    let a = tierstore::archive::load(&c, &states_after[0].0).unwrap();
    assert!(a.bundle_id.is_none());
    for t in ["bundles", "agents", "proposals", "reproducibles", "annotations", "alerts"] {
        let n: i64 = c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1", [t], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "table {t}");
    }
    c.execute("UPDATE files SET atime = 1", []).unwrap();
    c.execute("UPDATE artifacts SET restore_count = 2, sensitivity = 'normal'", []).unwrap();
    // A pre-migration backup was written next to the database and is still v1.
    let bak = d.path().join("state.db.v1.bak");
    assert!(bak.exists(), "backup missing");
    assert_eq!(tierstore::db::version(&Connection::open(&bak).unwrap()).unwrap(), 1);
    assert_eq!(counts(&Connection::open(&bak).unwrap()), before);
    drop(c);
    // Re-opening is a no-op.
    let c = tierstore::db::open(&p).unwrap();
    assert_eq!(tierstore::db::version(&c).unwrap(), tierstore::db::SCHEMA_VERSION);
    assert!(tierstore::db::healthy(&c).unwrap());
}

#[test]
fn fresh_database_is_created_at_current_version() {
    let d = tempfile::tempdir().unwrap();
    let c = tierstore::db::open(&d.path().join("state.db")).unwrap();
    assert_eq!(tierstore::db::version(&c).unwrap(), tierstore::db::SCHEMA_VERSION);
    assert!(!d.path().join("state.db.v0.bak").exists(), "no backup for an empty database");
}

#[test]
fn newer_database_is_refused_untouched() {
    let d = tempfile::tempdir().unwrap();
    let p = fixture_copy(d.path());
    {
        let c = Connection::open(&p).unwrap();
        c.execute("UPDATE kv SET value='99' WHERE key='schema_version'", []).unwrap();
    }
    let bytes = std::fs::read(&p).unwrap();
    let err = tierstore::db::open(&p).expect_err("must refuse").to_string();
    assert!(err.contains("newer"), "{err}");
    assert_eq!(std::fs::read(&p).unwrap(), bytes, "database modified");
}

#[test]
fn concurrent_openers_migrate_once() {
    let d = tempfile::tempdir().unwrap();
    let p = fixture_copy(d.path());
    let hs: Vec<_> = (0..6)
        .map(|_| {
            let p = p.clone();
            std::thread::spawn(move || tierstore::db::open(&p).map(|c| tierstore::db::version(&c).unwrap()))
        })
        .collect();
    for h in hs {
        assert_eq!(h.join().unwrap().unwrap(), tierstore::db::SCHEMA_VERSION);
    }
}

#[test]
fn engine_opens_v1_data_dir_and_recovers() {
    // A whole v1 data directory (config + db) opens with the current engine.
    let d = tempfile::tempdir().unwrap();
    fixture_copy(d.path());
    let e = tierstore::Engine::open_at(d.path(), "test").unwrap();
    let r = tierstore::recovery::recover(&e).unwrap();
    assert!(r.db_healthy);
}

#[test]
fn migrates_v2_database_to_v3() {
    let d = tempfile::tempdir().unwrap();
    let p = fixture_copy(d.path());
    // First migrate v1 -> v2? Instead build a v2-stamped DB directly from v1 + v2 tables and schema_version='2'.
    {
        let c = Connection::open(&p).unwrap();
        c.execute_batch(
            "ALTER TABLE files ADD COLUMN atime INTEGER;
             ALTER TABLE artifacts ADD COLUMN bundle_id TEXT;
             ALTER TABLE artifacts ADD COLUMN bundle_offset INTEGER;
             CREATE TABLE IF NOT EXISTS bundles (id TEXT PRIMARY KEY, content_id TEXT, md5 TEXT, size INTEGER NOT NULL DEFAULT 0, members INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL, manifest_key TEXT, error TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS agents (id TEXT PRIMARY KEY, token_hash TEXT NOT NULL UNIQUE, scopes TEXT NOT NULL, note TEXT, created_at INTEGER NOT NULL, revoked_at INTEGER, last_seen_at INTEGER);
             CREATE TABLE IF NOT EXISTS proposals (id TEXT PRIMARY KEY, agent TEXT NOT NULL, action TEXT NOT NULL, items TEXT NOT NULL, bytes INTEGER NOT NULL, risk TEXT NOT NULL, reason TEXT, state TEXT NOT NULL, rule TEXT, decided_by TEXT, decided_at INTEGER, result TEXT, created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL);
             UPDATE kv SET value='2' WHERE key='schema_version';",
        )
        .unwrap();
    }
    let before = counts(&Connection::open(&p).unwrap());
    let c = tierstore::db::open(&p).unwrap();
    assert_eq!(tierstore::db::version(&c).unwrap(), tierstore::db::SCHEMA_VERSION);
    assert_eq!(counts(&c), before);
    assert!(d.path().join("state.db.v2.bak").exists(), "v2 backup missing");
    for t in ["reproducibles", "annotations", "alerts"] {
        let n: i64 = c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1", [t], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "table {t}");
    }
}

#[test]
fn migrates_v3_database_to_v4() {
    let d = tempfile::tempdir().unwrap();
    let p = fixture_copy(d.path());
    {
        let c = Connection::open(&p).unwrap();
        c.execute_batch(
            "ALTER TABLE files ADD COLUMN atime INTEGER;
             ALTER TABLE artifacts ADD COLUMN bundle_id TEXT;
             ALTER TABLE artifacts ADD COLUMN bundle_offset INTEGER;
             ALTER TABLE artifacts ADD COLUMN restore_count INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE artifacts ADD COLUMN sensitivity TEXT NOT NULL DEFAULT 'normal';
             CREATE TABLE IF NOT EXISTS bundles (id TEXT PRIMARY KEY, content_id TEXT, md5 TEXT, size INTEGER NOT NULL DEFAULT 0, members INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL, manifest_key TEXT, error TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS agents (id TEXT PRIMARY KEY, token_hash TEXT NOT NULL UNIQUE, scopes TEXT NOT NULL, note TEXT, created_at INTEGER NOT NULL, revoked_at INTEGER, last_seen_at INTEGER);
             CREATE TABLE IF NOT EXISTS proposals (id TEXT PRIMARY KEY, agent TEXT NOT NULL, action TEXT NOT NULL, items TEXT NOT NULL, bytes INTEGER NOT NULL, risk TEXT NOT NULL, reason TEXT, state TEXT NOT NULL, rule TEXT, decided_by TEXT, decided_at INTEGER, result TEXT, created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS reproducibles (id TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE, kind TEXT NOT NULL, category TEXT NOT NULL, recipe TEXT NOT NULL, recipe_argv TEXT NOT NULL DEFAULT '[]', workdir TEXT, inputs TEXT NOT NULL DEFAULT '[]', regen_cost_secs INTEGER NOT NULL DEFAULT 60, size INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL DEFAULT 'present', cleanup_id TEXT, verified_inputs_hash TEXT, source TEXT NOT NULL, note TEXT, last_cleaned_at INTEGER, last_regenerated_at INTEGER, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS annotations (id TEXT PRIMARY KEY, target_type TEXT NOT NULL, target_path TEXT NOT NULL, importance TEXT, sensitivity TEXT, provenance TEXT, summary TEXT, dependencies TEXT NOT NULL DEFAULT '[]', tags TEXT NOT NULL DEFAULT '[]', actor TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, UNIQUE(target_type, target_path));
             CREATE TABLE IF NOT EXISTS alerts (id TEXT PRIMARY KEY, kind TEXT NOT NULL, severity TEXT NOT NULL, message TEXT NOT NULL, next_action TEXT NOT NULL, detail TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, resolved_at INTEGER);
             UPDATE kv SET value='3' WHERE key='schema_version';",
        )
        .unwrap();
    }
    let before = counts(&Connection::open(&p).unwrap());
    let c = tierstore::db::open(&p).unwrap();
    assert_eq!(tierstore::db::version(&c).unwrap(), tierstore::db::SCHEMA_VERSION);
    assert_eq!(counts(&c), before);
    assert!(d.path().join("state.db.v3.bak").exists(), "v3 backup missing");
    for t in ["drive_nodes", "chunks", "digests", "memories", "search_fts", "memory_links", "search_trigram"] {
        let n: i64 = c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1", [t], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "table {t}");
    }
    c.execute("UPDATE objects SET compression='none', stored_size=0", []).unwrap();
    c.execute("UPDATE transfers SET resume_uri=NULL", []).unwrap();
}

#[test]
fn migrates_v4_database_to_v5() {
    let d = tempfile::tempdir().unwrap();
    let p = fixture_copy(d.path());
    {
        let c = Connection::open(&p).unwrap();
        c.execute_batch(
            "ALTER TABLE files ADD COLUMN atime INTEGER;
             ALTER TABLE artifacts ADD COLUMN bundle_id TEXT;
             ALTER TABLE artifacts ADD COLUMN bundle_offset INTEGER;
             ALTER TABLE artifacts ADD COLUMN restore_count INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE artifacts ADD COLUMN sensitivity TEXT NOT NULL DEFAULT 'normal';
             ALTER TABLE objects ADD COLUMN compression TEXT NOT NULL DEFAULT 'none';
             ALTER TABLE objects ADD COLUMN stored_size INTEGER;
             ALTER TABLE objects ADD COLUMN chunks_json TEXT;
             ALTER TABLE transfers ADD COLUMN resume_uri TEXT;
             CREATE TABLE IF NOT EXISTS bundles (id TEXT PRIMARY KEY, content_id TEXT, md5 TEXT, size INTEGER NOT NULL DEFAULT 0, members INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL, manifest_key TEXT, error TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS agents (id TEXT PRIMARY KEY, token_hash TEXT NOT NULL UNIQUE, scopes TEXT NOT NULL, note TEXT, created_at INTEGER NOT NULL, revoked_at INTEGER, last_seen_at INTEGER);
             CREATE TABLE IF NOT EXISTS proposals (id TEXT PRIMARY KEY, agent TEXT NOT NULL, action TEXT NOT NULL, items TEXT NOT NULL, bytes INTEGER NOT NULL, risk TEXT NOT NULL, reason TEXT, state TEXT NOT NULL, rule TEXT, decided_by TEXT, decided_at INTEGER, result TEXT, created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS reproducibles (id TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE, kind TEXT NOT NULL, category TEXT NOT NULL, recipe TEXT NOT NULL, recipe_argv TEXT NOT NULL DEFAULT '[]', workdir TEXT, inputs TEXT NOT NULL DEFAULT '[]', regen_cost_secs INTEGER NOT NULL DEFAULT 60, size INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL DEFAULT 'present', cleanup_id TEXT, verified_inputs_hash TEXT, source TEXT NOT NULL, note TEXT, last_cleaned_at INTEGER, last_regenerated_at INTEGER, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS annotations (id TEXT PRIMARY KEY, target_type TEXT NOT NULL, target_path TEXT NOT NULL, importance TEXT, sensitivity TEXT, provenance TEXT, summary TEXT, dependencies TEXT NOT NULL DEFAULT '[]', tags TEXT NOT NULL DEFAULT '[]', actor TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, UNIQUE(target_type, target_path));
             CREATE TABLE IF NOT EXISTS alerts (id TEXT PRIMARY KEY, kind TEXT NOT NULL, severity TEXT NOT NULL, message TEXT NOT NULL, next_action TEXT NOT NULL, detail TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, resolved_at INTEGER);
             CREATE TABLE IF NOT EXISTS drive_nodes (remote_root TEXT NOT NULL, key_path TEXT NOT NULL, file_id TEXT NOT NULL, is_dir INTEGER NOT NULL, md5 TEXT, size INTEGER, updated_at INTEGER NOT NULL, PRIMARY KEY(remote_root, key_path));
             CREATE TABLE IF NOT EXISTS chunks (chunk_id TEXT PRIMARY KEY, remote_key TEXT NOT NULL, raw_size INTEGER NOT NULL, stored_size INTEGER NOT NULL, compression TEXT NOT NULL, md5 TEXT, verified_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS digests (path TEXT PRIMARY KEY, kind TEXT NOT NULL, project TEXT, title TEXT, summary TEXT NOT NULL, metadata_json TEXT NOT NULL DEFAULT '{}', content_hash TEXT, updated_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS memories (id TEXT PRIMARY KEY, kind TEXT NOT NULL, project TEXT, title TEXT NOT NULL, content TEXT NOT NULL, tags TEXT NOT NULL DEFAULT '[]', paths TEXT NOT NULL DEFAULT '[]', actor TEXT NOT NULL, confidence REAL NOT NULL DEFAULT 1.0, pinned INTEGER NOT NULL DEFAULT 0, expires_at INTEGER, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
             CREATE VIRTUAL TABLE IF NOT EXISTS search_fts USING fts5(entity_type UNINDEXED, entity_id UNINDEXED, project, path, title, body, tags, tokenize='porter unicode61');
             UPDATE kv SET value='4' WHERE key='schema_version';",
        )
        .unwrap();
    }
    let before = counts(&Connection::open(&p).unwrap());
    let c = tierstore::db::open(&p).unwrap();
    assert_eq!(tierstore::db::version(&c).unwrap(), 5);
    assert_eq!(counts(&c), before);
    assert!(d.path().join("state.db.v4.bak").exists(), "v4 backup missing");
    for t in ["memory_links", "search_trigram"] {
        let n: i64 = c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1", [t], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "table {t}");
    }
    c.execute("UPDATE memories SET superseded_by=NULL", []).unwrap();
}
