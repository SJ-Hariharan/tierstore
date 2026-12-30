//! Local MCP server over stdio (newline-delimited JSON-RPC 2.0).
//!
//! Supports the stateless 2026-07-28 protocol (`server/discover`, per-request `_meta`) and the
//! legacy `initialize` handshake (2024-11-05 … 2025-11-25). Tools are narrow and validated:
//! no shell, no arbitrary filesystem access, no eviction or deletion. Bytes never pass through
//! the model context: tools return metadata and paths only.

use crate::archive;
use crate::backend;
use crate::engine::Engine;
use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const MODERN: &str = "2026-07-28";
const CACHE_TTL_MS: u64 = 3_600_000;
pub const LEGACY: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const META_VER: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT: &str = "io.modelcontextprotocol/clientInfo";

const INSTRUCTIONS: &str = "tierstore keeps this Mac within its disk budget by archiving cold files to verified cloud storage, \
tracking reproducible build/cache outputs with regeneration recipes, and evicting local copies only after verification \
(quarantine, then a grace period). At the start of a session call storage_status (budgets, pressure, alerts) or \
project_context on your working directory. Before reading files that may have been archived, call ensure_local with their paths \
(or the project directory): it restores and verifies them and leases them for this session. Call reserve_storage before large \
downloads or builds. To free space, call optimize_project, cold_candidates, or space_report and then propose_action \
(supports archive, archive_evict, evict, and clean for reproducible outputs); a policy rule or the user approves it. \
Use annotate_path to mark critical/local_only/authoritative data or provenance, register_reproducible for reproducible outputs, \
regenerate_artifact to inspect or rebuild cleaned outputs, and explain_path / storage_history to understand prior decisions. \
Never delete or move files under managed roots yourself (no rm/mv): tierstore cannot track or undo that.";

struct Server {
    engine: Option<Arc<Engine>>,
    ident: Option<crate::access::Identity>,
    client: String,
    token: Option<String>,
    data_dir: Option<std::path::PathBuf>,
    /// Leases taken by ensure_local in this session; released when the session ends.
    session_leases: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn new(client: &str, token: Option<String>, data_dir: Option<std::path::PathBuf>) -> Server {
        Server { engine: None, ident: None, client: client.into(), token, data_dir, session_leases: Arc::new(Mutex::new(vec![])) }
    }

    /// Open the engine as this session's identity (agent token, or the tokenless defaults).
    /// When a token is present, re-validates it on every call so revocations and scope changes
    /// apply immediately without restarting the MCP server.
    fn engine(&mut self) -> Result<(Arc<Engine>, crate::access::Identity)> {
        let client = sanitize(&self.client);
        if let Some(e) = &self.engine {
            if self.token.is_some() {
                let ident = crate::access::identify(e, self.token.as_deref(), &client)?;
                self.ident = Some(ident);
            }
        } else {
            let dir = self.data_dir.clone().unwrap_or_else(crate::config::data_dir);
            let probe = Engine::open_at(&dir, &format!("mcp:{client}"))?;
            let ident = crate::access::identify(&probe, self.token.as_deref(), &client)?;
            let e = if ident.actor == probe.actor { probe } else { Engine::open_at(&dir, &ident.actor)? };
            self.engine = Some(Arc::new(e));
            self.ident = Some(ident);
        }
        Ok((self.engine.clone().unwrap(), self.ident.clone().unwrap()))
    }

    fn release_session_leases(&mut self) {
        let ids: Vec<String> = std::mem::take(&mut *self.session_leases.lock().unwrap_or_else(|p| p.into_inner()));
        if let Some(e) = &self.engine {
            for id in ids {
                let _ = crate::restore::release_lease(e, &id);
            }
        }
    }
}

fn sanitize(s: &str) -> String {
    let t: String = s.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' ')).take(48).collect();
    if t.is_empty() {
        "client".into()
    } else {
        t
    }
}

pub fn serve() -> Result<()> {
    let stdin = std::io::stdin();
    let stdout = Arc::new(Mutex::new(std::io::stdout()));
    let mut srv = Server::new("client", crate::access::env_token(), None);
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if line.len() > 1 << 20 {
            write(&stdout, &err_resp(Value::Null, -32600, "request too large", None));
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                write(&stdout, &err_resp(Value::Null, -32700, "parse error", None));
                continue;
            }
        };
        if let Some(resp) = handle(&mut srv, &msg) {
            write(&stdout, &resp);
        }
    }
    // The client closed the session: its ensure_local leases end with it.
    srv.release_session_leases();
    Ok(())
}

