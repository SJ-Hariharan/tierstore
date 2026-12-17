//! Local UI + JSON API server. Binds 127.0.0.1 only, requires a bearer token stored in
//! `<data>/ui.token` (0600), rejects foreign Host headers (DNS rebinding) and sends no CORS
//! headers. Every number it serves comes from the engine's database.

use crate::daemon::{current, Shared};
use crate::engine::Engine;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::io::Read;
use std::sync::Arc;
use tiny_http::{Header, Method, Request, Response, Server};

const INDEX: &str = include_str!("../ui/index.html");
const APP_JS: &str = include_str!("../ui/app.js");
const APP_CSS: &str = include_str!("../ui/app.css");

pub fn token(data: &std::path::Path) -> Result<String> {
    let p = data.join("ui.token");
    if let Ok(t) = std::fs::read_to_string(&p) {
        let t = t.trim().to_string();
        if t.len() >= 32 {
            return Ok(t);
        }
    }
    let t = format!("{}{}", crate::util::rand_id(), crate::util::rand_id());
    crate::fsutil::write_atomic(&p, t.as_bytes(), 0o600)?;
    Ok(t)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn start(s: Shared, port: u16) -> Result<(u16, std::thread::JoinHandle<()>)> {
    let e = current(&s);
    let tok = token(&e.data_dir)?;
    let server = Server::http(("127.0.0.1", port)).or_else(|_| Server::http(("127.0.0.1", 0))).map_err(|err| anyhow::anyhow!("bind UI server: {err}"))?;
    let port = server.server_addr().to_ip().context("no ip addr")?.port();
    let server = Arc::new(server);
    let h = std::thread::spawn(move || {
        let busy = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for req in server.incoming_requests() {
            if busy.load(std::sync::atomic::Ordering::Relaxed) >= 8 {
                let _ = req.respond(Response::from_string("busy").with_status_code(503));
                continue;
            }
            busy.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let s2 = s.clone();
            let tok2 = tok.clone();
            let b2 = busy.clone();
            std::thread::spawn(move || {
                handle(req, &s2, &tok2, port);
                b2.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            });
        }
    });
    Ok((port, h))
}

fn hdr(name: &str, v: &str) -> Header {
    Header::from_bytes(name.as_bytes(), v.as_bytes()).expect("static header")
}

fn security_headers<R: Read>(r: Response<R>) -> Response<R> {
    r.with_header(hdr("X-Content-Type-Options", "nosniff"))
        .with_header(hdr("X-Frame-Options", "DENY"))
        .with_header(hdr("Referrer-Policy", "no-referrer"))
        .with_header(hdr("Cache-Control", "no-store"))
        .with_header(hdr(
            "Content-Security-Policy",
            "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
        ))
}

fn json_resp(code: u16, v: &Value) -> Response<std::io::Cursor<Vec<u8>>> {
    security_headers(Response::from_string(v.to_string()).with_status_code(code).with_header(hdr("Content-Type", "application/json")))
}

fn handle(mut req: Request, s: &Shared, tok: &str, port: u16) {
    // Host check (DNS rebinding protection).
    let host = req.headers().iter().find(|h| h.field.equiv("Host")).map(|h| h.value.as_str().to_string()).unwrap_or_default();
    if host != format!("127.0.0.1:{port}") && host != format!("localhost:{port}") {
        let _ = req.respond(json_resp(403, &json!({"error": "forbidden host"})));
        return;
    }
    let url = req.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let path = path.to_string();
    if req.method() == &Method::Get && !path.starts_with("/api/") {
        let (body, ct) = match path.as_str() {
            "/" | "/index.html" => (INDEX, "text/html; charset=utf-8"),
            "/app.js" => (APP_JS, "text/javascript; charset=utf-8"),
            "/app.css" => (APP_CSS, "text/css; charset=utf-8"),
            _ => {
                let _ = req.respond(json_resp(404, &json!({"error": "not found"})));
                return;
            }
        };
        let _ = req.respond(security_headers(Response::from_string(body).with_header(hdr("Content-Type", ct))));
        return;
    }
    let auth = req.headers().iter().find(|h| h.field.equiv("Authorization")).map(|h| h.value.as_str().to_string()).unwrap_or_default();
    let presented = auth.strip_prefix("Bearer ").unwrap_or("");
    if !ct_eq(presented.as_bytes(), tok.as_bytes()) {
        let _ = req.respond(json_resp(401, &json!({"error": "unauthorized"})));
        return;
    }
    let method = req.method().clone();
    let mut body = String::new();
    if matches!(method, Method::Post | Method::Put | Method::Delete) {
        let ct = req.headers().iter().find(|h| h.field.equiv("Content-Type")).map(|h| h.value.as_str().to_string()).unwrap_or_default();
        if !ct.starts_with("application/json") {
            let _ = req.respond(json_resp(415, &json!({"error": "content-type must be application/json"})));
            return;
        }
        if req.as_reader().take(1 << 20).read_to_string(&mut body).is_err() {
            let _ = req.respond(json_resp(400, &json!({"error": "bad body"})));
            return;
        }
    }
    let body: Value = if body.trim().is_empty() { json!({}) } else { serde_json::from_str(&body).unwrap_or(json!(null)) };
    let q = parse_query(query);
    let res = route(s, &method, &path, &q, &body);
    let resp = match res {
        Ok(v) => json_resp(200, &v),
        Err(err) => {
            let info = crate::agent::error_info(&err);
            let code = match info["code"].as_str() {
                Some("conflict") | Some("backend_in_use") => 409,
                Some("insufficient_space") => 507,
                Some("permission_denied") => 403,
                _ => 400,
            };
            json_resp(code, &json!({"error": info["message"], "code": info["code"], "next_action": info["next_action"]}))
        }
    };
    let _ = req.respond(resp);
}

fn parse_query(q: &str) -> std::collections::HashMap<String, String> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .filter_map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            Some((pct_decode(k)?, pct_decode(v)?))
        })
        .collect()
}

