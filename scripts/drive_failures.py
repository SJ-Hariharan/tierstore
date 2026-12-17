#!/usr/bin/env python3
"""Failure behaviour against real Google Drive (test folder only), synthetic files only.

Cases (each with a fresh TIERSTORE_HOME and a fresh folder under tierstore-gdrive:tierstore-test/):
  auth_expired      a temporary rclone config whose Drive token is expired and whose refresh token is
                    invalid (no real secret is copied): archive must fail as Auth, keep the file, and
                    back off; nothing is uploaded.
  offline_upload    rclone reaches Google through a local CONNECT proxy that is killed mid-upload:
                    the transfer fails as Transient, the local file is untouched, nothing is marked
                    archived; with the network back, retry completes and verifies.
  offline_restore   the proxy is killed mid-download of an evicted file: restore fails, nothing is
                    left at the original path, the file stays evicted and restorable; with the
                    network back, the restore is byte-identical.
  quota_reserve     budgets.cloud_min_free_bytes larger than the provider's free space: archive is
                    refused as Quota before any upload.
  quota_budget      budgets.cloud_budget_bytes smaller than the file: refused before any upload.
The provider's own 403 storageQuotaExceeded cannot be produced on a 5 TB account; its
classification is covered by tests/rclone_contract.rs and the classify() unit test.

Usage: scripts/drive_failures.py --bin bench/bin/tier-fail [--cases a,b]
Writes bench/raw/drive-failures-<ts>.jsonl and .md. Never deletes Drive objects.
"""
import argparse, hashlib, json, os, random, select, socket, subprocess, sys, tempfile, threading, time

REMOTE_BASE = "tierstore-gdrive:tierstore-test"


class Proxy:
    """Minimal HTTP CONNECT proxy that can be killed (all connections reset) and restarted."""

    def __init__(self, port=0):
        self.lsock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.lsock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.lsock.bind(("127.0.0.1", port))
        self.lsock.listen(64)
        self.port = self.lsock.getsockname()[1]
        self.conns, self.up, self.down, self.alive = [], 0, 0, True
        self.lock = threading.Lock()
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self):
        while self.alive:
            try:
                c, _ = self.lsock.accept()
            except OSError:
                return
            threading.Thread(target=self._handle, args=(c,), daemon=True).start()

    def _handle(self, c):
        try:
            req = b""
            while b"\r\n\r\n" not in req:
                d = c.recv(4096)
                if not d:
                    return
                req += d
            line = req.split(b"\r\n")[0].decode()
            method, target, _ = line.split(" ", 2)
            if method != "CONNECT":
                c.sendall(b"HTTP/1.1 405 Method Not Allowed\r\n\r\n")
                return c.close()
            host, port = target.rsplit(":", 1)
            u = socket.create_connection((host, int(port)), timeout=30)
            with self.lock:
                if not self.alive:
                    u.close()
                    return c.close()
                self.conns += [c, u]
            c.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
            socks = [c, u]
            while self.alive:
                r, _, _ = select.select(socks, [], [], 0.5)
                for s in r:
                    d = s.recv(65536)
                    if not d:
                        raise EOFError
                    (u if s is c else c).sendall(d)
                    with self.lock:
                        if s is c:
                            self.up += len(d)
                        else:
                            self.down += len(d)
        except Exception:
            pass
        finally:
            for s in (c,):
                try:
                    s.close()
                except Exception:
                    pass

    def kill(self):
        with self.lock:
            self.alive = False
            for s in self.conns:
                try:
                    s.shutdown(socket.SHUT_RDWR)
                    s.close()
                except Exception:
                    pass
        self.lsock.close()


def sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()


