#!/usr/bin/env python3
"""Exercise the tierstore MCP server over stdio exactly as an agent would.

  --real      read-only calls against the user's real installation (no writes, no transfers)
  (default)   full agent flow in an isolated TIERSTORE_HOME + temp root with a local backend:
              archive disabled -> enabled (copy-only) -> human evicts -> preflight/restore with
              lease + reservation -> release; also checks that evict/purge/delete tools do not exist.

Usage: scripts/mcp_check.py --tier ~/.local/bin/tier [--real] [--project DIR]
"""
import argparse, hashlib, json, os, subprocess, sys, tempfile, time

ap = argparse.ArgumentParser()
ap.add_argument("--tier", required=True)
ap.add_argument("--real", action="store_true")
ap.add_argument("--project", default=None)
a = ap.parse_args()
results = []


class Mcp:
    def __init__(self, env):
        self.p = subprocess.Popen([a.tier, "mcp"], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.n = 0

    def rpc(self, method, params=None):
        self.n += 1
        msg = {"jsonrpc": "2.0", "id": self.n, "method": method}
        if params is not None:
            msg["params"] = params
        self.p.stdin.write(json.dumps(msg) + "\n")
        self.p.stdin.flush()
        line = self.p.stdout.readline()
        return json.loads(line)

    def notify(self, method):
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": method}) + "\n")
        self.p.stdin.flush()

    def call(self, name, args=None):
        r = self.rpc("tools/call", {"name": name, "arguments": args or {}})
        res = r.get("result", {})
        text = "".join(c.get("text", "") for c in res.get("content", []))
        try:
            body = json.loads(text)
        except Exception:
            body = text
        return bool(res.get("isError")), body, r.get("error")

    def close(self):
        self.p.stdin.close()
        self.p.wait(timeout=10)


def check(name, cond, detail=""):
    results.append({"check": name, "ok": bool(cond), "detail": detail})
    print(f"[{'ok ' if cond else 'FAIL'}] {name}  {str(detail)[:150]}", flush=True)


def start(env):
    m = Mcp(env)
    t = time.time()
    init = m.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "mcp_check", "version": "1"}})
    m.notify("notifications/initialized")
    check("initialize", "result" in init, f"{(time.time() - t) * 1000:.0f} ms, server {init.get('result', {}).get('serverInfo')}")
    tools = [t["name"] for t in m.rpc("tools/list")["result"]["tools"]]
    check("tools/list has no purge/delete/clean/reclaim tool", not any(k in t for t in tools for k in ("purge", "delete", "clean", "reclaim")), tools)
    return m, tools


if a.real:
    env = dict(os.environ)
    env.pop("TIERSTORE_HOME", None)
    m, tools = start(env)
    for name, args in [("storage_status", {}), ("storage_policy_status", {}), ("list_archives", {"limit": 5}), ("list_transfers", {"limit": 5}),
                       ("find_artifacts", {"query": "pilot"})]:
        err, body, rpcerr = m.call(name, args)
        check(f"real {name}", not err and not rpcerr, json.dumps(body)[:140])
    if a.project:
        err, body, _ = m.call("project_preflight", {"path": a.project})
        check("real project_preflight (no restore)", not err, json.dumps(body)[:160])
    err, body, _ = m.call("archive_file", {"path": os.path.expanduser("~/Downloads/does-not-matter")})
    check("real archive_file is refused (mcp.allow_archive=false)", err and "disabled" in json.dumps(body), json.dumps(body)[:160])
    err, body, rpcerr = m.call("evict_file", {"path": "/x"})
    check("real unknown evict tool rejected", err or rpcerr, json.dumps(body or rpcerr)[:120])
    m.close()