fn write(out: &Arc<Mutex<std::io::Stdout>>, v: &Value) {
    let mut o = out.lock().unwrap_or_else(|p| p.into_inner());
    let _ = writeln!(o, "{}", v);
    let _ = o.flush();
}

fn err_resp(id: Value, code: i64, msg: &str, data: Option<Value>) -> Value {
    let mut e = json!({"code": code, "message": msg});
    if let Some(d) = data {
        e["data"] = d;
    }
    json!({"jsonrpc": "2.0", "id": id, "error": e})
}

fn ok_resp(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn server_info() -> Value {
    json!({"name": crate::brand::ID, "version": env!("CARGO_PKG_VERSION")})
}

/// Handle one message; returns None for notifications.
pub fn handle_message(msg: &Value) -> Option<Value> {
    let mut srv = Server::new("test", crate::access::env_token(), None);
    handle(&mut srv, msg)
}

/// A session for tests and embedding: identity from `token`, data in `data_dir`.
pub struct Session(Server);

impl Session {
    pub fn new(data_dir: &Path, client: &str, token: Option<&str>) -> Session {
        Session(Server::new(client, token.map(String::from), Some(data_dir.to_path_buf())))
    }
    pub fn handle(&mut self, msg: &Value) -> Option<Value> {
        handle(&mut self.0, msg)
    }
    /// Call a tool and return (isError, structuredContent).
    pub fn call(&mut self, name: &str, args: Value) -> (bool, Value) {
        let r = self.handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}})).unwrap_or(json!(null));
        (r["result"]["isError"] == true, r["result"]["structuredContent"].clone())
    }
    pub fn end(mut self) {
        self.0.release_session_leases();
    }
}

fn handle(srv: &mut Server, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    if msg.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0") || method.is_empty() {
        return id.map(|i| err_resp(i, -32600, "invalid request", None));
    }
    // No id: a notification (e.g. notifications/initialized); never answered.
    let id = id?;
    let meta = params.get("_meta");
    if let Some(ci) = meta.and_then(|m| m.get(META_CLIENT)).and_then(|c| c.get("name")).and_then(|n| n.as_str()) {
        srv.client = ci.to_string();
    }
    // Modern per-request version negotiation.
    if let Some(v) = meta.and_then(|m| m.get(META_VER)).and_then(|v| v.as_str()) {
        if v != MODERN && !LEGACY.contains(&v) {
            return Some(err_resp(id, -32602, "Unsupported protocol version", Some(json!({"supported": [MODERN], "requested": v}))));
        }
    }
    let r = match method {
        "server/discover" => Ok(json!({
            "resultType": "complete",
            "supportedVersions": [MODERN],
            "capabilities": {"tools": {}, "resources": {}},
            "_meta": {"io.modelcontextprotocol/serverInfo": server_info()},
            "instructions": INSTRUCTIONS,
            // Required on cacheable results since 2026-07-28 (strict clients such as rmcp/Codex
            // reject the handshake without them). Static per binary, no user data.
            "ttlMs": CACHE_TTL_MS,
            "cacheScope": "public",
        })),
        "initialize" => {
            let req = params.get("protocolVersion").and_then(|v| v.as_str()).unwrap_or(LEGACY[0]);
            let ver = if LEGACY.contains(&req) { req } else { LEGACY[0] };
            if let Some(n) = params.get("clientInfo").and_then(|c| c.get("name")).and_then(|n| n.as_str()) {
                srv.client = n.to_string();
            }
            Ok(
                json!({"protocolVersion": ver, "capabilities": {"tools": {"listChanged": false}, "resources": {"listChanged": false}}, "serverInfo": server_info(), "instructions": INSTRUCTIONS}),
            )
        }
        "ping" => Ok(json!({"resultType": "complete"})),
        "resources/list" => Ok(json!({
            "resultType": "complete",
            "resources": [
                {"uri": "tierstore://workspace", "name": "Workspace Storage Summary", "description": "Compact summary of local/cloud tiers, automation mode, offloaded artifacts, and memory counts.", "mimeType": "text/plain"},
                {"uri": "tierstore://memory", "name": "Agent Memory Index", "description": "Recent and pinned cross-agent memories (facts, decisions, lineage, notes).", "mimeType": "application/json"},
                {"uri": "tierstore://projects", "name": "Projects Index", "description": "Detected projects with sizes, regenerable bytes, and git safety states.", "mimeType": "application/json"},
            ]
        })),
        "resources/read" => {
            let uri = params.get("uri").and_then(|u| u.as_str()).unwrap_or("");
            let res = srv.engine().and_then(|(e, ident)| {
                ident.require("read")?;
                read_resource(&e, uri)
            });
            match res {
                Ok(v) => Ok(v),
                Err(e) => return Some(err_resp(id, -32602, &format!("{e:#}"), None)),
            }
        }
        "tools/list" => Ok(json!({"resultType": "complete", "tools": tool_list(), "ttlMs": CACHE_TTL_MS, "cacheScope": "public"})),
        "tools/call" => {
            let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
            if !tool_list().iter().any(|t| t["name"] == name) {
                return Some(err_resp(id, -32602, &format!("unknown tool: {name}"), None));
            }
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            let leases = srv.session_leases.clone();
            let res = srv.engine().and_then(|(e, ident)| {
                authorize(&ident, name, &args)?;
                call_tool_as(&e, &ident, &leases, name, &args)
            });
            Ok(match res {
                Ok(v) => {
                    json!({"resultType": "complete", "content": [{"type": "text", "text": v.to_string()}], "structuredContent": v, "isError": false})
                }
                Err(err) => {
                    let info = crate::agent::error_info(&err);
                    let text = format!(
                        "[{}] {} — next: {}",
                        info["code"].as_str().unwrap_or(""),
                        info["message"].as_str().unwrap_or(""),
                        info["next_action"].as_str().unwrap_or("")
                    );
                    json!({"resultType": "complete", "content": [{"type": "text", "text": text}], "structuredContent": {"error": info}, "isError": true})
                }
            })
        }
        _ => return Some(err_resp(id, -32601, &format!("method not found: {method}"), None)),
    };
    Some(match r {
        Ok(v) => ok_resp(id, v),
        Err::<Value, anyhow::Error>(e) => err_resp(id, -32603, &format!("{e:#}"), None),
    })
}