class Case:
    def __init__(self, bin_, name, run_id):
        self.name = name
        self.work = os.path.realpath(tempfile.mkdtemp(prefix=f"tsfail-{name}-"))
        self.home, self.root = os.path.join(self.work, "home"), os.path.join(self.work, "root")
        os.makedirs(self.home)
        os.makedirs(self.root)
        self.bin = bin_
        # `tier` here plays the person; drop the markers of the agent shell this script may run in.
        self.env = {k: v for k, v in os.environ.items() if k not in ("CLAUDECODE", "CODEX_THREAD_ID", "CODEX_TOOL_CALL_ID", "ANTIGRAVITY_AGENT")}
        self.env["TIERSTORE_HOME"] = self.home
        for k in ("TIERSTORE_ALLOW_FAULTS", "HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "NO_PROXY"):
            self.env.pop(k, None)
        self.remote = f"{REMOTE_BASE}/failures-{time.strftime('%Y%m%d')}/{run_id}-{name}"
        self.log = []

    def tier(self, *a, env=None, check=True, timeout=1800):
        r = subprocess.run([self.bin] + list(a), env=env or self.env, capture_output=True, text=True, timeout=timeout)
        self.log.append({"cmd": " ".join(a), "rc": r.returncode, "out": (r.stdout + r.stderr)[-600:]})
        if check and r.returncode != 0:
            raise RuntimeError(f"tier {a}: {r.stdout}{r.stderr}")
        return r

    def j(self, *a, **kw):
        r = self.tier("--json", *a, **kw)
        try:
            return json.loads(r.stdout)
        except Exception:
            return {"_rc": r.returncode, "_out": (r.stdout + r.stderr)[-600:]}

    def setup(self, patch, remote=None):
        if remote is None:
            self.tier("backend", "set-rclone", self.remote)
        base = {"archive": {"quarantine_hours": 0, "bundle_small_files": False}, "budgets": {"cloud_min_free_bytes": 0}, "backend": {"rcd": True}}
        for k, v in patch.items():
            base.setdefault(k, {}).update(v)
        for sect, kv in base.items():
            for k, v in kv.items():
                self.tier("policy", "set", f"{sect}.{k}", json.dumps(v) if not isinstance(v, str) else v)
        self.tier("roots", "add", self.root)

    def file(self, rel, mib, seed):
        p = os.path.join(self.root, rel)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "wb") as f:
            f.write(random.Random(seed).randbytes(mib << 20))
        old = time.time() - 90 * 86400
        os.utime(p, (old, old))
        return p

    def state(self, path):
        v = self.j("info", path, check=False)
        a = v.get("artifact", v) if isinstance(v, dict) else {}
        if isinstance(v, dict) and "versions" in v and not a.get("state"):
            a = (v["versions"] or [{}])[0]
        return a.get("state"), a.get("error")

    def transfers(self):
        v = self.j("transfers", "list", check=False)
        return v if isinstance(v, list) else v.get("transfers", []) if isinstance(v, dict) else []

    def remote_count(self):
        r = subprocess.run(["rclone", "lsf", "-R", "--files-only", self.remote], capture_output=True, text=True, timeout=300)
        if r.returncode != 0 and "directory not found" in (r.stderr or ""):
            return 0
        return len([l for l in r.stdout.splitlines() if l.strip()])


def case_auth_expired(bin_, run_id):
    c = Case(bin_, "auth_expired", run_id)
    cfg = os.path.join(c.work, "rclone-bad.conf")
    token = json.dumps({"access_token": "ya29.expired-test-token", "token_type": "Bearer", "refresh_token": "1//invalid-test-refresh", "expiry": "2020-01-01T00:00:00Z"})
    with open(cfg, "w") as f:
        f.write(f"[tsbad]\ntype = drive\nscope = drive\ntoken = {token}\n")
    os.chmod(cfg, 0o600)
    c.tier("policy", "set", "backend.rclone_config", cfg)
    c.tier("policy", "set", "backend.remote", "tsbad:tierstore-test/never-created")
    c.tier("policy", "set", "backend.kind", "rclone")
    c.setup({}, remote=False)
    p = c.file("a/doc.bin", 2, 11)
    before = sha(p)
    t0 = time.time()
    r = c.tier("--json", "archive", p, "--wait", check=False)
    st, err = c.state(p)
    tr = [t for t in c.transfers() if t.get("path") == p]
    obs = {"rc": r.returncode, "artifact_state": st, "error": (err or "")[:200], "transfer": {k: tr[0].get(k) for k in ("state", "attempts", "error")} if tr else None,
           "local_intact": os.path.exists(p) and sha(p) == before, "secs": round(time.time() - t0, 1)}
    ok = obs["local_intact"] and st in ("queued", "failed") and "Auth" in (err or (tr[0].get("error") if tr else "") or "")
    backoff = tr and tr[0].get("next_attempt_at", 0) - time.time() > 1500
    obs["backoff_over_25min"] = bool(backoff)
    return c, ok and bool(backoff), obs