fn pct_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                let h = std::str::from_utf8(&b[i + 1..i + 3]).ok()?;
                out.push(u8::from_str_radix(h, 16).ok()?);
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn qi(q: &std::collections::HashMap<String, String>, k: &str, d: i64, max: i64) -> i64 {
    q.get(k).and_then(|v| v.parse::<i64>().ok()).unwrap_or(d).clamp(0, max)
}

fn ui_engine(s: &Shared) -> Arc<Engine> {
    current(s)
}

fn reload(s: &Shared) -> Result<()> {
    let ne = Engine::open("ui")?;
    *s.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(ne);
    Ok(())
}

fn artifact_json(e: &Engine, a: &crate::archive::Artifact) -> Value {
    let ocid = crate::archive::remote_ref(&e.db(), a).map(|r| r.object_cid).unwrap_or_else(|_| a.content_id.clone());
    let verified: Option<i64> = e.db().query_row("SELECT verified_at FROM objects WHERE content_id=?1", [&ocid], |r| r.get(0)).ok();
    let leased = crate::archive::is_held(&e.db(), &a.path, Some(&a.id)).unwrap_or(false) && !a.pinned;
    json!({"id": a.id, "path": a.path, "name": a.name, "project": a.project, "size": a.size, "version": a.version, "state": a.state,
           "pinned": a.pinned, "leased": leased, "content_id": a.content_id, "verified_at": verified, "created_at": a.created_at, "error": a.error})
}