fn schema(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required, "additionalProperties": false})
}

pub fn tool_list() -> Vec<Value> {
    let path = json!({"type": "string", "description": "absolute path inside a managed root"});
    let aid = json!({"type": "string", "description": "artifact id (32 hex chars)"});
    let ro = json!({"readOnlyHint": true, "openWorldHint": false});
    let mut v = vec![
        json!({"name": "storage_status", "description": "Disk space of managed volumes, archive totals, transfers, cloud status. `space` separates uploaded-but-still-local, locally quarantined (still on disk, with purge dates) and actually reclaimed bytes.", "inputSchema": schema(json!({}), &[]), "annotations": ro}),
        json!({"name": "storage_scan", "description": "Rescan managed roots (or one managed root) and classify files. Read-only on files.", "inputSchema": schema(json!({"root": path}), &[]), "annotations": {"readOnlyHint": true}}),
        json!({"name": "storage_plan", "description": "Build a dry-run optimisation plan (nothing is executed; the user approves plans in the CLI or app).", "inputSchema": schema(json!({"limit": {"type": "integer", "minimum": 1, "maximum": 200}}), &[]), "annotations": {"readOnlyHint": true}}),
        json!({"name": "project_preflight", "description": "Call before working in a project directory: lists archived files there that are not on disk, whether restoring them fits in free space, and optionally restores them (with a lease) and reserves build space. Never evicts or deletes.", "inputSchema": schema(json!({"path": path, "restore": {"type": "boolean"}, "lease_minutes": {"type": "integer", "minimum": 0, "maximum": 10080}, "reserve_bytes": {"type": "integer", "minimum": 0}}), &["path"]), "annotations": {"destructiveHint": false, "idempotentHint": true}}),
        json!({"name": "find_artifacts", "description": "Search archived files by name, path fragment or content id without downloading. Each result has `availability`: on_disk | quarantined_local | cloud_only | unavailable.", "inputSchema": schema(json!({"query": {"type": "string", "maxLength": 512}, "project": path, "limit": {"type": "integer", "minimum": 1, "maximum": 200}}), &["query"]), "annotations": ro}),
        json!({"name": "artifact_info", "description": "Details and version history of one archived file (by id or original path).", "inputSchema": schema(json!({"artifact_id": aid, "path": path}), &[]), "annotations": ro}),
        json!({"name": "retrieve_file", "description": "Restore one archived file (verified; never overwrites a different existing file). If the content is already on disk it is reused, not downloaded again. Optional destination inside a managed root, version, and lease (the returned lease_id is released with release_lease).", "inputSchema": schema(json!({"artifact_id": aid, "path": path, "version": {"type": "integer", "minimum": 1}, "destination": path, "lease_minutes": {"type": "integer", "minimum": 0, "maximum": 10080}, "wait_seconds": {"type": "integer", "minimum": 0, "maximum": 300}}), &[]), "annotations": {"readOnlyHint": false, "destructiveHint": false, "idempotentHint": true}}),
        json!({"name": "retrieve_project", "description": "Restore every evicted file under a directory or project path (latest versions).", "inputSchema": schema(json!({"path": path, "lease_minutes": {"type": "integer", "minimum": 0, "maximum": 10080}}), &["path"]), "annotations": {"destructiveHint": false, "idempotentHint": true}}),
        json!({"name": "archive_file", "description": "Queue a file for verified cloud archival. The local copy is kept (agents cannot evict). Requires mcp.allow_archive = true.", "inputSchema": schema(json!({"path": path}), &["path"]), "annotations": {"destructiveHint": false}}),
        json!({"name": "archive_project", "description": "Queue archival of every archivable (classified 'archive') file under a project path; local copies kept. Requires mcp.allow_archive = true.", "inputSchema": schema(json!({"path": path}), &["path"]), "annotations": {"destructiveHint": false}}),
        json!({"name": "pin_artifact", "description": "Pin an archived file so it is never evicted.", "inputSchema": schema(json!({"artifact_id": aid, "path": path}), &[]), "annotations": {"idempotentHint": true}}),
        json!({"name": "unpin_artifact", "description": "Remove a pin.", "inputSchema": schema(json!({"artifact_id": aid, "path": path}), &[]), "annotations": {"idempotentHint": true}}),
        json!({"name": "acquire_lease", "description": "Temporarily protect a path from eviction while you use it.", "inputSchema": schema(json!({"path": path, "minutes": {"type": "integer", "minimum": 1, "maximum": 10080}}), &["path"]), "annotations": {}}),
        json!({"name": "release_lease", "description": "Release a lease by id, or every lease on a path / under a directory.", "inputSchema": schema(json!({"lease_id": {"type": "string", "maxLength": 64}, "path": path}), &[]), "annotations": {"idempotentHint": true}}),
        json!({"name": "reserve_storage", "description": "Announce that you need local space (bytes) soon; pressure management keeps it free.", "inputSchema": schema(json!({"bytes": {"type": "integer", "minimum": 1}, "path": path, "minutes": {"type": "integer", "minimum": 1, "maximum": 1440}}), &["bytes"]), "annotations": {}}),
        json!({"name": "release_storage", "description": "Release a storage reservation.", "inputSchema": schema(json!({"reservation_id": {"type": "string", "maxLength": 64}}), &["reservation_id"]), "annotations": {"idempotentHint": true}}),
        json!({"name": "transfer_status", "description": "Status of one transfer.", "inputSchema": schema(json!({"transfer_id": {"type": "string", "maxLength": 64}}), &["transfer_id"]), "annotations": ro}),
        json!({"name": "list_transfers", "description": "Active and recent uploads/downloads.", "inputSchema": schema(json!({"state": {"type": "string", "enum": ["queued", "running", "paused", "done", "failed", "cancelled"]}, "limit": {"type": "integer", "minimum": 1, "maximum": 200}}), &[]), "annotations": ro}),
        json!({"name": "list_archives", "description": "Recently archived files.", "inputSchema": schema(json!({"project": path, "limit": {"type": "integer", "minimum": 1, "maximum": 200}}), &[]), "annotations": ro}),
        json!({"name": "storage_policy_status", "description": "Budgets, free-space targets, pressure state, reservations.", "inputSchema": schema(json!({}), &[]), "annotations": ro}),
    ];
    v.extend(crate::agent_tools::tool_list());
    for t in v.iter_mut() {
        let name = t["name"].as_str().unwrap_or_default().to_string();
        t["annotations"] = annotations(&name);
    }
    v
}