else:
    work = tempfile.mkdtemp(prefix="tierstore-mcp-")
    home, root, remote = (os.path.join(work, x) for x in ("home", "root", "remote"))
    for d in (home, root, remote):
        os.makedirs(d)
    env = {
        k: v
        for k, v in os.environ.items()
        if k not in ("CLAUDECODE", "CLAUDE_CODE", "CODEX_CI", "CODEX_SANDBOX", "ANTIGRAVITY_AGENT", "NEON_AGENT", "CURSOR_AGENT", "TIERSTORE_AGENT")
    }
    env["TIERSTORE_HOME"] = home

    def tier(*args):
        r = subprocess.run([a.tier, *args], env=env, capture_output=True, text=True)
        assert r.returncode == 0, f"tier {args}: {r.stderr}"
        return r.stdout

    tier("backend", "set-local", remote)
    tier("policy", "set", "budgets.min_free_bytes", "0")
    tier("policy", "set", "budgets.cloud_min_free_bytes", "0")
    tier("roots", "add", root)
    proj = os.path.join(root, "proj")
    os.makedirs(os.path.join(proj, "data"))
    subprocess.run(["git", "init", "-q", proj])
    f = os.path.join(proj, "data", "weights.bin")
    content = os.urandom(3 << 20)
    open(f, "wb").write(content)
    h = hashlib.sha256(content).hexdigest()
    tier("scan")

    m, tools = start(env)
    err, body, _ = m.call("archive_file", {"path": f})
    check("archive_file refused while mcp.allow_archive=false", err and body.get("code") == "denied" if isinstance(body, dict) else err, body)
    m.close()

    tier("policy", "set", "mcp.allow_archive", "true")
    tier("policy", "set", "mcp.default_scopes", '["read","reserve","lease","propose","restore","annotate","archive"]')
    m, tools = start(env)
    err, body, _ = m.call("archive_file", {"path": f})
    check("archive_file queued (copy-only) when enabled", not err, body)
    # The MCP server uploads in a background thread; wait for it (an agent would poll transfer_status).
    t0 = time.time()
    while time.time() - t0 < 120:
        _, info, _ = m.call("artifact_info", {"path": f})
        st = (info.get("artifact") or {}).get("state") if isinstance(info, dict) else None
        if st == "archived":
            break
        time.sleep(0.5)
    check("agent archive reached 'archived' (uploaded + verified + manifest)", st == "archived", f"{st} after {time.time() - t0:.1f}s")
    check("local copy kept after agent archive", os.path.exists(f) and hashlib.sha256(open(f, "rb").read()).hexdigest() == h)
    err, body, _ = m.call("find_artifacts", {"query": "weights"})
    check("find_artifacts shows on_disk", not err and "on_disk" in json.dumps(body), json.dumps(body)[:160])

    # Git safety: an untracked, non-ignored file inside a work tree is never evicted.
    r = subprocess.run([a.tier, "evict", f, "--yes"], env=env, capture_output=True, text=True)
    check("evict refused for untracked file in git work tree", r.returncode != 0 and os.path.exists(f), (r.stderr or r.stdout).strip()[:120])
    open(os.path.join(proj, ".gitignore"), "w").write("data/\n")
    # Only the human can evict.
    tier("evict", f, "--yes")
    tier("reclaim", "--yes")
    check("human evict+reclaim removed local copy", not os.path.exists(f))
    err, body, _ = m.call("project_preflight", {"path": proj})
    check("preflight lists the cloud-only file", not err and "weights.bin" in json.dumps(body), json.dumps(body)[:160])
    err, body, _ = m.call("project_preflight", {"path": proj, "restore": True, "lease_minutes": 30, "reserve_bytes": 1 << 20})
    restored = os.path.exists(f) and hashlib.sha256(open(f, "rb").read()).hexdigest() == h
    check("preflight restore + lease + reservation", not err and restored and body.get("reservation"), json.dumps(body)[:200])
    rid = (body.get("reservation") or {}).get("reservation_id")
    err2, b2, _ = m.call("release_storage", {"reservation_id": rid})
    check("release_storage", not err2, b2)
    err3, b3, _ = m.call("release_lease", {"path": proj})
    check("release_lease (own leases only)", not err3, b3)
    err, body, _ = m.call("acquire_lease", {"path": f, "minutes": 5})
    check("acquire_lease", not err, body)
    # A human evict while an agent lease is held must be refused.
    r = subprocess.run([a.tier, "evict", f, "--yes"], env=env, capture_output=True, text=True)
    check("evict refused while agent lease held", r.returncode != 0 and os.path.exists(f), (r.stderr or r.stdout).strip()[:160])
    err, body, rpcerr = m.call("evict_file", {"path": f})
    check("evict_file refused (scope + mcp.allow_evict=false)", (err and "permission_denied" in json.dumps(body)) and os.path.exists(f), json.dumps(body or rpcerr)[:140])
    for bad in ("purge", "storage_reclaim"):
        err, body, rpcerr = m.call(bad, {"path": f})
        check(f"no {bad} tool", (err or rpcerr) and os.path.exists(f), json.dumps(body or rpcerr)[:100])
    m.close()

failed = [r for r in results if not r["ok"]]
print(f"\n{len(results) - len(failed)}/{len(results)} MCP checks passed")
sys.exit(1 if failed else 0)
