//! Process-level tests: crash (SIGKILL) recovery, the daemon (watcher, workers, UI API, SIGTERM),
//! and the MCP protocol over real stdio.

mod common;
use common::*;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

fn run_json(t: &T, args: &[&str]) -> Value {
    let o = t.cmd().arg("--json").args(args).output().unwrap();
    assert!(o.status.success(), "tier {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice(&o.stdout).unwrap_or_else(|_| panic!("not json: {}", String::from_utf8_lossy(&o.stdout)))
}

fn wait_until(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

// 6 + 19. Process termination mid-upload; recovery restarts it; nothing is lost or evicted early.
#[test]
fn s06_sigkill_mid_upload_then_recover() {
    let t = T::new();
    let c = data(300, 16 * 1024 * 1024);
    let p = t.write("big/archive.tar", &c, 60);
    run_json(&t, &["archive", "--evict", p.to_str().unwrap()]);
    let mut child = t
        .cmd()
        .args(["transfers", "run"])
        .env("TIERSTORE_ALLOW_FAULTS", "1")
        .env("TIERSTORE_FAULTS", "put_delay_ms=250")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let e = t.engine();
    assert!(wait_until(10, || e.db().query_row("SELECT bytes_done FROM transfers", [], |r| r.get::<_, i64>(0)).unwrap_or(0) > 0), "upload started");
    child.kill().unwrap(); // SIGKILL
    child.wait().unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), c, "original intact after crash");
    let st: String = e.db().query_row("SELECT state FROM transfers", [], |r| r.get(0)).unwrap();
    assert_eq!(st, "running", "row still claims running (dead worker)");
    assert!(t.remote_objects().is_empty());
    // A fresh run recovers the dead transfer, cleans the orphaned staging upload, and completes.
    let o = t.cmd().args(["transfers", "run"]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let a: Value = run_json(&t, &["info", p.to_str().unwrap()]);
    assert_eq!(a["artifact"]["state"], "evicted");
    assert_eq!(std::fs::read_dir(t.remote.join("staging")).map(|d| d.count()).unwrap_or(0), 0, "no orphaned staging data");
    let o = t.cmd().args(["restore", p.to_str().unwrap()]).output().unwrap();
    assert!(o.status.success());
    assert_eq!(std::fs::read(&p).unwrap(), c);
}

fn http(port: u16, method: &str, path: &str, token: &str, body: Option<&str>) -> (u16, Value) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let b = body.unwrap_or("");
    let req =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len());
    s.write_all(req.as_bytes()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let code: u16 = out.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = out.split_once("\r\n\r\n").map(|x| x.1).unwrap_or("");
    (code, serde_json::from_str(body).unwrap_or(Value::Null))
}

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// 12 (daemon path), 19, 21: the daemon watches, uploads, serves the same state over the UI API,
// and shuts down cleanly on SIGTERM.
#[test]
fn daemon_watch_upload_ui_and_shutdown() {
    let t = T::new();
    let d = Daemon(t.cmd().args(["daemon", "--port", "0"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    let info_path = t.data.join("daemon.json");
    assert!(wait_until(15, || info_path.exists()), "daemon started");
    let info: Value = serde_json::from_slice(&std::fs::read(&info_path).unwrap()).unwrap();
    let port = info["ui_port"].as_u64().unwrap() as u16;
    let token = std::fs::read_to_string(t.data.join("ui.token")).unwrap();

    // Security: wrong token, wrong host.
    assert_eq!(http(port, "GET", "/api/status", "wrong", None).0, 401);
    {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(format!("GET /api/status HTTP/1.1\r\nHost: evil.example:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n").as_bytes())
            .unwrap();
        let mut o = String::new();
        s.read_to_string(&mut o).unwrap();
        assert!(o.starts_with("HTTP/1.1 403"), "DNS-rebinding host rejected");
    }

    // New file → watcher → classified row.
    std::thread::sleep(Duration::from_millis(1500)); // let FSEvents register the root
    let p = t.write("Downloads/fresh-download.iso", &data(310, 64 * 1024), 0);
    let found = wait_until(20, || {
        let (_, v) = http(port, "GET", "/api/files?q=fresh-download", &token, None);
        v["total"].as_i64().unwrap_or(0) == 1
    });
    assert!(found, "watcher picked up the new file");

    // CLI action → daemon workers upload → UI API sees it.
    let o = t.cmd().args(["archive", p.to_str().unwrap()]).output().unwrap();
    assert!(o.status.success());
    let archived = wait_until(20, || {
        let (_, v) = http(port, "GET", "/api/archives?q=fresh-download", &token, None);
        v.as_array().and_then(|a| a.first()).map(|a| a["state"] == "archived").unwrap_or(false)
    });
    assert!(archived, "daemon processed the CLI-queued upload");
    let (code, st) = http(port, "GET", "/api/status", &token, None);
    assert_eq!(code, 200);
    assert_eq!(st["archive"]["artifacts"], 1);
    assert_eq!(st["daemon"]["running"], true);
    // Mutating endpoint requires explicit item selection.
    let (_, plan) = http(port, "POST", "/api/plan", &token, Some("{}"));
    let (code, _) = http(port, "POST", &format!("/api/plan/{}/execute", plan["id"].as_str().unwrap()), &token, Some("{}"));
    assert_eq!(code, 400);
    // Approval queue over the API: an agent proposes, the UI approves, it runs as the agent.
    let f = t.write("ui/old.bin", &data(77, 20_000), 200);
    {
        let e = t.engine();
        tierstore::archive::queue_archive(&e, &f, false).unwrap();
        drain(&e);
    }
    let mut sess = tierstore::mcp::Session::new(&t.data, "codex", None);
    let (_, pv) = sess.call("propose_action", json!({"action": "evict", "paths": [f]}));
    assert_eq!(pv["state"], "pending", "{pv}");
    let (code, q) = http(port, "GET", "/api/proposals?state=pending", &token, None);
    assert_eq!(code, 200);
    assert_eq!(q["pending"], 1);
    let pid = pv["proposal_id"].as_str().unwrap();
    let (code, r) = http(port, "POST", &format!("/api/proposals/{pid}/approve"), &token, Some("{}"));
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["state"], "executed");
    assert!(!f.exists());
    let (code, again) = http(port, "POST", &format!("/api/proposals/{pid}/reject"), &token, Some("{}"));
    assert_eq!(code, 400, "a decided proposal cannot be decided again: {again}");
    let (_, a) = http(port, "POST", "/api/automation/pause", &token, Some(r#"{"reason":"test"}"#));
    assert_eq!(a["paused"], true);
    let (_, a) = http(port, "POST", "/api/automation/resume", &token, Some("{}"));
    assert_eq!(a["paused"], false);
    let aid = r["items"][0]["path"].as_str().map(|_| ()).and_then(|_| {
        let e = t.engine();
        let a = tierstore::archive::resolve(&e.db(), &f.to_string_lossy(), None).ok()?;
        Some(a.id)
    });
    let (code, _) = http(port, "POST", &format!("/api/undo/{}", aid.unwrap()), &token, Some("{}"));
    assert_eq!(code, 200);
    assert!(f.exists(), "undo from the UI");
    // Static UI is served with a CSP.
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").as_bytes()).unwrap();
    let mut o = String::new();
    s.read_to_string(&mut o).unwrap();
    assert!(o.contains("Content-Security-Policy") && o.contains("<html"));

    // SIGTERM → clean exit.
    let pid = d.0.id() as i32;
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let mut d = d;
    let st = wait_until(10, || matches!(d.0.try_wait(), Ok(Some(_))));
    assert!(st, "daemon exited on SIGTERM");
    assert!(!info_path.exists());
}

struct Mcp {
    child: Child,
    out: BufReader<std::process::ChildStdout>,
}

// Agent token over a real stdio session: scopes come from the token, invalid tokens get nothing.
#[test]
fn mcp_agent_token_scopes_over_stdio() {
    let t = T::new();
    let tok = {
        let e = t.engine();
        tierstore::access::add(&e, "reader", &tierstore::access::parse_scopes("read").unwrap(), None).unwrap()
    };
    for (token, status_ok) in [(tok.as_str(), true), ("tsk_bogus", false)] {
        let mut child =
            t.cmd().arg("mcp").env("TIERSTORE_AGENT_TOKEN", token).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let mut m = Mcp { child, out };
        let r = m.call(1, "storage_status", json!({}));
        assert_eq!(r["result"]["isError"], !status_ok, "{r}");
        let r = m.call(2, "ensure_local", json!({"paths": [t.root.join("x").to_string_lossy()]}));
        assert_eq!(r["result"]["structuredContent"]["error"]["code"], "permission_denied", "{r}");
        if status_ok {
            let r = m.call(3, "my_journal", json!({}));
            assert_eq!(r["result"]["structuredContent"]["actor"], "agent:reader");
        }
    }
}

impl Mcp {
    fn start(t: &T) -> Mcp {
        let mut child = t.cmd().arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Mcp { child, out }
    }
    fn send(&mut self, v: &Value) {
        let s = self.child.stdin.as_mut().unwrap();
        writeln!(s, "{v}").unwrap();
        s.flush().unwrap();
    }
    fn raw(&mut self, line: &str) {
        let s = self.child.stdin.as_mut().unwrap();
        writeln!(s, "{line}").unwrap();
    }
    fn recv(&mut self) -> Value {
        let mut l = String::new();
        self.out.read_line(&mut l).unwrap();
        serde_json::from_str(&l).unwrap_or_else(|_| panic!("bad line {l:?}"))
    }
    fn call(&mut self, id: i64, name: &str, args: Value) -> Value {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": args}}));
        let r = self.recv();
        assert_eq!(r["id"], id);
        r
    }
}
impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn mcp_protocol_legacy_and_modern() {
    let t = T::new();
    let p = t.write("proj/data/train.parquet", &data(320, 200_000), 60);
    {
        let e = t.engine();
        tierstore::archive::queue_archive(&e, &p, true).unwrap();
        drain(&e);
    }
    assert!(!p.exists());
    let mut m = Mcp::start(&t);
    // Modern stateless discovery.
    m.send(&json!({"jsonrpc": "2.0", "id": "d1", "method": "server/discover", "params": {"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientInfo": {"name": "probe", "version": "1"}}}}));
    let r = m.recv();
    assert_eq!(r["id"], "d1");
    assert!(r["result"]["supportedVersions"].as_array().unwrap().contains(&json!("2026-07-28")));
    assert_eq!(r["result"]["resultType"], "complete");
    // Unsupported version is a protocol error, not a crash.
    m.send(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {"_meta": {"io.modelcontextprotocol/protocolVersion": "1999-01-01"}}}));
    let r = m.recv();
    assert!(r["error"]["data"]["supported"].is_array());
    // Legacy handshake.
    m.send(&json!({"jsonrpc": "2.0", "id": 3, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "claude-code", "version": "x"}}}));
    let r = m.recv();
    assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
    assert!(r["result"]["capabilities"]["tools"].is_object());
    m.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})); // no response expected
    m.send(&json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list"}));
    let r = m.recv();
    assert_eq!(r["id"], 4, "notification produced no response");
    let tools = r["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 44);
    for name in [
        "ensure_local",
        "propose_action",
        "path_state",
        "undo_eviction",
        "space_report",
        "cold_candidates",
        "drive_usage",
        "disk_usage",
        "project_context",
        "explain_path",
        "optimize_project",
        "annotate_path",
        "register_reproducible",
        "list_reproducibles",
        "regenerate_artifact",
        "storage_history",
    ] {
        assert!(tools.iter().any(|t| t["name"] == name), "missing {name}");
    }
    assert!(tools.iter().any(|t| t["name"] == "project_preflight"));
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
    }
    // Real tool calls.
    let r = m.call(5, "find_artifacts", json!({"query": "train"}));
    assert_eq!(r["result"]["isError"], false);
    let arts = r["result"]["structuredContent"]["artifacts"].as_array().unwrap();
    assert_eq!(arts.len(), 1);
    assert_eq!(arts[0]["state"], "evicted");
    let id = arts[0]["artifact_id"].as_str().unwrap().to_string();
    let r = m.call(6, "retrieve_file", json!({"artifact_id": id, "lease_minutes": 30}));
    assert_eq!(r["result"]["structuredContent"]["status"], "restored", "{r}");
    assert!(p.exists());
    let r = m.call(7, "storage_status", json!({}));
    assert_eq!(r["result"]["isError"], false);
    // Validation failures are tool errors the model can see.
    for (i, (name, args)) in [
        ("find_artifacts", json!({"query": "x", "bogus": 1})),
        ("find_artifacts", json!({})),
        ("retrieve_file", json!({"path": "relative/path"})),
        ("retrieve_file", json!({"path": format!("{}/../x", t.root.display())})),
        ("retrieve_file", json!({"artifact_id": id, "destination": t.outside.join("x").to_string_lossy()})),
        ("archive_file", json!({"path": p.to_string_lossy()})),
        ("acquire_lease", json!({"path": "/etc/passwd"})),
        ("list_transfers", json!({"limit": 100000})),
        ("artifact_info", json!({"artifact_id": "'; DROP TABLE artifacts; --"})),
    ]
    .into_iter()
    .enumerate()
    {
        let r = m.call(100 + i as i64, name, args.clone());
        assert_eq!(r["result"]["isError"], true, "{name} {args} -> {r}");
        let err = &r["result"]["structuredContent"]["error"];
        assert!(err["code"].is_string() && err["next_action"].is_string(), "structured error: {r}");
    }
    let r = m.call(150, "archive_file", json!({"path": p.to_string_lossy()}));
    assert_eq!(r["result"]["structuredContent"]["error"]["code"], "permission_denied", "{r}");
    assert!(!t.outside.join("x").exists());
    // Unknown tool / method → JSON-RPC errors.
    let r = m.call(200, "rm_rf", json!({}));
    assert!(r["error"].is_object());
    m.send(&json!({"jsonrpc": "2.0", "id": 201, "method": "resources/list"}));
    assert_eq!(m.recv()["result"]["resources"].as_array().unwrap().len(), 3);
    m.send(&json!({"jsonrpc": "2.0", "id": 202, "method": "prompts/list"}));
    assert_eq!(m.recv()["error"]["code"], -32601);
    m.raw("{not json");
    assert_eq!(m.recv()["error"]["code"], -32700);
    // The DB survived the injection attempt and journaled the agent's actions.
    let e = t.engine();
    let n: i64 = e.db().query_row("SELECT COUNT(*) FROM journal WHERE actor='mcp:claude-code' AND op='restored'", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 1);
}