/// MCP tool annotations, complete for every tool so clients can decide what needs a person's OK
/// (Codex auto mode asks unless `readOnlyHint` is true, or `destructiveHint` and `openWorldHint`
/// are both explicitly false). Only `evict_file` is destructive: it moves the local copy to
/// quarantine. Writes that never remove or overwrite data are marked non-destructive. Every tool's
/// world is closed (managed roots + the configured backend).
pub fn annotations(name: &str) -> Value {
    const READ_ONLY: &[&str] = &[
        "storage_status",
        "storage_scan",
        "storage_plan",
        "find_artifacts",
        "artifact_info",
        "transfer_status",
        "list_transfers",
        "list_archives",
        "storage_policy_status",
        "disk_usage",
        "space_report",
        "cold_candidates",
        "drive_usage",
        "path_state",
        "proposal_status",
        "list_proposals",
        "my_journal",
        "project_context",
        "explain_path",
        "optimize_project",
        "list_reproducibles",
        "storage_history",
        "recall",
        "inspect_artifact",
    ];
    const IDEMPOTENT: &[&str] = &[
        "project_preflight",
        "retrieve_file",
        "retrieve_project",
        "pin_artifact",
        "unpin_artifact",
        "release_lease",
        "release_storage",
        "ensure_local",
        "undo_eviction",
        "evict_file",
        "annotate_path",
        "register_reproducible",
        "regenerate_artifact",
        "remember",
        "forget",
    ];
    if READ_ONLY.contains(&name) {
        return json!({"readOnlyHint": true, "openWorldHint": false});
    }
    json!({"readOnlyHint": false, "destructiveHint": name == "evict_file", "idempotentHint": IDEMPOTENT.contains(&name), "openWorldHint": false})
}