def wait_until(pred, secs):
    end = time.time() + secs
    while time.time() < end:
        if pred():
            return True
        time.sleep(0.2)
    return False


def case_offline_upload(bin_, run_id):
    c = Case(bin_, "offline_upload", run_id)
    c.setup({"transfers": {"upload_kbps": 1024, "concurrency": 1, "max_attempts": 5}})
    p = c.file("big/upload.bin", 40, 21)
    before = sha(p)
    px = Proxy()
    env = dict(c.env, HTTPS_PROXY=f"http://127.0.0.1:{px.port}")
    proc = subprocess.Popen([c.bin, "--json", "archive", p, "--wait"], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    started = wait_until(lambda: px.up > 6 << 20, 240)
    up_at_kill = px.up
    px.kill()
    t0 = time.time()
    out, errs = proc.communicate(timeout=1800)
    fail_secs = round(time.time() - t0, 1)
    st, err = c.state(p)
    tr = [t for t in c.transfers() if t.get("path") == p]
    mid = {"rc": proc.returncode, "uploaded_bytes_when_killed": up_at_kill, "killed_mid_transfer": started and up_at_kill < (40 << 20),
           "artifact_state": st, "error": (err or "")[:200], "transfer_state": tr[0].get("state") if tr else None,
           "local_intact": sha(p) == before, "secs_to_fail": fail_secs}
    ok1 = mid["killed_mid_transfer"] and mid["local_intact"] and st in ("queued", "failed") and "Transient" in (err or "")
    # Network back: retry now (instead of waiting for backoff).
    px2 = Proxy()
    env2 = dict(c.env, HTTPS_PROXY=f"http://127.0.0.1:{px2.port}")
    for t in tr:
        c.tier("transfers", "retry", t["id"], env=env2, check=False)
    c.tier("transfers", "run", env=env2, check=False)
    st2, _ = c.state(p)
    v = c.tier("verify", p, env=env2, check=False)
    px2.kill()
    after = {"artifact_state": st2, "verify_rc": v.returncode, "local_intact": sha(p) == before}
    ok2 = st2 == "archived" and v.returncode == 0 and after["local_intact"]
    return c, ok1 and ok2, {"during": mid, "after_retry": after}


def case_offline_restore(bin_, run_id):
    c = Case(bin_, "offline_restore", run_id)
    c.setup({"transfers": {"download_kbps": 1024, "concurrency": 1}})
    p = c.file("big/restore.bin", 40, 31)
    before = sha(p)
    c.tier("archive", p, "--evict", "--wait")
    st0, _ = c.state(p)
    if os.path.exists(p):
        c.tier("purge", "--now", "--yes", check=False)
    st0, _ = c.state(p)
    px = Proxy()
    env = dict(c.env, HTTPS_PROXY=f"http://127.0.0.1:{px.port}")
    proc = subprocess.Popen([c.bin, "--json", "restore", p], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    started = wait_until(lambda: px.down > 6 << 20, 240)
    down_at_kill = px.down
    px.kill()
    out, errs = proc.communicate(timeout=1800)
    st, err = c.state(p)
    leftovers = [f for f in os.listdir(os.path.dirname(p))] if os.path.isdir(os.path.dirname(p)) else []
    mid = {"state_before": st0, "rc": proc.returncode, "downloaded_bytes_when_killed": down_at_kill, "killed_mid_transfer": started and down_at_kill < (40 << 20),
           "artifact_state": st, "file_at_original_path": os.path.exists(p), "leftovers_in_dir": leftovers, "error_tail": (out + errs)[-200:]}
    ok1 = st0 == "evicted" and mid["killed_mid_transfer"] and proc.returncode != 0 and not os.path.exists(p) and st == "evicted" and not leftovers
    px2 = Proxy()
    env2 = dict(c.env, HTTPS_PROXY=f"http://127.0.0.1:{px2.port}")
    r = c.tier("restore", p, env=env2, check=False)
    px2.kill()
    after = {"rc": r.returncode, "identical": os.path.exists(p) and sha(p) == before, "artifact_state": c.state(p)[0]}
    return c, ok1 and after["identical"], {"during": mid, "after_retry": after}


def case_quota_reserve(bin_, run_id):
    c = Case(bin_, "quota_reserve", run_id)
    c.setup({"budgets": {"cloud_min_free_bytes": 6 << 40}})
    p = c.file("q/a.bin", 2, 41)
    r = c.tier("--json", "archive", p, "--wait", check=False)
    st, err = c.state(p)
    n = c.remote_count()
    obs = {"rc": r.returncode, "artifact_state": st, "error": (err or "")[:240], "remote_objects": n, "local_intact": os.path.exists(p)}
    return c, "Quota" in (err or "") and n == 0 and obs["local_intact"], obs


def case_quota_budget(bin_, run_id):
    c = Case(bin_, "quota_budget", run_id)
    c.setup({"budgets": {"cloud_budget_bytes": 1 << 20}})
    p = c.file("q/b.bin", 2, 51)
    r = c.tier("--json", "archive", p, "--wait", check=False)
    st, err = c.state(p)
    # Refused at queue time: no artifact exists; the reason is in the archive command's output.
    err = err or r.stdout
    n = c.remote_count()
    obs = {"rc": r.returncode, "artifact_state": st, "error": (err or "")[:240], "remote_objects": n, "local_intact": os.path.exists(p)}
    return c, ("Quota" in (err or "") or "budget" in (err or "").lower()) and n == 0 and obs["local_intact"], obs


CASES = {
    "auth_expired": case_auth_expired,
    "quota_reserve": case_quota_reserve,
    "quota_budget": case_quota_budget,
    "offline_upload": case_offline_upload,
    "offline_restore": case_offline_restore,
}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--cases", default=",".join(CASES))
    a = ap.parse_args()
    run_id = f"r{int(time.time())}"
    ts = time.strftime("%Y%m%d-%H%M%S")
    out = os.path.join("bench/raw", f"drive-failures-{ts}.jsonl")
    rows = []
    for name in a.cases.split(","):
        t0 = time.time()
        try:
            c, ok, obs = CASES[name](a.bin, run_id)
            row = {"case": name, "pass": bool(ok), "observed": obs, "remote": c.remote, "secs": round(time.time() - t0, 1), "log": c.log[-8:]}
        except Exception as e:
            row = {"case": name, "pass": False, "exception": repr(e)[:800], "secs": round(time.time() - t0, 1)}
        rows.append(row)
        print(json.dumps({k: row[k] for k in row if k != "log"}), flush=True)
        with open(out, "a") as f:
            f.write(json.dumps(row) + "\n")
    with open(out.replace(".jsonl", ".md"), "w") as f:
        f.write(f"# Drive failure tests {ts}\n\nbinary: {subprocess.run([a.bin, '--version'], capture_output=True, text=True).stdout.strip()}\n\n| case | result | seconds | key observation |\n|---|---|---|---|\n")
        for r in rows:
            o = r.get("observed", {})
            key = json.dumps(o.get("during", o))[:300].replace("|", "/")
            f.write(f"| {r['case']} | {'PASS' if r['pass'] else 'FAIL'} | {r['secs']} | {key if 'exception' not in r else r['exception'][:300]} |\n")
    print("wrote", out)
    sys.exit(0 if all(r["pass"] for r in rows) else 1)


if __name__ == "__main__":
    main()
