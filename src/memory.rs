//! Unified SQLite FTS5 BM25 agent memory across episodic memories, zero-LLM content digests,
//! archived cloud artifacts, and reproducible build/cache outputs.

use crate::engine::Engine;
use crate::inspect::DigestRecord;
use crate::util::now;
use anyhow::Result;
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;

#[derive(Debug, Clone, Serialize)]
pub struct MemoryEntry {
    pub id: String,
    pub kind: String,
    pub project: Option<String>,
    pub title: String,
    pub content: String,
    pub tags: Vec<String>,
    pub paths: Vec<String>,
    pub actor: String,
    pub pinned: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

pub struct RememberInput<'a> {
    pub kind: &'a str,
    pub title: &'a str,
    pub content: &'a str,
    pub project: Option<&'a str>,
    pub tags: &'a [String],
    pub paths: &'a [String],
    pub pinned: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecallHit {
    pub entity_type: String,
    pub entity_id: String,
    pub project: String,
    pub path: String,
    pub title: String,
    pub snippet: String,
    pub tags: String,
    pub score: f64,
    pub meta: Value,
}

pub fn remember(e: &Engine, inp: RememberInput<'_>) -> Result<MemoryEntry> {
    let valid_kind = match inp.kind {
        "fact" | "decision" | "note" | "lineage" | "preference" => inp.kind,
        _ => "note",
    };
    let id = crate::util::rand_id();
    let ts = now();
    let tags_json = serde_json::to_string(inp.tags)?;
    let paths_json = serde_json::to_string(inp.paths)?;
    let entry = MemoryEntry {
        id: id.clone(),
        kind: valid_kind.to_string(),
        project: inp.project.map(String::from),
        title: inp.title.to_string(),
        content: inp.content.to_string(),
        tags: inp.tags.to_vec(),
        paths: inp.paths.to_vec(),
        actor: e.actor.clone(),
        pinned: inp.pinned,
        created_at: ts,
        updated_at: ts,
    };
    {
        let db = e.db();
        db.execute(
            "INSERT INTO memories(id, kind, project, title, content, tags, paths, actor, confidence, pinned, created_at, updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,1.0,?9,?10,?10)",
            params![entry.id, entry.kind, entry.project, entry.title, entry.content, tags_json, paths_json, entry.actor, entry.pinned as i64, ts,],
        )?;
        upsert_fts(&db, "memory", &entry.id, entry.project.as_deref().unwrap_or(""), &inp.paths.join(" "), &entry.title, &entry.content, &inp.tags.join(" "))?;
        crate::journal::log(
            &db,
            &e.actor,
            "remember",
            inp.paths.first().map(|s| s.as_str()),
            Some(&entry.id),
            json!({"kind": valid_kind, "title": entry.title}),
        )?;
    }
    if let Some(proj) = inp.project {
        let p = std::fs::canonicalize(proj).unwrap_or_else(|_| Path::new(proj).to_path_buf());
        if let Some(root) = e.guard.root_of(&p) {
            let _ = write_root_memory_md(e, root);
        }
    }
    Ok(entry)
}

pub fn forget(e: &Engine, id: &str) -> Result<bool> {
    let db = e.db();
    let n = db.execute("DELETE FROM memories WHERE id=?1", [id])?;
    db.execute("DELETE FROM search_fts WHERE entity_type='memory' AND entity_id=?1", [id])?;
    if n > 0 {
        crate::journal::log(&db, &e.actor, "forget", None, Some(id), json!({}))?;
    }
    Ok(n > 0)
}

pub fn list_memories(e: &Engine, project: Option<&str>, limit: i64) -> Result<Vec<MemoryEntry>> {
    let db = e.db();
    let mut out = Vec::new();
    let sql = if project.is_some() {
        "SELECT id, kind, project, title, content, tags, paths, actor, pinned, created_at, updated_at
         FROM memories WHERE project=?1 ORDER BY pinned DESC, updated_at DESC LIMIT ?2"
    } else {
        "SELECT id, kind, project, title, content, tags, paths, actor, pinned, created_at, updated_at
         FROM memories ORDER BY pinned DESC, updated_at DESC LIMIT ?1"
    };
    let mut st = db.prepare(sql)?;
    let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<MemoryEntry> {
        let tags_s: String = r.get(5)?;
        let paths_s: String = r.get(6)?;
        Ok(MemoryEntry {
            id: r.get(0)?,
            kind: r.get(1)?,
            project: r.get(2)?,
            title: r.get(3)?,
            content: r.get(4)?,
            tags: serde_json::from_str(&tags_s).unwrap_or_default(),
            paths: serde_json::from_str(&paths_s).unwrap_or_default(),
            actor: r.get(7)?,
            pinned: r.get::<_, i64>(8)? != 0,
            created_at: r.get(9)?,
            updated_at: r.get(10)?,
        })
    };
    let rows =
        if let Some(p) = project { st.query_map(params![p, limit.clamp(1, 200)], map_row)? } else { st.query_map(params![limit.clamp(1, 200)], map_row)? };
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub fn index_digest(e: &Engine, d: &DigestRecord) -> Result<()> {
    let db = e.db();
    let tags = d.kind.clone();
    upsert_fts(&db, "digest", &d.path, d.project.as_deref().unwrap_or(""), &d.path, d.title.as_deref().unwrap_or(&d.kind), &d.summary, &tags)
}

#[allow(clippy::too_many_arguments)]
pub fn index_artifact(e: &Engine, artifact_id: &str, path: &str, name: &str, project: Option<&str>, state: &str, size: u64, tags: &[String]) -> Result<()> {
    let db = e.db();
    let body = format!("{state} artifact {} ({name})", crate::util::human_bytes(size));
    upsert_fts(&db, "artifact", artifact_id, project.unwrap_or(""), path, name, &body, &tags.join(" "))
}

pub fn index_reproducible(e: &Engine, id: &str, path: &str, category: &str, state: &str, recipe: &str, note: Option<&str>) -> Result<()> {
    let db = e.db();
    let proj = Path::new(path).parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
    let body = format!("{category} {state} rebuild: {recipe} {}", note.unwrap_or(""));
    upsert_fts(&db, "reproducible", id, &proj, path, category, &body, category)
}

/// Sanitize natural-language queries into safe FTS5 prefix terms joined with OR/AND.
pub fn fts_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(|t| t.trim().trim_matches('-'))
        .filter(|t| !t.is_empty())
        .take(12)
        .map(|t| format!("\"{}\"*", t.replace('"', "")))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" OR "))
    }
}

