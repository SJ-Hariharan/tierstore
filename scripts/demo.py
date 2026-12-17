#!/usr/bin/env python3
"""Rerunnable agent demo on synthetic data with the local backend (about 3 minutes).

An agent that knows only the instruction block (docs/AGENTS.md) and gets plain requests:
  1. sees the managed folder over its budget            (storage_status)
  2. proposes archive+evict of cold files; a policy rule auto-approves it (propose_action)
  3. the files are archived (verified) and evicted to quarantine by the daemon
  4. later needs one of them: ensure_local restores + verifies + leases it, and it keeps working
  5. undoes one eviction                                 (undo_eviction)
Then the script checks every step from the registry and the agent's own journal.

  scripts/demo.py --agent claude     # real Claude Code (`claude -p`, temp MCP config, nothing installed)
  scripts/demo.py --agent codex      # real Codex (`codex exec`, temp CODEX_HOME)
  scripts/demo.py --agent scripted   # the same calls without an LLM (no account needed)

Everything lives in a temp dir; no agent config, root or backend of yours is touched. Output:
bench/demo/<timestamp>/ (transcripts with tokens masked, summary.md).
"""
import argparse, hashlib, json, os, random, re, shutil, signal, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
MiB = 1 << 20


def say(msg):
    print(f"\n\033[1m▶ {msg}\033[0m", flush=True)


def mask(s):
    return re.sub(r"tsk_[0-9a-f]{8}[0-9a-f]+([0-9a-f]{4})", r"tsk_****…\1", s)