/// Validate arguments against the tool's declared properties (no unknown keys, right types).
fn check_args(name: &str, args: &Value) -> Result<Map<String, Value>> {
    let obj = args.as_object().context("arguments must be an object")?.clone();
    let tools = tool_list();
    let t = tools.iter().find(|t| t["name"] == name).context("unknown tool")?;
    let props = t["inputSchema"]["properties"].as_object().cloned().unwrap_or_default();
    for (k, v) in &obj {
        let p = props.get(k).with_context(|| format!("unknown argument {k:?}"))?;
        match p["type"].as_str() {
            Some("string") => {
                let s = v.as_str().with_context(|| format!("{k} must be a string"))?;
                if let Some(max) = p["maxLength"].as_u64() {
                    anyhow::ensure!(s.len() as u64 <= max, "{k} too long");
                }
                if let Some(en) = p["enum"].as_array() {
                    anyhow::ensure!(en.iter().any(|x| x == v), "{k} must be one of {en:?}");
                }
            }
            Some("boolean") => {
                anyhow::ensure!(v.is_boolean(), "{k} must be a boolean");
            }
            Some("array") => {
                let arr = v.as_array().with_context(|| format!("{k} must be an array"))?;
                if let Some(min) = p["minItems"].as_u64() {
                    anyhow::ensure!(arr.len() as u64 >= min, "{k}: at least {min} item(s)");
                }
                if let Some(max) = p["maxItems"].as_u64() {
                    anyhow::ensure!(arr.len() as u64 <= max, "{k}: at most {max} items");
                }
                for x in arr {
                    let s = x.as_str().with_context(|| format!("{k} items must be strings"))?;
                    anyhow::ensure!(s.len() <= 4096, "{k}: item too long");
                }
            }
            Some("integer") => {
                let n = v.as_i64().with_context(|| format!("{k} must be an integer"))?;
                if let Some(min) = p["minimum"].as_i64() {
                    anyhow::ensure!(n >= min, "{k} must be >= {min}");
                }
                if let Some(max) = p["maximum"].as_i64() {
                    anyhow::ensure!(n <= max, "{k} must be <= {max}");
                }
            }
            _ => {}
        }
    }
    for r in t["inputSchema"]["required"].as_array().cloned().unwrap_or_default() {
        let r = r.as_str().unwrap_or("");
        anyhow::ensure!(obj.contains_key(r), "missing required argument {r:?}");
    }
    Ok(obj)
}

