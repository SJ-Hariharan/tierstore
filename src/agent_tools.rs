//! The agent-first MCP tools: usage views, path state, ensure_local, proposals, undo, journal.
//! Responses are compact JSON objects with stable keys (documented in docs/MCP.md).

use crate::access::Identity;
use crate::archive;
use crate::engine::Engine;
use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn schema(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required, "additionalProperties": false})
}

pub fn tool_list() -> Vec<Value> {
    let path = json!({"type": "string", "description": "absolute path inside a managed root"});
    let paths = json!({"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 500, "description": "absolute paths (files or directories)"});
    let str_arr = json!({"type": "array", "items": {"type": "string"}, "maxItems": 200});
    let aid = json!({"type": "string", "description": "artifact id (32 hex chars)"});
    let limit = json!({"type": "integer", "minimum": 1, "maximum": 200});
    let ro = json!({"readOnlyHint": true, "openWorldHint": false});
    vec![
        json!({"name": "disk_usage", "description": "Disk usage tree of a managed directory from the last scan: children sorted by allocated bytes. Without `path`, each managed root.", "inputSchema": schema(json!({"path": path, "depth": {"type": "integer", "minimum": 1, "maximum": 3}, "limit": limit}), &[]), "annotations": ro}),
        json!({"name": "space_report", "description": "What is using space: categories, biggest directories and files, archived-but-still-local bytes, quarantine, regenerable build/dependency directories, and caches outside the managed roots (suggestions with their own cleanup commands; tierstore never deletes them).", "inputSchema": schema(json!({}), &[]), "annotations": ro}),
        json!({"name": "cold_candidates", "description": "Multi-factor ranked storage candidates under managed roots (reproducible builds/caches, archived files ready to evict, cold unarchived files), accounting for active projects, restore thrashing, sensitivity, and upload/regen costs. Use with propose_action.", "inputSchema": schema(json!({"limit": limit}), &[]), "annotations": ro}),
        json!({"name": "drive_usage", "description": "Cloud usage and quota: provider total/free, bytes tierstore holds, the configured cloud budget and keep-free reserve, and the remaining headroom.", "inputSchema": schema(json!({"refresh": {"type": "boolean"}}), &[]), "annotations": ro}),
        json!({"name": "path_state", "description": "Where each path's bytes are now: on_disk | quarantined_local | cloud_only | unavailable | not_archived | not_managed, plus protection, pins, leases, versions and what to do next.", "inputSchema": schema(json!({"paths": paths}), &["paths"]), "annotations": ro}),
        json!({"name": "ensure_local", "description": "Call before reading files that may be archived. Restores any evicted or quarantined file (or every one under a directory), verifies it, and leases it for this session so it is not evicted while you work. Blocks up to wait_seconds; call again if some are still in_progress.", "inputSchema": schema(json!({"paths": paths, "lease_minutes": {"type": "integer", "minimum": 1, "maximum": 10080}, "wait_seconds": {"type": "integer", "minimum": 0, "maximum": 900}}), &["paths"]), "annotations": {"destructiveHint": false, "idempotentHint": true}}),
        json!({"name": "propose_action", "description": "Propose archive (copy only), archive_evict, evict, or clean (reproducible outputs/dirs into quarantine) for files or directories. Returns a dry run (files, bytes reclaimed, bytes uploaded, risk note, ineligible items with reasons). A policy rule may approve it at once; otherwise the user approves it (`tier approvals`).", "inputSchema": schema(json!({"action": {"type": "string", "enum": ["archive", "archive_evict", "evict", "clean"]}, "paths": paths, "reason": {"type": "string", "maxLength": 500}}), &["action", "paths"]), "annotations": {"destructiveHint": false}}),
        json!({"name": "proposal_status", "description": "State of one proposal: pending | approved | rejected | executed | failed | expired, with per-file results once executed.", "inputSchema": schema(json!({"proposal_id": {"type": "string", "maxLength": 64}}), &["proposal_id"]), "annotations": ro}),
        json!({"name": "list_proposals", "description": "Recent proposals (newest first).", "inputSchema": schema(json!({"state": {"type": "string", "enum": ["pending", "approved", "rejected", "executed", "failed", "expired"]}, "mine": {"type": "boolean"}, "limit": limit}), &[]), "annotations": ro}),
        json!({"name": "undo_eviction", "description": "Undo an eviction: put the file back at its original path (from quarantine instantly, or downloaded and verified). Never overwrites a different file.", "inputSchema": schema(json!({"artifact_id": aid, "path": path}), &[]), "annotations": {"destructiveHint": false, "idempotentHint": true}}),
        json!({"name": "my_journal", "description": "This agent's own audit journal (newest first).", "inputSchema": schema(json!({"limit": limit}), &[]), "annotations": ro}),
        json!({"name": "evict_file", "description": "Evict one archived file directly (needs the `evict` scope and mcp.allow_evict). The cloud copy is re-verified first; the local copy goes to quarantine for the grace period. Prefer propose_action.", "inputSchema": schema(json!({"artifact_id": aid, "path": path}), &[]), "annotations": {"destructiveHint": true}}),
        json!({"name": "project_context", "description": "Persistent project storage summary: local vs cloud-only vs quarantined vs reproducible tiers, active holds, annotations/provenance, recent cross-agent decisions, and top optimization candidates.", "inputSchema": schema(json!({"path": path}), &["path"]), "annotations": ro}),
        json!({"name": "explain_path", "description": "Explain why a path is classified/scored the way it is, its current tier, reproducibility recipe, annotations, and chronological decision history across all agents.", "inputSchema": schema(json!({"path": path}), &["path"]), "annotations": ro}),
        json!({"name": "optimize_project", "description": "Compute a multi-factor storage optimization plan for a project grouped into zero-upload reproducible cleanups, verified evictions, and cold archival, with ready-to-propose actions.", "inputSchema": schema(json!({"path": path, "limit": limit}), &["path"]), "annotations": ro}),
        json!({"name": "annotate_path", "description": "Record importance (critical|high|normal|low|disposable), sensitivity (normal|local_only|authoritative), provenance, summary, dependencies, or tags for a path or project. local_only prevents cloud upload; critical prevents eviction/cleaning.", "inputSchema": schema(json!({"target_type": {"type": "string", "enum": ["file", "project", "artifact", "reproducible"]}, "path": path, "importance": {"type": "string", "enum": ["critical", "high", "normal", "low", "disposable"]}, "sensitivity": {"type": "string", "enum": ["normal", "local_only", "authoritative"]}, "provenance": {"type": "string", "maxLength": 1000}, "summary": {"type": "string", "maxLength": 1000}, "dependencies": str_arr, "tags": str_arr}), &["target_type", "path"]), "annotations": {"destructiveHint": false, "idempotentHint": true}}),
        json!({"name": "register_reproducible", "description": "Register a reproducible file or directory with its argv build/regen recipe (no shell), working directory, and input dependencies so it can be safely cleaned into quarantine and regenerated later.", "inputSchema": schema(json!({"path": path, "category": {"type": "string", "maxLength": 64}, "recipe_argv": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 64}, "recipe": {"type": "string", "maxLength": 500}, "workdir": path, "inputs": str_arr, "regen_cost_secs": {"type": "integer", "minimum": 1, "maximum": 86400}, "note": {"type": "string", "maxLength": 500}}), &["path", "recipe_argv"]), "annotations": {"destructiveHint": false, "idempotentHint": true}}),
        json!({"name": "list_reproducibles", "description": "List auto-detected and registered reproducible outputs and their regeneration recipes/states.", "inputSchema": schema(json!({"project": path, "state": {"type": "string", "enum": ["present", "quarantined", "cleaned", "regenerating", "failed"]}, "limit": limit}), &[]), "annotations": ro}),
        json!({"name": "regenerate_artifact", "description": "Inspect or regenerate a cleaned/quarantined reproducible output. Restores from quarantine if still there; restores missing archived inputs if restore_inputs=true; execute=true requires mcp.allow_regenerate=true and the `regenerate` scope.", "inputSchema": schema(json!({"id_or_path": {"type": "string", "maxLength": 4096}, "execute": {"type": "boolean"}, "restore_inputs": {"type": "boolean"}, "timeout_seconds": {"type": "integer", "minimum": 5, "maximum": 1800}}), &["id_or_path"]), "annotations": {"destructiveHint": false, "idempotentHint": true}}),
        json!({"name": "storage_history", "description": "Cross-agent audit journal of storage decisions, filtered optionally by path prefix, actor, or operation.", "inputSchema": schema(json!({"path": path, "actor": {"type": "string", "maxLength": 64}, "op": {"type": "string", "maxLength": 64}, "limit": limit}), &[]), "annotations": ro}),
        json!({"name": "remember", "description": "Store a persistent cross-agent memory (fact, decision, note, lineage, preference) indexed with SQLite FTS5 BM25.", "inputSchema": schema(json!({"kind": {"type": "string", "enum": ["fact", "decision", "note", "lineage", "preference"]}, "title": {"type": "string", "maxLength": 200}, "content": {"type": "string", "maxLength": 4000}, "project": path, "tags": str_arr, "paths": str_arr, "pinned": {"type": "boolean"}}), &["title", "content"]), "annotations": {"destructiveHint": false, "idempotentHint": true}}),
        json!({"name": "recall", "description": "Search memories, zero-LLM content digests (GGUF, Safetensors, CSV/JSONL/Parquet, Markdown, projects), archived cloud artifacts, and reproducible outputs using FTS5 BM25.", "inputSchema": schema(json!({"query": {"type": "string", "maxLength": 512}, "project": path, "entity_type": {"type": "string", "enum": ["memory", "digest", "artifact", "reproducible"]}, "limit": limit}), &["query"]), "annotations": ro}),
        json!({"name": "forget", "description": "Delete a stored episodic memory by id.", "inputSchema": schema(json!({"id": {"type": "string", "maxLength": 64}}), &["id"]), "annotations": {"destructiveHint": false, "idempotentHint": true}}),
        json!({"name": "inspect_artifact", "description": "Return (or extract with zero LLM calls) a structured content digest for a model file (GGUF/Safetensors), dataset (CSV/TSV/JSONL/Parquet), document, or project directory.", "inputSchema": schema(json!({"path": path, "refresh": {"type": "boolean"}}), &["path"]), "annotations": ro}),
    ]
}

fn s<'a>(a: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    a.get(k).and_then(|v| v.as_str())
}
fn n(a: &Map<String, Value>, k: &str) -> Option<i64> {
    a.get(k).and_then(|v| v.as_i64())
}
fn paths(a: &Map<String, Value>) -> Result<Vec<PathBuf>> {
    a.get("paths").and_then(|v| v.as_array()).context("paths required")?.iter().map(|x| crate::paths::parse_untrusted(x.as_str().unwrap_or(""))).collect()
}