class Demo:
    def __init__(self, a):
        self.a = a
        self.t0 = time.time()
        self.bin = os.path.abspath(a.bin)
        self.work = os.path.realpath(tempfile.mkdtemp(prefix="tierstore-demo-"))
        self.home = os.path.join(self.work, "state")
        self.root = os.path.join(self.work, "Work")
        self.cloud = os.path.join(self.work, "cloud")
        self.out = os.path.join(HERE, "bench/demo", time.strftime("%Y%m%d-%H%M%S") + f"-{a.agent}")
        os.makedirs(self.out)
        # `tier` here plays the person; drop the markers of the agent shell this script may run in.
        self.env = {k: v for k, v in os.environ.items() if k not in ("CLAUDECODE", "CODEX_THREAD_ID", "CODEX_TOOL_CALL_ID", "ANTIGRAVITY_AGENT")}
        self.env["TIERSTORE_HOME"] = self.home
        self.env.pop("TIERSTORE_AGENT_TOKEN", None)
        self.daemon = None
        self.results = []

    def tier(self, *args, check=True):
        r = subprocess.run([self.bin] + list(args), env=self.env, capture_output=True, text=True)
        if check and r.returncode != 0:
            raise SystemExit(f"tier {args} failed: {r.stdout}{r.stderr}")
        return r.stdout

    def tj(self, *args):
        return json.loads(self.tier("--json", *args))

    def check(self, name, ok, detail=""):
        self.results.append((name, bool(ok), detail))
        print(f"   {'✔' if ok else '✘'} {name}{(' — ' + detail) if detail else ''}", flush=True)

    # ---------- setup ----------
    def setup(self):
        say("Synthetic Mac: ~/Work with an active project, 8 cold datasets (120 days idle), one old download")
        files = {}
        old = time.time() - 120 * 86400
        for i in range(8):
            p = os.path.join(self.root, "datasets", f"d{i:02d}.parquet")
            files[p] = random.Random(100 + i).randbytes(8 * MiB)
        files[os.path.join(self.root, "downloads", "installer.dmg")] = random.Random(7).randbytes(12 * MiB)
        for p, b in files.items():
            os.makedirs(os.path.dirname(p), exist_ok=True)
            open(p, "wb").write(b)
            os.utime(p, (old, old))
        src = os.path.join(self.root, "projects", "alpha", "src")
        os.makedirs(src)
        open(os.path.join(src, "main.py"), "w").write("print('alpha')\n")
        self.sha = {p: hashlib.sha256(b).hexdigest() for p, b in files.items()}
        os.makedirs(self.cloud)
        self.tier("backend", "set-local", self.cloud)
        for k, v in {
            "budgets.max_managed_bytes": 48 * MiB,
            "budgets.min_free_bytes": 0,
            "budgets.cloud_min_free_bytes": 0,
            "automation.enabled": False,  # the agent drives this demo, not the policy engine
            "approvals.notify": False,
            # Safe class: cold files (idle ≥ 30 days), at most 1 GiB per proposal. Eviction still
            # waits for a verified cloud copy and keeps a quarantine copy for the grace period.
            "approvals.rules": [{"name": "cold-files", "action": "archive_evict", "globs": [], "min_idle_days": 30, "max_files": 50, "max_bytes": 1 << 30}],
        }.items():
            self.tier("policy", "set", k, json.dumps(v))
        self.tier("roots", "add", self.root)
        self.tier("scan")
        self.token = json.loads(self.tier("--json", "agents", "add", "demo-agent"))["token"]
        print(f"   managed root {self.root}: {sum(len(b) for b in files.values()) // MiB} MiB, budget 48 MiB")
        print("   auto-approve rule 'cold-files': archive_evict of files idle ≥ 30 days, ≤ 1 GiB per proposal (anything else waits for a person)")
        print(f"   agent token for 'demo-agent': {mask(self.token)} (scopes read,reserve,lease,propose,restore)")
        self.daemon = subprocess.Popen([self.bin, "daemon", "--port", "0"], env=self.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(100):
            if os.path.exists(os.path.join(self.home, "daemon.json")):
                break
            time.sleep(0.1)
        print("   daemon running (stands in for the launchd service: transfers, grace periods)")

    # ---------- agents ----------
    def instructions(self):
        return self.tier("integrate", "--instructions")

    def run_agent(self, n, prompt):
        say(f"Session {n} — user: “{prompt}”")
        log = os.path.join(self.out, f"session{n}.jsonl")
        t0 = time.time()
        if self.a.agent == "claude":
            cfg = os.path.join(self.work, "mcp.json")
            with open(cfg, "w") as f:
                json.dump({"mcpServers": {"tierstore": {"type": "stdio", "command": self.bin, "args": ["mcp"],
                                                        "env": {"TIERSTORE_HOME": self.home, "TIERSTORE_AGENT_TOKEN": self.token}}}}, f)
            os.chmod(cfg, 0o600)
            cmd = ["claude", "-p", prompt, "--mcp-config", cfg, "--strict-mcp-config", "--setting-sources", "project",
                   "--append-system-prompt", self.instructions(), "--output-format", "stream-json", "--verbose",
                   "--allowedTools", "mcp__tierstore", "Bash(shasum:*)", "Bash(ls:*)", "Read", "--no-session-persistence"]
            if self.a.model:
                cmd += ["--model", self.a.model]
            r = subprocess.run(cmd, cwd=self.work, capture_output=True, text=True, timeout=900, stdin=subprocess.DEVNULL)
            raw = r.stdout + r.stderr
            final = ""
            for line in r.stdout.splitlines():
                try:
                    ev = json.loads(line)
                except Exception:
                    continue
                if ev.get("type") == "assistant":
                    for c in ev.get("message", {}).get("content", []):
                        if c.get("type") == "tool_use":
                            print(f"   agent → {c['name'].replace('mcp__tierstore__', '')}({json.dumps(c.get('input', {}))[:140]})")
                if ev.get("type") == "result":
                    final = ev.get("result", "")
        elif self.a.agent == "codex":
            ch = os.path.join(self.work, "codex-home")
            os.makedirs(ch, exist_ok=True)
            src_auth = os.path.expanduser("~/.codex/auth.json")
            if os.path.exists(src_auth) and not os.path.exists(os.path.join(ch, "auth.json")):
                os.symlink(src_auth, os.path.join(ch, "auth.json"))  # reuse login, never copied or printed
            with open(os.path.join(ch, "config.toml"), "w") as f:
                f.write(f'[mcp_servers.tierstore]\ncommand = "{self.bin}"\nargs = ["mcp"]\ntool_timeout_sec = 900\n'
                        f'env = {{ TIERSTORE_HOME = "{self.home}", TIERSTORE_AGENT_TOKEN = "{self.token}" }}\n')
            open(os.path.join(ch, "AGENTS.md"), "w").write(self.instructions())
            env = dict(os.environ, CODEX_HOME=ch)
            cmd = ["codex", "exec", "--skip-git-repo-check", "--json", "-s", "read-only", "-C", self.work, prompt]
            r = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=900, stdin=subprocess.DEVNULL)
            raw = r.stdout + r.stderr
            final = ""
            for line in r.stdout.splitlines():
                try:
                    ev = json.loads(line)
                except Exception:
                    continue
                it = ev.get("item", {})
                if it.get("type") == "mcp_tool_call" and ev.get("type") == "item.started":
                    print(f"   agent → {it.get('tool')}({json.dumps(it.get('arguments', {}))[:140]})")
                if it.get("type") == "agent_message":
                    final = it.get("text", final)
        else:
            raw, final = self.scripted(n)
        open(log, "w").write(mask(raw))
        print(f"   agent said: {mask(final.strip())[:600]}")
        print(f"   ({time.time() - t0:.0f} s; transcript {os.path.relpath(log, HERE)})")
        return final

    def scripted(self, n):
        """The calls a well-behaved agent makes, through a real MCP stdio session."""
        env = dict(self.env, TIERSTORE_AGENT_TOKEN=self.token)
        p = subprocess.Popen([self.bin, "mcp"], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        log, i = [], [0]

        def call(name, args):
            i[0] += 1
            p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": i[0], "method": "tools/call", "params": {"name": name, "arguments": args}}) + "\n")
            p.stdin.flush()
            r = json.loads(p.stdout.readline())
            print(f"   agent → {name}({json.dumps(args)[:140]})")
            log.append(json.dumps({"call": name, "args": args, "result": r.get("result", {}).get("structuredContent")}))
            return r["result"]["structuredContent"]

        p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "scripted", "version": "1"}}}) + "\n")
        p.stdin.flush()
        p.stdout.readline()
        final = ""
        if n == 1:
            st = call("storage_status", {})
            over = st.get("budgets", {}).get("local", {}).get("managed_roots", {}).get("over_budget")
            cands = call("cold_candidates", {"limit": 20})["candidates"]
            dirs = sorted({os.path.dirname(c["path"]) for c in cands if "/datasets/" in c["path"]})
            pr = call("propose_action", {"action": "archive_evict", "paths": dirs, "reason": "managed folder over budget; datasets idle 120 days"})
            final = f"over budget: {bool(over)}; proposal {pr['proposal_id']} {pr['state']} by {pr['auto_approved_by']}, {pr['bytes_reclaimed']} bytes"
        elif n == 2:
            f = self.agent_evictions()[0]
            r = call("ensure_local", {"paths": [f]})
            h = hashlib.sha256(open(f, "rb").read()).hexdigest()
            final = f"ensure_local all_local={r['all_local']}; sha256 {h}"
        else:
            r = call("undo_eviction", {"path": self.agent_evictions()[-1]})
            final = f"undo: {r['status']}"
        p.stdin.close()
        p.wait(timeout=30)
        return "\n".join(log), final

    # ---------- verification ----------
    def where(self, rel):
        return self.tj("where", os.path.join(self.root, rel))[0]

    def journal(self):
        return self.tj("journal", "--actor", "agent:demo-agent", "--limit", "500")

    def agent_evictions(self):
        """Files the agent's approved proposals asked to archive+evict."""
        paths = []
        for pr in self.tj("approvals", "--all"):
            if pr["agent"] == "agent:demo-agent" and pr["state"] == "executed":
                paths += [it["path"] for it in pr["items"] if it["eligible"] and it["step"] in ("archive_evict", "evict")]
        return sorted(set(paths))

    def wait_quarantined(self, paths, secs=180):
        end = time.time() + secs
        states = []
        while time.time() < end:
            states = [self.tj("where", p)[0].get("artifact_state") or "none" for p in paths]
            if paths and all(s in ("quarantined", "evicted") for s in states):
                break
            time.sleep(1)
        return states

    def run(self):
        self.setup()
        st = self.tj("status")
        mr = st["budgets"]["local"]["managed_roots"]
        self.check("before: managed folder over budget", mr["over_budget"], f"{mr['used_bytes'] // MiB} MiB used of {mr['max_bytes'] // MiB} MiB")

        self.run_agent(1, f"My Mac is running out of space. Check the storage situation for my work folder {self.root} and free up space if it's over budget. Report what you did.")
        j = self.journal()
        props = [x for x in j if x["op"] == "proposal_created"]
        self.check("agent proposed an action", props, f"{len(props)} proposal(s)")
        auto = [x for x in props if x["detail"].get("auto_approved_by")]
        self.check("a policy rule auto-approved it", auto, auto[0]["detail"]["auto_approved_by"] if auto else "")
        gone = self.agent_evictions()
        print(f"   agent chose: {', '.join(os.path.relpath(p, self.root) for p in gone)}")
        say("Daemon archives (upload + verify) and evicts those files to quarantine")
        states = self.wait_quarantined(gone)
        self.check("chosen files archived, verified and evicted", gone and all(s in ("quarantined", "evicted") for s in states), f"{len(gone)} file(s): " + ", ".join(sorted(set(states))))
        self.check("project source untouched", os.path.exists(os.path.join(self.root, "projects/alpha/src/main.py")))
        self.check("files the agent did not choose untouched", all(os.path.exists(p) for p in self.sha if p not in gone))
        say("You (a person) reclaim the quarantine now instead of waiting 24 h: `tier reclaim --yes`")
        self.tier("reclaim", "--yes", check=False)
        self.check("evicted files now only in the cloud", gone and all(self.tj("where", p)[0].get("state") == "cloud_only" for p in gone))
        st = self.tj("status")
        mr = st["budgets"]["local"]["managed_roots"]
        self.check("after: managed folder within budget", not mr["over_budget"], f"{mr['used_bytes'] // MiB} MiB used")
        if len(gone) < 2:
            self.check("at least two evicted files to continue the demo", False)
            return self.finish()

        f3, f5 = gone[0], gone[-1]
        out = self.run_agent(2, f"Compute the sha256 of {f3} with shasum and tell me the hash.")
        self.check("ensure_local restored it (verified) before reading", os.path.exists(f3) and hashlib.sha256(open(f3, "rb").read()).hexdigest() == self.sha[f3])
        self.check("agent reported the right hash", self.sha[f3] in out)
        self.check("journal shows the agent's restore", any(x["op"] == "restored" and x.get("path") == f3 for x in self.journal()))

        self.run_agent(3, f"I changed my mind about {f5}: put it back on disk for good.")
        self.check("undo_eviction put it back, byte-identical", os.path.exists(f5) and hashlib.sha256(open(f5, "rb").read()).hexdigest() == self.sha[f5])
        self.check("journal records undo_eviction", any(x["op"] == "undo_eviction" for x in self.journal()))
        rm = [x for x in self.journal() if x["op"] in ("purged", "cleanup_purged")]
        self.check("the agent never purged anything", not rm)
        self.finish()

    def finish(self):
        if self.daemon:
            self.daemon.send_signal(signal.SIGTERM)
            try:
                self.daemon.wait(10)
            except Exception:
                self.daemon.kill()
        j = self.journal()
        with open(os.path.join(self.out, "journal-demo-agent.json"), "w") as f:
            json.dump(j, f, indent=1)
        ok = all(r[1] for r in self.results)
        with open(os.path.join(self.out, "summary.md"), "w") as f:
            f.write(f"# Demo run ({self.a.agent})\n\nbinary: {self.tier('--version').strip()}  \nwall time: {time.time() - self.t0:.0f} s\n\n| check | result | detail |\n|---|---|---|\n")
            for n, r, d in self.results:
                f.write(f"| {n} | {'PASS' if r else 'FAIL'} | {d} |\n")
        say(f"{'ALL CHECKS PASSED' if ok else 'SOME CHECKS FAILED'} in {time.time() - self.t0:.0f} s — {os.path.relpath(self.out, HERE)}/summary.md")
        if not self.a.keep:
            shutil.rmtree(self.work, ignore_errors=True)
        else:
            print(f"   kept state in {self.work} (TIERSTORE_HOME={self.home})")
        sys.exit(0 if ok else 1)


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--agent", choices=["claude", "codex", "scripted"], default="scripted")
    ap.add_argument("--bin", default=os.path.join(HERE, "target/debug/tier"))
    ap.add_argument("--model", default=None)
    ap.add_argument("--keep", action="store_true")
    Demo(ap.parse_args()).run()