fn s<'a>(a: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    a.get(k).and_then(|v| v.as_str())
}
fn n(a: &Map<String, Value>, k: &str) -> Option<i64> {
    a.get(k).and_then(|v| v.as_i64())
}
fn upath(a: &Map<String, Value>, k: &str) -> Result<Option<std::path::PathBuf>> {
    s(a, k).map(crate::paths::parse_untrusted).transpose()
}

fn compact(a: &archive::Artifact) -> Value {
    json!({"artifact_id": a.id, "path": a.path, "name": a.name, "project": a.project, "version": a.version, "size": a.size,
           "state": a.state, "availability": crate::agent::availability(a), "pinned": a.pinned, "content_id": a.content_id, "updated_at": a.updated_at, "error": a.error})
}

fn resolve_artifact(e: &Engine, a: &Map<String, Value>) -> Result<archive::Artifact> {
    if let Some(id) = s(a, "artifact_id") {
        anyhow::ensure!(id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit()), "invalid artifact_id");
        return archive::load(&e.db(), id);
    }
    let p = upath(a, "path")?.context("artifact_id or path is required")?;
    archive::resolve(&e.db(), &p.to_string_lossy(), n(a, "version"))
}

/// Scope check before any work (arguments that need extra scopes are checked here too).
fn authorize(ident: &crate::access::Identity, name: &str, args: &Value) -> Result<()> {
    match crate::access::tool_scope(name)? {
        Some(sc) => ident.require(sc)?,
        None => ident.require("read")?,
    }
    match name {
        "ensure_local" => ident.require("lease")?,
        "regenerate_artifact" => {
            if args.get("execute").and_then(|v| v.as_bool()).unwrap_or(false) {
                ident.require("regenerate")?;
            }
        }
        "project_preflight" => {
            if args.get("restore").and_then(|v| v.as_bool()).unwrap_or(false) {
                ident.require("restore")?;
                ident.require("lease")?;
            }
            if args.get("reserve_bytes").and_then(|v| v.as_i64()).unwrap_or(0) > 0 {
                ident.require("reserve")?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Call a tool with the tokenless default identity (CLI tests, `tier mcp-call`).
pub fn call_tool(e: &Arc<Engine>, name: &str, args: &Value) -> Result<Value> {
    let ident = crate::access::identify(e, None, "direct")?;
    authorize(&ident, name, args)?;
    call_tool_as(e, &ident, &Arc::new(Mutex::new(vec![])), name, args)
}

fn call_tool_as(e: &Arc<Engine>, ident: &crate::access::Identity, leases: &Arc<Mutex<Vec<String>>>, name: &str, args: &Value) -> Result<Value> {
    let a = check_args(name, args)?;
    if let Some(v) = crate::agent_tools::call(e, ident, leases, name, &a)? {
        return Ok(v);
    }
    let limit = n(&a, "limit").unwrap_or(20);
    match name {
        "storage_status" => crate::status::status_json(e),
        "storage_scan" => {
            let stats = match upath(&a, "root")? {
                Some(r) => {
                    let c = std::fs::canonicalize(&r)?;
                    anyhow::ensure!(e.guard.roots().contains(&c), "not a managed root (agents cannot add roots)");
                    vec![crate::scan::scan_root(e, &c)?]
                }
                None => crate::scan::scan_all(e)?,
            };
            Ok(json!({"scans": stats}))
        }
        "storage_plan" => {
            let p = crate::plan::build(e, false)?;
            let items: Vec<Value> =
                p.items.iter().take(limit as usize).map(|i| json!({"action": i.action, "path": i.path, "size": i.size, "reason": i.reason})).collect();
            Ok(json!({"plan_id": p.id, "summary": p.summary, "items": items, "total_items": p.items.len(), "risks": p.risks,
                      "note": "dry run only; the user executes plans with `tier plan execute` or the app"}))
        }
        "find_artifacts" => {
            let project = upath(&a, "project")?;
            let v = archive::find(&e.db(), s(&a, "query").unwrap_or(""), project.as_ref().map(|p| p.to_str().unwrap_or("")), limit)?;
            Ok(json!({"artifacts": v.iter().map(compact).collect::<Vec<_>>()}))
        }
        "artifact_info" => {
            let art = resolve_artifact(e, &a)?;
            let versions: Vec<Value> = {
                let db = e.db();
                let mut st = db.prepare(&format!("SELECT {} FROM artifacts WHERE path=?1 ORDER BY version DESC LIMIT 50", archive::COLS))?;
                let v = st.query_map([&art.path], archive::from_row)?.map(|r| r.map(|x| compact(&x))).collect::<Result<Vec<_>, _>>()?;
                v
            };
            let ocid = crate::archive::remote_ref(&e.db(), &art).map(|r| r.object_cid).unwrap_or_else(|_| art.content_id.clone());
            let obj: Option<(String, i64)> =
                e.db().query_row("SELECT verify_method, verified_at FROM objects WHERE content_id=?1", [&ocid], |r| Ok((r.get(0)?, r.get(1)?))).ok();
            Ok(json!({"artifact": compact(&art), "verified": obj.map(|(m, t)| json!({"method": m, "at": t})), "versions": versions}))
        }
        "retrieve_file" => {
            if !e.cfg.mcp.allow_restore {
                return Err(crate::agent::denied("restore through MCP is disabled (mcp.allow_restore = false)"));
            }
            let art = resolve_artifact(e, &a)?;
            let dest = upath(&a, "destination")?;
            let lease = n(&a, "lease_minutes").unwrap_or(0).max(0) as u64;
            let wait = n(&a, "wait_seconds").unwrap_or(50).clamp(0, 300) as u64;
            let (tx, rx) = std::sync::mpsc::channel();
            let e2 = e.clone();
            let id = art.id.clone();
            std::thread::spawn(move || {
                let cancel = AtomicBool::new(false);
                let ctl = backend::noop_ctl(&cancel);
                let r = crate::restore::restore(&e2, &id, &crate::restore::Opts { dest: dest.as_deref(), lease_minutes: lease, ctl: &ctl });
                let _ = tx.send(r);
            });
            match rx.recv_timeout(Duration::from_secs(wait)) {
                Ok(Ok(o)) => Ok(json!({"status": "restored", "result": o})),
                Ok(Err(err)) if crate::restore::is_conflict(&err) => bail!("{err:#}"),
                Ok(Err(err)) => Err(err),
                Err(_) => Ok(
                    json!({"status": "in_progress", "artifact_id": art.id, "hint": "call list_transfers or retrieve_file again; concurrent requests share one download"}),
                ),
            }
        }
        "retrieve_project" => {
            if !e.cfg.mcp.allow_restore {
                return Err(crate::agent::denied("restore through MCP is disabled (mcp.allow_restore = false)"));
            }
            let p = upath(&a, "path")?.context("path required")?;
            e.guard.check_destination(&p.join("x"))?;
            let arts = crate::restore::artifacts_under(e, &p)?;
            anyhow::ensure!(arts.len() <= 5000, "too many files ({}); restore subdirectories", arts.len());
            let rep = crate::restore::restore_many(e, &arts, n(&a, "lease_minutes").unwrap_or(0).max(0) as u64);
            Ok(
                json!({"restored": rep.restored.len(), "bytes": rep.restored.iter().map(|r| r.bytes).sum::<u64>(), "conflicts": rep.conflicts, "failed": rep.failed}),
            )
        }
        "archive_file" | "archive_project" => {
            if !e.cfg.mcp.allow_archive {
                return Err(crate::agent::denied("archival from agents is disabled; the user can enable it with `tier policy set mcp.allow_archive true`"));
            }
            let p = upath(&a, "path")?.context("path required")?;
            let mut out = vec![];
            let mut errors = vec![];
            if name == "archive_file" {
                out.push(archive::queue_archive(e, &p, false)?);
            } else {
                let like = format!("{}/%", crate::scan::like_escape(&p.to_string_lossy()));
                let paths: Vec<String> = {
                    let db = e.db();
                    let mut st = db.prepare("SELECT path FROM files WHERE kind='file' AND action='archive' AND path LIKE ?1 ESCAPE '\\' LIMIT 5000")?;
                    let v = st.query_map([like], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
                    v
                };
                for fp in paths {
                    match archive::queue_archive(e, Path::new(&fp), false) {
                        Ok(o) => out.push(o),
                        Err(err) => errors.push(format!("{fp}: {err:#}")),
                    }
                }
            }
            // Process the queue in the background if no daemon is doing it.
            crate::agent_tools::spawn_drain(e);
            Ok(json!({"queued": out, "errors": errors, "note": "local copies are kept; eviction requires the user"}))
        }
        "pin_artifact" | "unpin_artifact" => {
            let art = resolve_artifact(e, &a)?;
            crate::restore::set_pin(e, &art, name == "pin_artifact")?;
            Ok(json!({"artifact_id": art.id, "pinned": name == "pin_artifact"}))
        }
        "acquire_lease" => {
            let p = upath(&a, "path")?.context("path required")?;
            let (full, _) = e.guard.check_destination(&p)?;
            let mins = (n(&a, "minutes").unwrap_or(60).max(1) as u64).min(e.cfg.mcp.max_lease_minutes);
            let id = crate::restore::acquire_lease(e, &full.to_string_lossy(), None, mins)?;
            Ok(json!({"lease_id": id, "path": full, "minutes": mins}))
        }
        "release_lease" => match (s(&a, "lease_id"), upath(&a, "path")?) {
            (Some(id), _) => Ok(json!({"released": crate::restore::release_lease(e, id)? as usize})),
            (None, Some(p)) => Ok(json!({"released": crate::restore::release_leases_under(e, &p, true)?})),
            (None, None) => bail!("lease_id or path is required"),
        },
        "project_preflight" => {
            let p = upath(&a, "path")?.context("path required")?;
            let restore = a.get("restore").and_then(|v| v.as_bool()).unwrap_or(false);
            let lease = n(&a, "lease_minutes").unwrap_or(if restore { 240 } else { 0 }).max(0) as u64;
            let pf = crate::agent::preflight(e, &p, restore, lease, n(&a, "reserve_bytes").unwrap_or(0).max(0) as u64, true)?;
            Ok(serde_json::to_value(pf)?)
        }
        "reserve_storage" => {
            let p = upath(&a, "path")?;
            if let Some(pp) = &p {
                e.guard.check_destination(&pp.join("x"))?;
            }
            Ok(serde_json::to_value(crate::policy::reserve(
                e,
                n(&a, "bytes").unwrap_or(0) as u64,
                p.as_ref().and_then(|x| x.to_str()),
                n(&a, "minutes").unwrap_or(60) as u64,
            )?)?)
        }
        "release_storage" => Ok(json!({"released": crate::policy::release_reservation(e, s(&a, "reservation_id").unwrap_or(""))?})),
        "transfer_status" => {
            let id = s(&a, "transfer_id").unwrap_or("");
            let t = crate::transfer::list(e, None, 10_000)?.into_iter().find(|t| t.id == id).context("no such transfer")?;
            Ok(serde_json::to_value(t)?)
        }
        "list_transfers" => Ok(json!({"transfers": crate::transfer::list(e, s(&a, "state"), limit)?})),
        "list_archives" => {
            let project = upath(&a, "project")?;
            let v = archive::find(&e.db(), "", project.as_ref().map(|p| p.to_str().unwrap_or("")), limit)?;
            Ok(json!({"artifacts": v.iter().map(compact).collect::<Vec<_>>()}))
        }
        "storage_policy_status" => Ok(serde_json::to_value(crate::policy::status(e)?)?),
        _ => bail!("unknown tool"),
    }
}

fn read_resource(e: &Engine, uri: &str) -> Result<Value> {
    match uri {
        "tierstore://workspace" => {
            let text = crate::memory::compact_workspace_summary(e, None)?;
            Ok(json!({"contents": [{"uri": uri, "mimeType": "text/plain", "text": text}]}))
        }
        "tierstore://memory" => {
            let mems = crate::memory::list_memories(e, None, 50)?;
            Ok(json!({"contents": [{"uri": uri, "mimeType": "application/json", "text": serde_json::to_string_pretty(&mems)?}]}))
        }
        "tierstore://projects" => {
            let db = e.db();
            let mut st = db.prepare("SELECT path, kind, size, regenerable_bytes, last_activity FROM projects ORDER BY size DESC LIMIT 100")?;
            let rows: Vec<Value> = st
                .query_map([], |r| {
                    Ok(json!({
                        "path": r.get::<_, String>(0)?,
                        "kind": r.get::<_, String>(1)?,
                        "size": r.get::<_, i64>(2)?,
                        "regenerable_bytes": r.get::<_, i64>(3)?,
                        "last_activity": r.get::<_, i64>(4)?,
                    }))
                })?
                .collect::<Result<_, _>>()?;
            Ok(json!({"contents": [{"uri": uri, "mimeType": "application/json", "text": serde_json::to_string_pretty(&rows)?}]}))
        }
        _ => bail!("unknown resource URI: {uri}"),
    }
}