fn artifact_arg(e: &Engine, a: &Map<String, Value>) -> Result<archive::Artifact> {
    if let Some(id) = s(a, "artifact_id") {
        anyhow::ensure!(id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit()), "invalid artifact_id");
        return archive::load(&e.db(), id);
    }
    let p = crate::paths::parse_untrusted(s(a, "path").context("artifact_id or path is required")?)?;
    archive::resolve(&e.db(), &p.to_string_lossy(), None)
}

/// Handle the tools defined here; None for any other tool.
pub fn call(e: &Arc<Engine>, ident: &Identity, leases: &Arc<Mutex<Vec<String>>>, name: &str, a: &Map<String, Value>) -> Result<Option<Value>> {
    let limit = n(a, "limit").unwrap_or(20).clamp(1, 200) as usize;
    let v = match name {
        "disk_usage" => disk_usage(e, s(a, "path"), n(a, "depth").unwrap_or(1) as usize, limit)?,
        "space_report" => space_report(e)?,
        "cold_candidates" => json!({"candidates": crate::policy::cold_candidates(e, limit)?}),
        "drive_usage" => {
            if a.get("refresh").and_then(|v| v.as_bool()).unwrap_or(false) {
                let _ = crate::status::refresh_cloud_status(e);
            }
            let b = crate::status::budgets_json(e)?;
            json!({"cloud": b["cloud"], "backend": crate::status::cloud_status(e, 600)})
        }
        "path_state" => json!({"paths": paths(a)?.iter().map(|p| path_state(e, p)).collect::<Vec<_>>()}),
        "ensure_local" => ensure_local(e, leases, &paths(a)?, n(a, "lease_minutes"), n(a, "wait_seconds").unwrap_or(120).clamp(0, 900) as u64)?,
        "propose_action" => {
            let p = crate::proposals::propose(e, ident, s(a, "action").unwrap_or(""), &paths(a)?, s(a, "reason"))?;
            if p.state == "executed" {
                spawn_drain(e);
            }
            proposal_json(&p, 50)
        }
        "proposal_status" => proposal_json(&crate::proposals::get(e, s(a, "proposal_id").unwrap_or(""))?, 200),
        "list_proposals" => {
            let mine = a.get("mine").and_then(|v| v.as_bool()).unwrap_or(false);
            let v = crate::proposals::list(e, s(a, "state"), mine.then_some(ident.actor.as_str()), limit as i64)?;
            json!({"proposals": v.iter().map(|p| proposal_json(p, 0)).collect::<Vec<_>>()})
        }
        "undo_eviction" => {
            if !e.cfg.mcp.allow_restore {
                return Err(crate::agent::denied("restoring files from MCP is off (mcp.allow_restore = false)"));
            }
            let art = artifact_arg(e, a)?;
            anyhow::ensure!(
                matches!(art.state.as_str(), "quarantined" | "evicted" | "restored"),
                "{} is {}: only an evicted file can be brought back",
                art.path,
                art.state
            );
            let o = restore_blocking(e, &art.id, 0, 300)?;
            crate::journal::log(&e.db(), &e.actor, "undo_eviction", Some(&art.path), Some(&art.id), json!({"method": o["method"]}))?;
            json!({"status": "restored", "result": o})
        }
        "my_journal" => {
            let v = crate::journal::recent(&e.db(), limit as i64, Some(&ident.actor))?;
            json!({"actor": ident.actor, "entries": v.into_iter().filter(|x| x.actor == ident.actor).collect::<Vec<_>>()})
        }
        "evict_file" => {
            if !e.cfg.mcp.allow_evict {
                return Err(crate::agent::denied("direct eviction by agents is off (mcp.allow_evict = false); use propose_action"));
            }
            let art = artifact_arg(e, a)?;
            let o = archive::evict(e, &art.id)?;
            json!({"artifact_id": o.artifact_id, "state": "quarantined", "bytes": o.bytes, "note": "the local copy is in quarantine until the grace period ends; undo_eviction brings it back"})
        }
        "project_context" => {
            let p = crate::paths::parse_untrusted(s(a, "path").context("path required")?)?;
            crate::context::project_context(e, &p)?
        }
        "explain_path" => {
            let p = crate::paths::parse_untrusted(s(a, "path").context("path required")?)?;
            crate::context::explain_path(e, &p)?
        }
        "optimize_project" => {
            let p = crate::paths::parse_untrusted(s(a, "path").context("path required")?)?;
            crate::context::optimize_project(e, &p, limit)?
        }
        "annotate_path" => {
            let p = crate::paths::parse_untrusted(s(a, "path").context("path required")?)?;
            let deps = str_arr(a, "dependencies")?.into_iter().map(|x| crate::paths::parse_untrusted(&x)).collect::<Result<Vec<_>>>()?;
            let tags = str_arr(a, "tags")?;
            let ann = crate::context::annotate(
                e,
                crate::context::AnnotateOpts {
                    target_type: s(a, "target_type").context("target_type required")?.into(),
                    target_path: p,
                    importance: s(a, "importance").map(String::from),
                    sensitivity: s(a, "sensitivity").map(String::from),
                    provenance: s(a, "provenance").map(String::from),
                    summary: s(a, "summary").map(String::from),
                    dependencies: deps,
                    tags,
                },
            )?;
            serde_json::to_value(ann)?
        }
        "register_reproducible" => {
            let p = crate::paths::parse_untrusted(s(a, "path").context("path required")?)?;
            let argv = str_arr(a, "recipe_argv")?;
            let wd = s(a, "workdir").map(crate::paths::parse_untrusted).transpose()?;
            let inputs = str_arr(a, "inputs")?.into_iter().map(|x| crate::paths::parse_untrusted(&x)).collect::<Result<Vec<_>>>()?;
            let r = crate::repro::register(
                e,
                crate::repro::RegisterOpts {
                    path: p,
                    category: s(a, "category").unwrap_or("build_artifact").into(),
                    recipe_argv: argv,
                    recipe_display: s(a, "recipe").map(String::from),
                    workdir: wd,
                    inputs,
                    regen_cost_secs: n(a, "regen_cost_secs").unwrap_or(60).max(1) as u64,
                    note: s(a, "note").map(String::from),
                },
            )?;
            serde_json::to_value(r)?
        }
        "list_reproducibles" => {
            let proj = s(a, "project").map(crate::paths::parse_untrusted).transpose()?;
            let v = crate::repro::list(e, proj.as_ref().and_then(|p| p.to_str()), s(a, "state"), limit as i64)?;
            json!({"reproducibles": v})
        }
        "regenerate_artifact" => {
            let id_or_path = s(a, "id_or_path").context("id_or_path required")?;
            if !(id_or_path.len() == 32 && id_or_path.chars().all(|c| c.is_ascii_hexdigit())) {
                let _ = crate::paths::parse_untrusted(id_or_path)?;
            }
            let exec = a.get("execute").and_then(|v| v.as_bool()).unwrap_or(false);
            let restore_inputs = a.get("restore_inputs").and_then(|v| v.as_bool()).unwrap_or(true);
            let timeout = n(a, "timeout_seconds").unwrap_or(300).clamp(5, 1800) as u64;
            crate::repro::regenerate(e, id_or_path, exec, restore_inputs, true, timeout)?
        }
        "storage_history" => {
            let p = s(a, "path").map(crate::paths::parse_untrusted).transpose()?;
            crate::context::storage_history(e, p.as_deref(), s(a, "actor"), s(a, "op"), limit as i64)?
        }
        "remember" => {
            let title = s(a, "title").context("title required")?;
            let content = s(a, "content").context("content required")?;
            let kind = s(a, "kind").unwrap_or("note");
            let proj = s(a, "project");
            let tags = str_arr(a, "tags")?;
            let mem_paths = str_arr(a, "paths")?;
            let pinned = a.get("pinned").and_then(|v| v.as_bool()).unwrap_or(false);
            let supersedes = s(a, "supersedes");
            let related_ids = str_arr(a, "related_ids")?;
            let entry = crate::memory::remember(
                e,
                crate::memory::RememberInput {
                    kind,
                    title,
                    content,
                    project: proj,
                    tags: &tags,
                    paths: &mem_paths,
                    pinned,
                    supersedes,
                    related_ids: &related_ids,
                },
            )?;
            serde_json::to_value(entry)?
        }
        "recall" => {
            let q = s(a, "query").context("query required")?;
            let inc_sup = a.get("include_superseded").and_then(|v| v.as_bool()).unwrap_or(false);
            let hits = crate::memory::recall_opts(e, q, s(a, "project"), s(a, "entity_type"), limit, inc_sup)?;
            json!({"query": q, "hits": hits})
        }
        "forget" => {
            let id = s(a, "id").context("id required")?;
            let removed = crate::memory::forget(e, id)?;
            json!({"id": id, "removed": removed})
        }
        "inspect_artifact" => {
            let p = crate::paths::parse_untrusted(s(a, "path").context("path required")?)?;
            let refresh = a.get("refresh").and_then(|v| v.as_bool()).unwrap_or(false);
            let rec = if !refresh { crate::inspect::get_digest(e, &p)? } else { None };
            let rec = match rec {
                Some(r) => Some(r),
                None => {
                    let (full, _) = e.guard.check_existing(&p)?;
                    crate::inspect::inspect_and_store(e, &full)?
                }
            };
            match rec {
                Some(r) => serde_json::to_value(r)?,
                None => json!({"path": p.to_string_lossy(), "digest": null, "note": "unsupported file format or empty"}),
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(v))
}

fn str_arr(a: &Map<String, Value>, k: &str) -> Result<Vec<String>> {
    let Some(v) = a.get(k) else { return Ok(vec![]) };
    let arr = v.as_array().with_context(|| format!("{k} must be an array"))?;
    arr.iter().map(|x| x.as_str().map(String::from).with_context(|| format!("{k} items must be strings"))).collect()
}

/// Start uploads now unless the daemon is running (it owns transfers; an MCP session may end at
/// any moment, and whatever it leaves running is re-queued by the daemon or the next recovery).
pub(crate) fn spawn_drain(e: &Arc<Engine>) {
    if crate::status::daemon_info(e)["running"] == true || crate::power::upload_deferred(e).is_some() {
        return;
    }
    let e2 = e.clone();
    std::thread::spawn(move || {
        let stop = AtomicBool::new(false);
        let _ = crate::transfer::drain_parallel(&e2, e2.cfg.transfers.concurrency, &stop);
    });
}

pub fn proposal_json(p: &crate::proposals::Proposal, max_items: usize) -> Value {
    let items: Vec<Value> = p
        .items
        .iter()
        .take(max_items)
        .map(|i| json!({"path": i.path, "size": i.size, "step": i.step, "eligible": i.eligible, "note": i.note, "idle_days": i.idle_days}))
        .collect();
    let next = match p.state.as_str() {
        "pending" => "waiting for the user: they approve with `tier approve <id>` (or the app); poll proposal_status",
        "executed" => "done: archival runs in the background; evicted files come back with ensure_local or undo_eviction",
        "rejected" => "the user rejected this; do not re-propose the same files without asking",
        "expired" => "nobody decided in time; ask the user before proposing again",
        _ => "see result",
    };
    json!({"proposal_id": p.id, "state": p.state, "action": p.action, "agent": p.agent, "reason": p.reason, "auto_approved_by": p.rule, "decided_by": p.decided_by,
           "files": p.files, "eligible_files": p.eligible_files, "bytes_reclaimed": p.bytes_reclaimed, "bytes_uploaded": p.bytes_uploaded,
           "risk": p.risk, "items": items, "items_truncated": p.items.len() > max_items, "result": p.result, "expires_at": p.expires_at, "next_action": next})
}

fn disk_usage(e: &Engine, path: Option<&str>, depth: usize, limit: usize) -> Result<Value> {
    let bases: Vec<PathBuf> = match path {
        Some(p) => {
            let p = crate::paths::parse_untrusted(p)?;
            let c = std::fs::canonicalize(&p).with_context(|| format!("resolve {}", p.display()))?;
            anyhow::ensure!(e.guard.root_of(&c).is_some(), "outside managed roots: {}", c.display());
            vec![c]
        }
        None => e.guard.roots().to_vec(),
    };
    let mut out = vec![];
    for base in bases {
        let prefix = format!("{}/", base.to_string_lossy());
        let like = format!("{}%", crate::scan::like_escape(&prefix));
        let rows: Vec<(String, i64, i64, i64)> = {
            let db = e.db();
            let mut st = db.prepare("SELECT path, size, alloc_size, file_count FROM files WHERE path LIKE ?1 ESCAPE '\\' LIMIT 500000")?;
            let v = st.query_map([like], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<Vec<_>, _>>()?;
            v
        };
        let mut agg: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
        let (mut tl, mut ta, mut tn) = (0u64, 0u64, 0u64);
        for (p, l, al, cnt) in rows {
            let rel = &p[prefix.len()..];
            let key: Vec<&str> = rel.split('/').take(depth).collect();
            let k = format!("{}{}", prefix, key.join("/"));
            let x = agg.entry(k).or_default();
            x.0 += l as u64;
            x.1 += al as u64;
            x.2 += cnt as u64;
            tl += l as u64;
            ta += al as u64;
            tn += cnt as u64;
        }
        let mut kids: Vec<(String, (u64, u64, u64))> = agg.into_iter().collect();
        kids.sort_by_key(|k| std::cmp::Reverse(k.1 .1));
        let total = kids.len();
        let children: Vec<Value> =
            kids.into_iter().take(limit).map(|(p, (l, al, cnt))| json!({"path": p, "alloc_bytes": al, "logical_bytes": l, "files": cnt})).collect();
        out.push(
            json!({"path": base, "alloc_bytes": ta, "logical_bytes": tl, "files": tn, "children": children, "more_children": total.saturating_sub(limit)}),
        );
    }
    let scanned: Option<i64> = e.db().query_row("SELECT MAX(last_scan_at) FROM roots", [], |r| r.get(0)).ok().flatten();
    Ok(json!({"trees": out, "scanned_at": scanned, "note": "from the last scan; call storage_scan to refresh"}))
}

fn space_report(e: &Engine) -> Result<Value> {
    let db = e.db();
    let mut st = db.prepare("SELECT category, COALESCE(SUM(alloc_size),0), COUNT(*) FROM files GROUP BY category ORDER BY 2 DESC LIMIT 12")?;
    let cats: Vec<Value> = st
        .query_map([], |r| Ok(json!({"category": r.get::<_, String>(0)?, "alloc_bytes": r.get::<_, i64>(1)?, "entries": r.get::<_, i64>(2)?})))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(st);
    let mut st = db.prepare("SELECT path, size, category, action FROM files WHERE kind='file' ORDER BY size DESC LIMIT 10")?;
    let largest: Vec<Value> = st
        .query_map([], |r| {
            Ok(json!({"path": r.get::<_, String>(0)?, "size": r.get::<_, i64>(1)?, "category": r.get::<_, String>(2)?, "action": r.get::<_, String>(3)?}))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(st);
    let mut st = db.prepare("SELECT path, alloc_size, reason FROM files WHERE kind='dir' AND action='regenerate' ORDER BY alloc_size DESC LIMIT 10")?;
    let regen: Vec<Value> = st
        .query_map([], |r| Ok(json!({"path": r.get::<_, String>(0)?, "alloc_bytes": r.get::<_, i64>(1)?, "reason": r.get::<_, String>(2)?, "how": "the user runs `tier clean run <dir>` (quarantined, undoable)"})))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(st);
    let still_local: i64 = db.query_row("SELECT COALESCE(SUM(size),0) FROM artifacts WHERE state IN ('archived','restored')", [], |r| r.get(0))?;
    drop(db);
    let tops = disk_usage(e, None, 1, 8)?;
    let caches = std::env::var_os("HOME").map(|h| crate::policy::cache_suggestions(Path::new(&h))).unwrap_or_default();
    let pending = crate::policy::pending_purge_bytes(e, None)?;
    Ok(json!({
        "by_category": cats,
        "top_directories": tops["trees"],
        "largest_files": largest,
        "archived_still_local_bytes": still_local,
        "quarantine_bytes": pending,
        "regenerable_dirs": regen,
        "caches_outside_roots": caches,
        "budgets": crate::status::budgets_json(e)?,
        "note": "caches are never removed automatically; use propose_action with archive / archive_evict / evict / clean, and ensure_local / regenerate_artifact to bring files back",
    }))
}

/// Where one path's bytes are, from the agent's point of view.
pub fn path_state(e: &Engine, p: &Path) -> Value {
    let ps = p.to_string_lossy().to_string();
    let managed = e.guard.check_destination(p).is_ok() || e.guard.check_existing(p).is_ok();
    let protected = e.guard.is_protected(p);
    let on_disk = std::fs::symlink_metadata(p).map(|m| m.is_file() || m.is_dir()).unwrap_or(false);
    let art = archive::resolve(&e.db(), &ps, None).ok();
    if art.is_none() && std::fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false) {
        let under = crate::restore::artifacts_under(e, p).map(|v| v.len()).unwrap_or(0);
        return json!({"path": ps, "kind": "dir", "managed": managed, "protected": protected, "evicted_files_under": under,
                      "next_action": if under > 0 { "ensure_local with this directory restores them" } else { "nothing to restore" }});
    }
    let Some(a) = art else {
        if let Ok(r) = crate::repro::get(e, &ps) {
            let (st, next) = match r.state.as_str() {
                "quarantined" => (
                    "reproducible_quarantined",
                    "in local quarantine; call ensure_local (or regenerate_artifact with execute=true) to put it back instantaneously",
                ),
                "cleaned" => ("reproducible_cleaned", "cleaned from disk; call regenerate_artifact with execute=true (or run its recipe) to rebuild it"),
                _ => ("reproducible_present", "on disk now; can be safely cleaned into quarantine via propose_action(action='clean') when idle"),
            };
            return json!({
                "path": r.path,
                "kind": r.kind,
                "category": r.category,
                "state": st,
                "reproducible_id": r.id,
                "size": r.size,
                "on_disk": on_disk,
                "recipe": r.recipe,
                "recipe_argv": r.recipe_argv,
                "workdir": r.workdir,
                "inputs": r.inputs,
                "managed": managed,
                "protected": protected,
                "next_action": next
            });
        }
        if let Ok(arts) = crate::restore::artifacts_under(e, p) {
            if !arts.is_empty() {
                return json!({
                    "path": ps,
                    "kind": "dir",
                    "state": "cloud_only",
                    "on_disk": on_disk,
                    "managed": managed,
                    "protected": protected,
                    "evicted_files_under": arts.len(),
                    "next_action": "call ensure_local with this directory to recreate it and restore all archived files at their exact original paths"
                });
            }
        }
        let st = if !managed && !on_disk {
            "not_found"
        } else if !managed {
            "not_managed"
        } else {
            "not_archived"
        };
        return json!({"path": ps, "state": st, "on_disk": on_disk, "managed": managed, "protected": protected});
    };
    let held = archive::is_held(&e.db(), &a.path, Some(&a.id)).unwrap_or(false);
    let versions: i64 = e.db().query_row("SELECT COUNT(*) FROM artifacts WHERE path=?1", [&a.path], |r| r.get(0)).unwrap_or(1);
    let avail = crate::agent::availability(&a);
    let purge_at = a.quarantined_at.map(|q| q + e.cfg.archive.quarantine_hours.max(e.cfg.automation.min_grace_hours) as i64 * 3600);
    let next = match avail {
        "on_disk" => "readable now; acquire_lease (or ensure_local) to keep it local while you use it",
        "quarantined_local" | "cloud_only" => "call ensure_local (or undo_eviction) to bring it back",
        "unavailable" => "the cloud copy failed verification; tell the user",
        _ => "see state",
    };
    json!({"path": a.path, "state": avail, "artifact_state": a.state, "artifact_id": a.id, "size": a.size, "version": a.version, "versions": versions,
           "pinned": a.pinned, "leased": held && !a.pinned, "managed": managed, "protected": protected, "bundle": a.bundle_id.is_some(),
           "purge_after": purge_at, "error": a.error, "next_action": next})
}

/// Restore in a worker thread; wait up to `wait` seconds.
fn restore_blocking(e: &Arc<Engine>, id: &str, lease_minutes: u64, wait: u64) -> Result<Value> {
    let (tx, rx) = std::sync::mpsc::channel();
    let e2 = e.clone();
    let id2 = id.to_string();
    std::thread::spawn(move || {
        let cancel = AtomicBool::new(false);
        let ctl = crate::backend::noop_ctl(&cancel);
        let r = crate::restore::restore(&e2, &id2, &crate::restore::Opts { dest: None, lease_minutes, ctl: &ctl });
        let _ = tx.send(r);
    });
    match rx.recv_timeout(Duration::from_secs(wait)) {
        Ok(Ok(o)) => Ok(serde_json::to_value(o)?),
        Ok(Err(err)) => Err(err),
        Err(_) => Ok(json!({"status": "in_progress", "artifact_id": id})),
    }
}

fn ensure_local(e: &Arc<Engine>, leases: &Arc<Mutex<Vec<String>>>, ps: &[PathBuf], lease_minutes: Option<i64>, wait: u64) -> Result<Value> {
    let mins = lease_minutes.map(|m| m.max(1) as u64).unwrap_or(12 * 60).min(e.cfg.mcp.max_lease_minutes);
    let deadline = std::time::Instant::now() + Duration::from_secs(wait);
    let mut out = vec![];
    let lease = |path: &str, aid: Option<&str>| -> Option<String> {
        let id = crate::restore::acquire_lease(e, path, aid, mins).ok()?;
        leases.lock().unwrap_or_else(|p| p.into_inner()).push(id.clone());
        Some(id)
    };
    for p in ps {
        let left = deadline.saturating_duration_since(std::time::Instant::now()).as_secs();
        // A directory: restore every evicted file under it, lease the directory.
        if std::fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false) {
            let Ok((full, _)) = e.guard.check_destination(&p.join("x")).map(|(f, r)| (f.parent().map(Path::to_path_buf).unwrap_or(f), r)) else {
                out.push(json!({"path": p, "status": "not_managed"}));
                continue;
            };
            let arts = crate::restore::artifacts_under(e, &full)?;
            anyhow::ensure!(arts.len() <= 5000, "too many files under {} ({}); pass subdirectories", full.display(), arts.len());
            if !arts.is_empty() && !e.cfg.mcp.allow_restore {
                return Err(crate::agent::denied("restoring files from MCP is off (mcp.allow_restore = false)"));
            }
            let lid = lease(&full.to_string_lossy(), None);
            let mut restored = 0usize;
            let mut pending = vec![];
            let mut failed = vec![];
            for a in arts {
                let left = deadline.saturating_duration_since(std::time::Instant::now()).as_secs();
                match restore_blocking(e, &a.id, 0, left) {
                    Ok(v) if v["status"] == "in_progress" => pending.push(a.path),
                    Ok(_) => restored += 1,
                    Err(err) => failed.push(json!({"path": a.path, "error": crate::agent::error_info(&err)})),
                }
            }
            let st = if !failed.is_empty() {
                "partial"
            } else if pending.is_empty() {
                "local"
            } else {
                "in_progress"
            };
            out.push(json!({"path": full, "kind": "dir", "status": st, "restored": restored, "in_progress": pending, "failed": failed, "lease_id": lid}));
            continue;
        }
        let ps_ = p.to_string_lossy().to_string();
        let found = archive::resolve(&e.db(), &ps_, None);
        match found {
            Ok(a) if matches!(a.state.as_str(), "quarantined" | "evicted" | "restoring") => {
                if !e.cfg.mcp.allow_restore {
                    return Err(crate::agent::denied("restoring files from MCP is off (mcp.allow_restore = false)"));
                }
                match restore_blocking(e, &a.id, 0, left) {
                    Ok(v) if v["status"] == "in_progress" => out.push(json!({"path": a.path, "status": "in_progress", "artifact_id": a.id})),
                    Ok(v) => {
                        let lid = lease(&a.path, Some(&a.id));
                        out.push(json!({"path": a.path, "status": "restored", "method": v["method"], "bytes": v["bytes"], "lease_id": lid}));
                    }
                    Err(err) => out.push(json!({"path": a.path, "status": "error", "error": crate::agent::error_info(&err)})),
                }
            }
            Ok(a) if matches!(a.state.as_str(), "missing_remote" | "corrupt_remote") && !p.exists() => {
                out.push(json!({"path": a.path, "status": "unavailable", "artifact_state": a.state, "next_action": "tell the user (tier verify)"}))
            }
            _ if p.exists() => {
                if let Ok((full, _)) = e.guard.check_existing(p) {
                    let cs = full.to_string_lossy().to_string();
                    let lid = lease(&cs, None);
                    out.push(json!({"path": cs, "status": "local", "lease_id": lid}));
                } else {
                    out.push(json!({"path": ps_, "status": "local", "lease_id": serde_json::Value::Null}));
                }
            }
            _ => {
                if let Ok(r) = crate::repro::get(e, &ps_) {
                    if r.state == "quarantined" {
                        if let Some(cid) = &r.cleanup_id {
                            if !e.cfg.mcp.allow_restore {
                                return Err(crate::agent::denied("restoring quarantined files from MCP is off (mcp.allow_restore = false)"));
                            }
                            let restored_path = archive::undo_clean(e, cid)?;
                            let lid = lease(&restored_path, None);
                            out.push(json!({
                                "path": restored_path,
                                "kind": r.kind,
                                "status": "restored_from_quarantine",
                                "reproducible_id": r.id,
                                "lease_id": lid
                            }));
                            continue;
                        }
                    }
                    if r.state == "cleaned" {
                        out.push(json!({
                            "path": r.path,
                            "kind": r.kind,
                            "status": "reproducible_cleaned",
                            "reproducible_id": r.id,
                            "recipe": r.recipe,
                            "recipe_argv": r.recipe_argv,
                            "workdir": r.workdir,
                            "inputs": r.inputs,
                            "next_action": "call regenerate_artifact with execute=true (or run the recorded recipe) to rebuild"
                        }));
                        continue;
                    }
                }
                if let Ok((full, _)) = e.guard.check_destination(&p.join("x")).map(|(f, r)| (f.parent().map(Path::to_path_buf).unwrap_or(f), r)) {
                    let arts = crate::restore::artifacts_under(e, &full)?;
                    if !arts.is_empty() {
                        anyhow::ensure!(arts.len() <= 5000, "too many files under {} ({}); pass subdirectories", full.display(), arts.len());
                        if !e.cfg.mcp.allow_restore {
                            return Err(crate::agent::denied("restoring files from MCP is off (mcp.allow_restore = false)"));
                        }
                        let lid = lease(&full.to_string_lossy(), None);
                        let mut restored = 0usize;
                        let mut pending = vec![];
                        let mut failed = vec![];
                        for a in arts {
                            let left = deadline.saturating_duration_since(std::time::Instant::now()).as_secs();
                            match restore_blocking(e, &a.id, 0, left) {
                                Ok(v) if v["status"] == "in_progress" => pending.push(a.path),
                                Ok(_) => restored += 1,
                                Err(err) => failed.push(json!({"path": a.path, "error": crate::agent::error_info(&err)})),
                            }
                        }
                        let st = if !failed.is_empty() {
                            "partial"
                        } else if pending.is_empty() {
                            "local"
                        } else {
                            "in_progress"
                        };
                        out.push(
                            json!({"path": full, "kind": "dir", "status": st, "restored": restored, "in_progress": pending, "failed": failed, "lease_id": lid}),
                        );
                        continue;
                    }
                }
                out.push(json!({"path": ps_, "status": "not_found"}));
            }
        }
    }
    let all_local = out.iter().all(|x| matches!(x["status"].as_str(), Some("local" | "restored" | "restored_from_quarantine")));
    Ok(json!({"all_local": all_local, "lease_minutes": mins, "results": out,
              "note": "leases end when this session ends (or after lease_minutes); call again for any in_progress item"}))
}