pub fn recall(e: &Engine, query: &str, project: Option<&str>, entity_type: Option<&str>, limit: usize) -> Result<Vec<RecallHit>> {
    let limit = limit.clamp(1, 50) as i64;
    let db = e.db();
    let mut hits = Vec::new();
    if let Some(mq) = fts_query(query) {
        let sql = "SELECT entity_type, entity_id, project, path, title, body, tags, bm25(search_fts) AS rank
                   FROM search_fts
                   WHERE search_fts MATCH ?1
                     AND (?2 IS NULL OR project = ?2 OR path LIKE ?2 || '%')
                     AND (?3 IS NULL OR entity_type = ?3)
                   ORDER BY rank LIMIT ?4";
        if let Ok(mut st) = db.prepare(sql) {
            if let Ok(rows) = st.query_map(params![mq, project, entity_type, limit], |r| {
                Ok(RecallHit {
                    entity_type: r.get(0)?,
                    entity_id: r.get(1)?,
                    project: r.get(2)?,
                    path: r.get(3)?,
                    title: r.get(4)?,
                    snippet: r.get(5)?,
                    tags: r.get(6)?,
                    score: -r.get::<_, f64>(7)?,
                    meta: json!({}),
                })
            }) {
                for r in rows.flatten() {
                    hits.push(r);
                }
            }
        }
    }
    if hits.is_empty() && !query.trim().is_empty() {
        let like = format!("%{}%", crate::scan::like_escape(query.trim()));
        let mut st = db.prepare(
            "SELECT entity_type, entity_id, project, path, title, body, tags
             FROM search_fts
             WHERE (title LIKE ?1 ESCAPE '\\' OR body LIKE ?1 ESCAPE '\\' OR path LIKE ?1 ESCAPE '\\' OR tags LIKE ?1 ESCAPE '\\')
               AND (?2 IS NULL OR project = ?2 OR path LIKE ?2 || '%')
               AND (?3 IS NULL OR entity_type = ?3)
             LIMIT ?4",
        )?;
        for r in st.query_map(params![like, project, entity_type, limit], |r| {
            Ok(RecallHit {
                entity_type: r.get(0)?,
                entity_id: r.get(1)?,
                project: r.get(2)?,
                path: r.get(3)?,
                title: r.get(4)?,
                snippet: r.get(5)?,
                tags: r.get(6)?,
                score: 0.1,
                meta: json!({}),
            })
        })? {
            hits.push(r?);
        }
    }
    // Enrich with live state from backing tables.
    for h in &mut hits {
        match h.entity_type.as_str() {
            "artifact" => {
                if let Ok((st, sz)) =
                    db.query_row("SELECT state, size FROM artifacts WHERE id=?1", [&h.entity_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                {
                    let avail = match st.as_str() {
                        "evicted" => "cloud_only",
                        "quarantined" => "quarantined_local",
                        "archived" | "restored" => "on_disk",
                        _ => st.as_str(),
                    };
                    h.meta = json!({"state": st, "availability": avail, "size": sz});
                }
            }
            "reproducible" => {
                if let Ok((st, recipe)) = db
                    .query_row("SELECT state, recipe FROM reproducibles WHERE id=?1", [&h.entity_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                {
                    h.meta = json!({"state": st, "recipe": recipe});
                }
            }
            "memory" => {
                if let Ok((kind, pinned)) =
                    db.query_row("SELECT kind, pinned FROM memories WHERE id=?1", [&h.entity_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0)))
                {
                    h.meta = json!({"kind": kind, "pinned": pinned});
                }
            }
            "digest" => {
                if let Ok(kind) = db.query_row("SELECT kind FROM digests WHERE path=?1", [&h.entity_id], |r| r.get::<_, String>(0)) {
                    h.meta = json!({"kind": kind});
                }
            }
            _ => {}
        }
    }
    Ok(hits)
}

pub fn rebuild_fts(e: &Engine) -> Result<usize> {
    let db = e.db();
    db.execute("DELETE FROM search_fts", [])?;
    let mut count = 0usize;
    {
        let mut st = db.prepare("SELECT id, COALESCE(project,''), paths, title, content, tags FROM memories")?;
        let rows: Vec<(String, String, String, String, String, String)> =
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<Result<_, _>>()?;
        for (id, proj, paths_s, title, content, tags_s) in rows {
            let paths: Vec<String> = serde_json::from_str(&paths_s).unwrap_or_default();
            let tags: Vec<String> = serde_json::from_str(&tags_s).unwrap_or_default();
            db.execute(
                "INSERT INTO search_fts(entity_type, entity_id, project, path, title, body, tags) VALUES('memory',?1,?2,?3,?4,?5,?6)",
                params![id, proj, paths.join(" "), title, content, tags.join(" ")],
            )?;
            count += 1;
        }
    }
    {
        let mut st = db.prepare("SELECT path, kind, COALESCE(project,''), COALESCE(title, kind), summary FROM digests")?;
        let rows: Vec<(String, String, String, String, String)> =
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<_, _>>()?;
        for (path, kind, proj, title, summary) in rows {
            db.execute(
                "INSERT INTO search_fts(entity_type, entity_id, project, path, title, body, tags) VALUES('digest',?1,?2,?3,?4,?5,?6)",
                params![path, proj, path, title, summary, kind],
            )?;
            count += 1;
        }
    }
    {
        let mut st = db.prepare(
            "SELECT id, path, name, COALESCE(project,''), state, size FROM artifacts WHERE state IN ('archived','quarantined','evicted','restored')",
        )?;
        let rows: Vec<(String, String, String, String, String, i64)> =
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<Result<_, _>>()?;
        for (id, path, name, proj, state, sz) in rows {
            let body = format!("{state} artifact {} ({name})", crate::util::human_bytes(sz as u64));
            db.execute(
                "INSERT INTO search_fts(entity_type, entity_id, project, path, title, body, tags) VALUES('artifact',?1,?2,?3,?4,?5,?6)",
                params![id, proj, path, name, body, state],
            )?;
            count += 1;
        }
    }
    {
        let mut st = db.prepare("SELECT id, path, category, state, recipe, COALESCE(note,'') FROM reproducibles")?;
        let rows: Vec<(String, String, String, String, String, String)> =
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<Result<_, _>>()?;
        for (id, path, cat, state, recipe, note) in rows {
            let proj = Path::new(&path).parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
            let body = format!("{cat} {state} rebuild: {recipe} {note}");
            db.execute(
                "INSERT INTO search_fts(entity_type, entity_id, project, path, title, body, tags) VALUES('reproducible',?1,?2,?3,?4,?5,?6)",
                params![id, proj, path, cat, body, cat],
            )?;
            count += 1;
        }
    }
    Ok(count)
}

/// Writes a concise local memory index under `<root>/.tierstore/MEMORY.md` (never modifies repo source trees).
pub fn write_root_memory_md(e: &Engine, root: &Path) -> Result<()> {
    let ts_dir = root.join(".tierstore");
    std::fs::create_dir_all(&ts_dir)?;
    let mem_path = ts_dir.join("MEMORY.md");
    let root_s = root.to_string_lossy().to_string();
    let mut lines = vec![format!("# Tierstore Memory — {root_s}\n")];
    let db = e.db();
    {
        let mut st = db.prepare(
            "SELECT kind, title, content, pinned FROM memories WHERE project IS NULL OR project LIKE ?1 || '%' ORDER BY pinned DESC, updated_at DESC LIMIT 30",
        )?;
        let rows: Vec<(String, String, String, i64)> =
            st.query_map([&root_s], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_, _>>()?;
        if !rows.is_empty() {
            lines.push("## Memories\n".into());
            for (kind, title, content, pinned) in rows {
                let pin = if pinned != 0 { " [pinned]" } else { "" };
                lines.push(format!("- **{title}** ({kind}{pin}): {}", content.lines().next().unwrap_or("")));
            }
            lines.push(String::new());
        }
    }
    {
        let mut st = db.prepare("SELECT path, kind, summary FROM digests WHERE path LIKE ?1 || '%' ORDER BY updated_at DESC LIMIT 25")?;
        let rows: Vec<(String, String, String)> = st.query_map([&root_s], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
        if !rows.is_empty() {
            lines.push("## Content Digests\n".into());
            for (path, kind, summary) in rows {
                lines.push(format!("- `{path}` ({kind}): {summary}"));
            }
            lines.push(String::new());
        }
    }
    crate::fsutil::write_atomic(&mem_path, lines.join("\n").as_bytes(), 0o600)?;
    Ok(())
}

/// Compact (<15 line) workspace + memory summary for SessionStart hooks and MCP resources.
pub fn compact_workspace_summary(e: &Engine, cwd: Option<&Path>) -> Result<String> {
    let db = e.db();
    let evicted_cnt: i64 = db.query_row("SELECT COUNT(*) FROM artifacts WHERE state='evicted'", [], |r| r.get(0)).unwrap_or(0);
    let evicted_bytes: i64 = db.query_row("SELECT COALESCE(SUM(size),0) FROM artifacts WHERE state='evicted'", [], |r| r.get(0)).unwrap_or(0);
    let quar_cnt: i64 = db.query_row("SELECT COUNT(*) FROM artifacts WHERE state='quarantined'", [], |r| r.get(0)).unwrap_or(0);
    let mem_cnt: i64 = db.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0)).unwrap_or(0);
    let dig_cnt: i64 = db.query_row("SELECT COUNT(*) FROM digests", [], |r| r.get(0)).unwrap_or(0);
    let mut lines = vec![format!(
        "Tierstore v2: backend={} | auto={} | cloud_only={evicted_cnt} ({}) | quarantined={quar_cnt} | memories={mem_cnt} | digests={dig_cnt}",
        e.cfg.backend.kind,
        if e.cfg.automation.enabled { "on" } else { "off" },
        crate::util::human_bytes(evicted_bytes as u64)
    )];
    if let Some(dir) = cwd {
        let ds = dir.to_string_lossy().to_string();
        let mut st = db.prepare(
            "SELECT title, kind FROM memories WHERE project LIKE ?1 || '%' OR paths LIKE '%' || ?1 || '%' ORDER BY pinned DESC, updated_at DESC LIMIT 4",
        )?;
        let mems: Vec<(String, String)> = st.query_map([&ds], |r| Ok((r.get(0)?, r.get(1)?))).ok().map(|it| it.flatten().collect()).unwrap_or_default();
        for (t, k) in mems {
            lines.push(format!("- mem[{k}]: {t}"));
        }
        let mut st2 =
            db.prepare("SELECT name, state, size FROM artifacts WHERE path LIKE ?1 || '%' AND state IN ('evicted','quarantined') ORDER BY size DESC LIMIT 4")?;
        let arts: Vec<(String, String, i64)> =
            st2.query_map([&ds], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ok().map(|it| it.flatten().collect()).unwrap_or_default();
        for (n, s, sz) in arts {
            lines.push(format!("- {s}: {n} ({})", crate::util::human_bytes(sz as u64)));
        }
    }
    Ok(lines.join("\n"))
}

#[allow(clippy::too_many_arguments)]
fn upsert_fts(db: &Connection, entity_type: &str, entity_id: &str, project: &str, path: &str, title: &str, body: &str, tags: &str) -> Result<()> {
    db.execute("DELETE FROM search_fts WHERE entity_type=?1 AND entity_id=?2", params![entity_type, entity_id])?;
    db.execute(
        "INSERT INTO search_fts(entity_type, entity_id, project, path, title, body, tags) VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![entity_type, entity_id, project, path, title, body, tags],
    )?;
    Ok(())
}