fn route(s: &Shared, m: &Method, path: &str, q: &std::collections::HashMap<String, String>, body: &Value) -> Result<Value> {
    // UI actions are journaled with actor "ui".
    let e0 = ui_engine(s);
    let seg: Vec<&str> = path.trim_start_matches("/api/").split('/').collect();
    match (m, seg.as_slice()) {
        (Method::Get, ["status"]) => crate::status::status_json(&e0),
        (Method::Get, ["categories"]) => {
            let db = e0.db();
            let mut st =
                db.prepare("SELECT category, COUNT(*), COALESCE(SUM(size),0), COALESCE(SUM(alloc_size),0) FROM files GROUP BY category ORDER BY 3 DESC")?;
            let v: Vec<Value> = st
                .query_map([], |r| Ok(json!({"category": r.get::<_, String>(0)?, "files": r.get::<_, i64>(1)?, "logical_bytes": r.get::<_, i64>(2)?, "alloc_bytes": r.get::<_, i64>(3)?})))?
                .collect::<Result<_, _>>()?;
            Ok(json!(v))
        }
        (Method::Get, ["files"]) => {
            let like = format!("%{}%", crate::scan::like_escape(q.get("q").map(String::as_str).unwrap_or("")));
            let cat = q.get("category").cloned().unwrap_or_default();
            let act = q.get("action").cloned().unwrap_or_default();
            let limit = qi(q, "limit", 100, 1000);
            let off = qi(q, "offset", 0, i64::MAX);
            let db = e0.db();
            let wh = "path LIKE ?1 ESCAPE '\\' AND (?2 = '' OR category = ?2) AND (?3 = '' OR action = ?3)";
            let total: i64 = db.query_row(&format!("SELECT COUNT(*) FROM files WHERE {wh}"), rusqlite::params![like, cat, act], |r| r.get(0))?;
            let mut st = db.prepare(&format!("SELECT path, size, alloc_size, mtime, category, action, reason, nlink, kind, file_count FROM files WHERE {wh} ORDER BY size DESC LIMIT ?4 OFFSET ?5"))?;
            let items: Vec<Value> = st
                .query_map(rusqlite::params![like, cat, act, limit, off], |r| {
                    Ok(json!({"path": r.get::<_, String>(0)?, "size": r.get::<_, i64>(1)?, "alloc_size": r.get::<_, i64>(2)?, "mtime": r.get::<_, i64>(3)?,
                        "category": r.get::<_, String>(4)?, "action": r.get::<_, String>(5)?, "reason": r.get::<_, String>(6)?, "nlink": r.get::<_, i64>(7)?,
                        "kind": r.get::<_, String>(8)?, "file_count": r.get::<_, i64>(9)?}))
                })?
                .collect::<Result<_, _>>()?;
            Ok(json!({"total": total, "items": items}))
        }
        (Method::Get, ["projects"]) => {
            let db = e0.db();
            let mut st = db.prepare("SELECT path, kind, size, last_activity, regenerable_bytes, git FROM projects ORDER BY size DESC LIMIT 1000")?;
            let v: Vec<Value> = st
                .query_map([], |r| {
                    let g: Option<String> = r.get(5)?;
                    Ok(json!({"path": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?, "size": r.get::<_, i64>(2)?, "last_activity": r.get::<_, i64>(3)?,
                        "regenerable_bytes": r.get::<_, i64>(4)?, "git": g.and_then(|s| serde_json::from_str::<Value>(&s).ok())}))
                })?
                .collect::<Result<_, _>>()?;
            Ok(json!(v))
        }
        (Method::Get, ["duplicates"]) => Ok(serde_json::to_value(crate::scan::find_duplicates(&e0)?)?),
        (Method::Post, ["scan"]) => {
            let t0 = std::time::Instant::now();
            let e = Engine::open("ui")?;
            let st = crate::scan::scan_all(&e)?;
            Ok(
                json!({"files": st.iter().map(|x| x.files).sum::<u64>(), "bytes": st.iter().map(|x| x.logical_bytes).sum::<u64>(), "duration_ms": t0.elapsed().as_millis() as u64, "scans": st}),
            )
        }
        (Method::Post, ["plan"]) => Ok(serde_json::to_value(crate::plan::build(&Engine::open("ui")?, true)?)?),
        (Method::Get, ["plan", "latest"]) => Ok(serde_json::to_value(crate::plan::load(&e0, None)?)?),
        (Method::Post, ["plan", id, "execute"]) => {
            let items: Option<Vec<u32>> = body.get("items").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_u64().map(|n| n as u32)).collect());
            let exclude: Vec<String> =
                body.get("exclude").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            anyhow::ensure!(items.as_ref().map(|v| !v.is_empty()).unwrap_or(false), "select at least one item explicitly");
            let e = Engine::open("ui")?;
            let r = crate::plan::execute(&e, id, items.as_deref(), &exclude)?;
            Ok(
                json!({"queued": r.queued, "evicted": r.evicted, "cleaned": r.cleaned, "deduped": r.deduped, "reclaimed_now_bytes": r.reclaimed_now_bytes, "skipped": r.skipped}),
            )
        }
        (Method::Get, ["transfers"]) => {
            Ok(serde_json::to_value(crate::transfer::list(&e0, q.get("state").map(String::as_str).filter(|s| !s.is_empty()), qi(q, "limit", 200, 1000))?)?)
        }
        (Method::Post, ["transfers", "pause_all"]) => {
            crate::transfer::set_global_pause(&Engine::open("ui")?, true)?;
            Ok(json!({"ok": true}))
        }
        (Method::Post, ["transfers", "resume_all"]) => {
            crate::transfer::set_global_pause(&Engine::open("ui")?, false)?;
            Ok(json!({"ok": true}))
        }
        (Method::Post, ["transfers", id, op]) if ["pause", "resume", "cancel", "retry"].contains(op) => {
            let st = crate::transfer::control(&Engine::open("ui")?, id, op)?;
            Ok(json!({"ok": true, "state": st}))
        }
        (Method::Get, ["archives"]) => {
            let v = crate::archive::find(
                &e0.db(),
                q.get("q").map(String::as_str).unwrap_or(""),
                q.get("project").map(String::as_str).filter(|s| !s.is_empty()),
                qi(q, "limit", 200, 2000),
            )?;
            Ok(json!(v.iter().map(|a| artifact_json(&e0, a)).collect::<Vec<_>>()))
        }
        (Method::Post, ["archives", id, op]) => {
            let e = Engine::open("ui")?;
            let a = crate::archive::load(&e.db(), id)?;
            match *op {
                "restore" => {
                    let dest = body.get("dest").and_then(|d| d.as_str()).filter(|d| !d.is_empty()).map(crate::paths::parse_untrusted).transpose()?;
                    let cancel = std::sync::atomic::AtomicBool::new(false);
                    let ctl = crate::backend::noop_ctl(&cancel);
                    let keep_both = body.get("keep_both").and_then(|v| v.as_bool()).unwrap_or(false);
                    let o = match crate::restore::restore(&e, &a.id, &crate::restore::Opts { dest: dest.as_deref(), lease_minutes: 0, ctl: &ctl }) {
                        Err(x) if keep_both && crate::restore::is_conflict(&x) => {
                            let alt = crate::restore::keep_both_path(dest.as_deref().unwrap_or(std::path::Path::new(&a.path)));
                            crate::restore::restore(&e, &a.id, &crate::restore::Opts { dest: Some(&alt), lease_minutes: 0, ctl: &ctl })?
                        }
                        r => r?,
                    };
                    Ok(json!({"ok": true, "state": "restored", "path": o.path, "method": o.method}))
                }
                "pin" | "unpin" => {
                    crate::restore::set_pin(&e, &a, *op == "pin")?;
                    Ok(json!({"ok": true, "state": a.state}))
                }
                "verify" => match crate::archive::verify_artifact(&e, &a.id) {
                    Ok(m) => Ok(json!({"ok": true, "state": a.state, "method": m})),
                    Err(err) => Ok(json!({"ok": false, "state": crate::archive::load(&e.db(), &a.id)?.state, "error": format!("{err:#}")})),
                },
                _ => anyhow::bail!("unknown action"),
            }
        }
        (Method::Get, ["policy"]) => {
            let mut v = serde_json::to_value(&e0.cfg)?;
            v["roots"] = json!(e0.guard.roots());
            v["status"] = serde_json::to_value(crate::policy::status(&e0)?)?;
            Ok(v)
        }
        (Method::Put, ["policy"]) => {
            let mut patch = body.clone();
            if let Some(o) = patch.as_object_mut() {
                o.remove("roots");
                o.remove("status");
                anyhow::ensure!(!o.contains_key("backend"), "change the backend with POST /api/backend (it refuses to silently replace a configured one)");
            }
            let mut e = Engine::open("ui")?;
            let c = e.cfg.merge_json(&patch)?;
            e.set_config(c)?;
            reload(s)?;
            let mut v = serde_json::to_value(&e.cfg)?;
            v["roots"] = json!(e.guard.roots());
            Ok(v)
        }
        (Method::Post, ["roots"]) | (Method::Delete, ["roots"]) => {
            let p = crate::paths::parse_untrusted(body.get("path").and_then(|v| v.as_str()).unwrap_or(""))?;
            let mut e = Engine::open("ui")?;
            if *m == Method::Post {
                e.add_root(&p, false)?;
            } else {
                e.remove_root(&p)?;
            }
            reload(s)?;
            Ok(json!({"ok": true}))
        }
        (Method::Get, ["agents"]) => {
            let exe = std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| "tier".into());
            let leases: Vec<Value> = {
                let db = e0.db();
                let mut st = db.prepare("SELECT id, path, holder, expires_at FROM leases WHERE expires_at > ?1 ORDER BY expires_at")?;
                let v = st
                    .query_map([crate::util::now()], |r| {
                        Ok(json!({"id": r.get::<_, String>(0)?, "path": r.get::<_, String>(1)?, "holder": r.get::<_, String>(2)?, "expires_at": r.get::<_, i64>(3)?}))
                    })?
                    .collect::<Result<_, _>>()?;
                v
            };
            let res: Vec<Value> = {
                let db = e0.db();
                let mut st = db.prepare("SELECT id, holder, bytes, path, expires_at FROM reservations WHERE expires_at > ?1")?;
                let v = st
                    .query_map([crate::util::now()], |r| Ok(json!({"id": r.get::<_, String>(0)?, "holder": r.get::<_, String>(1)?, "bytes": r.get::<_, i64>(2)?, "path": r.get::<_, Option<String>>(3)?, "expires_at": r.get::<_, i64>(4)?})))?
                    .collect::<Result<_, _>>()?;
                v
            };
            let mut recent = crate::journal::recent(&e0.db(), 50, Some("mcp:"))?;
            let more = crate::journal::recent(&e0.db(), 50, Some("agent:"))?;
            recent.extend(more);
            recent.sort_by_key(|x| std::cmp::Reverse(x.id));
            recent.truncate(50);
            Ok(json!({
                "mcp_command": format!("{exe} mcp"),
                "snippets": crate::integrations::snippets(&exe),
                "leases": leases,
                "reservations": res,
                "recent": recent,
            }))
        }
        (Method::Get, ["proposals"]) => {
            let st = q.get("state").map(String::as_str).filter(|s| *s != "all");
            let v = crate::proposals::list(&e0, st, None, qi(q, "limit", 100, 500))?;
            let pending = crate::proposals::list(&e0, Some("pending"), None, 500)?.len();
            Ok(json!({"pending": pending, "proposals": v.iter().map(|p| crate::agent_tools::proposal_json(p, 500)).collect::<Vec<_>>()}))
        }
        (Method::Post, ["proposals", id, op]) if ["approve", "reject"].contains(op) => {
            let e = Engine::open("ui")?;
            let p = crate::proposals::decide(&e, id, *op == "approve")?;
            Ok(crate::agent_tools::proposal_json(&p, 500))
        }
        (Method::Get, ["automation"]) => Ok(crate::status::budgets_json(&e0)?["automation"].clone()),
        (Method::Post, ["automation", op]) if ["pause", "resume"].contains(op) => {
            let reason = body.get("reason").and_then(|v| v.as_str()).map(|r| r.chars().take(200).collect::<String>());
            crate::archive::set_paused(&e0, *op == "pause", reason.as_deref())?;
            Ok(crate::status::budgets_json(&e0)?["automation"].clone())
        }
        (Method::Get, ["agent_tokens"]) => Ok(json!({"agents": crate::access::list(&e0)?, "default_scopes": e0.cfg.mcp.default_scopes})),
        (Method::Post, ["undo", id]) => {
            let a = crate::archive::load(&e0.db(), id)?;
            anyhow::ensure!(matches!(a.state.as_str(), "quarantined" | "evicted"), "{} is {}: nothing to undo", a.path, a.state);
            let e = Engine::open("ui")?;
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let ctl = crate::backend::noop_ctl(&cancel);
            let o = crate::restore::restore(&e, &a.id, &crate::restore::Opts { dest: None, lease_minutes: 0, ctl: &ctl })?;
            crate::journal::log(&e.db(), &e.actor, "undo_eviction", Some(&a.path), Some(&a.id), json!({"method": o.method}))?;
            Ok(serde_json::to_value(o)?)
        }
        (Method::Get, ["journal"]) => Ok(serde_json::to_value(crate::journal::recent(&e0.db(), qi(q, "limit", 200, 5000), None)?)?),
        (Method::Get, ["recovery"]) => {
            let last: Value = crate::db::kv_get(&e0.db(), "last_recovery")?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!(null));
            let db = e0.db();
            let list = |sql: &str| -> Result<Vec<Value>> {
                let mut st = db.prepare(sql)?;
                let v = st
                    .query_map([], |r| Ok(json!({"id": r.get::<_, String>(0)?, "path": r.get::<_, String>(1)?, "error": r.get::<_, Option<String>>(2)?, "at": r.get::<_, Option<i64>>(3)?})))?
                    .collect::<Result<_, _>>()?;
                Ok(v)
            };
            Ok(json!({
                "last_run": last.get("ts"),
                "recovered": last.get("report"),
                "conflicts": list("SELECT id, dest, error, finished_at FROM restores WHERE state='conflict' ORDER BY started_at DESC LIMIT 100")?,
                "failed": list("SELECT id, path, error, updated_at FROM transfers WHERE state='failed' ORDER BY updated_at DESC LIMIT 100")?,
                "missing_remote": list("SELECT id, path, error, updated_at FROM artifacts WHERE state IN ('missing_remote','corrupt_remote') ORDER BY updated_at DESC LIMIT 100")?,
            }))
        }
        (Method::Get, ["remotes"]) => {
            let rclone = crate::backend::rclone::find_rclone(e0.cfg.backend.rclone_bin.as_deref());
            let names = rclone.as_deref().and_then(|r| crate::setup::rclone_remotes(r, e0.cfg.backend.rclone_config.as_deref())).unwrap_or_default();
            Ok(json!({"rclone": rclone, "remotes": names, "current": e0.cfg.backend.remote, "kind": e0.cfg.backend.kind}))
        }
        (Method::Get, ["setup"]) => Ok(crate::setup::report(&e0, q.get("check").map(|v| v == "1").unwrap_or(false))),
        (Method::Post, ["backend"]) => {
            let remote = body.get("remote").and_then(|v| v.as_str()).unwrap_or("");
            let replace = body.get("replace_backend").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut e = Engine::open("ui")?;
            let msg = crate::setup::set_rclone_backend(&mut e, remote, replace)?;
            reload(s)?;
            Ok(json!({"ok": true, "message": msg}))
        }
        (Method::Get, ["reclaim"]) => {
            let items = crate::archive::reclaim_candidates(&e0)?;
            let snaps = e0.guard.roots().first().and_then(|r| crate::archive::local_snapshot_count(r));
            Ok(json!({"items": items, "estimated_bytes": items.iter().map(|i| i.alloc_bytes).sum::<u64>(), "local_snapshots": snaps,
                      "grace_hours": e0.cfg.archive.quarantine_hours,
                      "warning": "After this, archived files exist only in the cloud (not a backup). Regenerable directories must be rebuilt."}))
        }
        (Method::Post, ["reclaim"]) => {
            // Explicit list + explicit confirmation: the UI must send the exact ids it showed.
            anyhow::ensure!(body.get("confirm").and_then(|v| v.as_bool()) == Some(true), "confirmation required");
            let ids: Vec<String> =
                body.get("ids").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            anyhow::ensure!(!ids.is_empty(), "select at least one item explicitly");
            let e = Engine::open("ui")?;
            Ok(serde_json::to_value(crate::archive::reclaim_now(&e, Some(&ids))?)?)
        }
        (Method::Get, ["alerts"]) => {
            let all = q.get("all").map(|v| v == "1" || v == "true").unwrap_or(false);
            Ok(serde_json::to_value(crate::alerts::list(&e0, all, qi(q, "limit", 50, 200))?)?)
        }
        (Method::Get, ["reproducibles"]) => Ok(serde_json::to_value(crate::repro::list(
            &e0,
            q.get("project").map(String::as_str).filter(|s| !s.is_empty()),
            q.get("state").map(String::as_str).filter(|s| !s.is_empty()),
            qi(q, "limit", 100, 500),
        )?)?),
        (Method::Get, ["context"]) => {
            let p = crate::paths::parse_untrusted(q.get("path").map(String::as_str).unwrap_or(""))?;
            crate::context::project_context(&e0, &p)
        }
        (Method::Get, ["explain"]) => {
            let p = crate::paths::parse_untrusted(q.get("path").map(String::as_str).unwrap_or(""))?;
            crate::context::explain_path(&e0, &p)
        }
        _ => anyhow::bail!("unknown endpoint {path}"),
    }
}
