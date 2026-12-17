#!/usr/bin/env python3
"""Real-backend pilot for tierstore, using only synthetic random files.

Everything happens in a fresh temporary managed root and an isolated TIERSTORE_HOME; the real
installation (~/Library/Application Support/tierstore) is never read or written. Cloud objects go to
the remote folder given with --remote (use a clearly named test folder, e.g.
tierstore-gdrive:tierstore-test/pilot-YYYYMMDD). tierstore never deletes cloud objects, so the
objects created are listed at the end for manual removal.

Covers: archive (copy-only) -> provider verify -> evict to quarantine -> reclaim (remote re-verify)
-> restore (checksum) -> no-clobber conflict + --keep-both -> registry loss + rebuild from remote
manifests -> restore again -> SIGKILL mid-upload and mid-download + `tier recover`.

Usage: scripts/drive_pilot.py --tier target/release/tier --remote tierstore-gdrive:tierstore-test/pilot-x \
           [--big-mib 48] [--out report.json]
"""
import argparse, hashlib, json, os, shutil, signal, subprocess, sys, tempfile, time

ap = argparse.ArgumentParser()
ap.add_argument("--tier", required=True)
ap.add_argument("--remote", required=True)
ap.add_argument("--big-mib", type=int, default=48)
ap.add_argument("--out", default=None)
ap.add_argument("--keep", action="store_true", help="keep the temp dirs for inspection")
a = ap.parse_args()
assert "test" in a.remote, "refusing: --remote must be a clearly named test folder (contain 'test')"

work = tempfile.mkdtemp(prefix="tierstore-pilot-")
home = os.path.join(work, "home")
root = os.path.join(work, "root")
os.makedirs(home)
os.makedirs(root)
env = dict(os.environ, TIERSTORE_HOME=home)
steps, failures = [], []
T0 = time.time()


def tier(*args, ok=True, json_out=True, timeout=900):
    cmd = [a.tier] + (["--json"] if json_out else []) + list(args)
    t = time.time()
    p = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=timeout)
    dt = time.time() - t
    out = p.stdout
    try:
        val = json.loads(out) if json_out and out.strip() else out
    except json.JSONDecodeError:
        val = out
    if ok and p.returncode != 0:
        raise RuntimeError(f"tier {' '.join(args)} failed ({p.returncode}): {p.stderr.strip()[-600:]}")
    return p.returncode, val, p.stderr, dt


def step(name, fn):
    t = time.time()
    rec = {"step": name}
    try:
        detail = fn()
        rec.update(ok=True, detail=detail)
    except Exception as e:  # record and continue with independent steps
        rec.update(ok=False, error=str(e)[-800:])
        failures.append(name)
    rec["seconds"] = round(time.time() - t, 2)
    steps.append(rec)
    print(f"[{'ok ' if rec['ok'] else 'FAIL'}] {name:<52} {rec['seconds']:>7.2f}s  {json.dumps(rec.get('detail', rec.get('error')))[:160]}", flush=True)
    return rec["ok"]


def sha(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()


def synth(rel, n):
    p = os.path.join(root, rel)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "wb") as f:
        left = n
        while left:
            k = min(left, 1 << 20)
            f.write(os.urandom(k))
            left -= k
    old = time.time() - 90 * 86400
    os.utime(p, (old, old))
    return p, sha(p)


def state_of(path):
    _, v, _, _ = tier("info", path)
    return v


def artifact_state(path):
    v = state_of(path)
    if isinstance(v, dict):
        return v.get("state") or v.get("artifact", {}).get("state")
    return None


files = {}


def setup():
    tier("backend", "set-rclone", a.remote)
    tier("roots", "add", root)
    for name, size in [("a", 1 << 20), ("b", 3 << 20), ("c", 2 << 20)]:
        files[name] = synth(f"pilot/{name}.bin", size)
    _, chk, _, dt = tier("backend", "check")
    return {"work": work, "backend_check_s": round(dt, 2), "check": chk}


def archive_copy_only():
    paths = [files[k][0] for k in ("a", "b", "c")]
    _, v, _, dt = tier("archive", "--wait", *paths)
    kept = all(os.path.exists(p) and sha(p) == files[k][1] for k, p in zip("abc", paths))
    assert kept, "local copies must remain after copy-only archive"
    return {"archive_wait_s": round(dt, 2), "local_kept": kept, "states": {k: artifact_state(files[k][0]) for k in "abc"}}


def provider_verify():
    _, v, _, dt = tier("verify", "--all")
    return {"verify_s": round(dt, 2), "result": v}


def evict_to_quarantine():
    out = {}
    for k in ("a", "b", "c"):
        _, v, _, dt = tier("evict", files[k][0], "--yes")
        assert not os.path.exists(files[k][0]), f"{k} still at original path after evict"
        out[k] = {"s": round(dt, 2), "state": artifact_state(files[k][0])}
    _, st, _, _ = tier("status")
    out["status_space"] = st.get("space") if isinstance(st, dict) else None
    return out


def reclaim():
    _, preview, _, _ = tier("reclaim")
    _, v, _, dt = tier("reclaim", "--yes")
    _, st, _, _ = tier("status")
    return {"reclaim_yes_s": round(dt, 2), "result": v, "space_after": st.get("space") if isinstance(st, dict) else None}


def restore_checksum():
    p, h = files["a"]
    _, v, _, dt = tier("restore", p)
    assert sha(p) == h, "checksum mismatch after restore"
    return {"restore_s": round(dt, 2), "sha256_match": True, "method": v.get("method") if isinstance(v, dict) else v}


def conflict_no_clobber():
    p, h = files["b"]
    with open(p, "wb") as f:
        f.write(b"a different local file now occupies this path\n")
    occupant = sha(p)
    rc, v, err, _ = tier("restore", p, ok=False)
    refused = rc != 0 and sha(p) == occupant
    assert refused, f"restore over a different file must be refused (rc={rc})"
    _, v2, _, dt = tier("restore", p, "--keep-both")
    restored = os.path.join(os.path.dirname(p), "b (restored).bin")
    assert os.path.exists(restored) and sha(restored) == h, "keep-both copy missing or wrong"
    assert sha(p) == occupant, "occupant must be untouched"
    return {"refused_rc": rc, "refusal": (err.strip() or str(v))[-200:], "keep_both_path": restored, "keep_both_s": round(dt, 2), "sha256_match": True}


def rebuild_from_manifests():
    db = [f for f in os.listdir(home) if f.endswith(".db") or f.endswith(".sqlite") or ".db-" in f]
    moved = os.path.join(work, "lost-db")
    os.makedirs(moved)
    for f in db:
        shutil.move(os.path.join(home, f), os.path.join(moved, f))
    _, v, _, dt = tier("recover", "--rebuild")
    p, h = files["c"]
    assert not os.path.exists(p)
    _, r, _, dt2 = tier("restore", p)
    assert sha(p) == h, "checksum mismatch after rebuild + restore"
    return {"db_files_removed": db, "rebuild_s": round(dt, 2), "rebuild": v, "restore_after_rebuild_s": round(dt2, 2), "sha256_match": True}


def kill_after(args, secs):
    cmd = [a.tier] + list(args)
    pr = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
    time.sleep(secs)
    alive = pr.poll() is None
    if alive:
        os.killpg(pr.pid, signal.SIGKILL)  # tier and its rclone child
    pr.wait()
    return alive


def interrupted_upload():
    p, h = synth("pilot/big.bin", a.big_mib << 20)
    files["big"] = (p, h)
    killed = kill_after(["archive", "--wait", p], 6)
    intact = sha(p) == h
    assert intact, "original changed by interrupted upload"
    st = artifact_state(p)
    _, rec, _, _ = tier("recover")
    _, v, _, dt = tier("archive", "--wait", p)
    st2 = artifact_state(p)
    return {"killed_mid_upload": killed, "original_intact": intact, "state_after_kill": st, "recover": rec, "retry_s": round(dt, 2), "state_after_retry": st2}


def interrupted_download():
    p, h = files["big"]
    tier("evict", p, "--yes")
    tier("reclaim", "--yes")
    assert not os.path.exists(p)
    killed = kill_after(["restore", p], 4)
    partial_at_final = os.path.exists(p)
    leftovers = [f for f in os.listdir(os.path.dirname(p)) if "big" in f and f != "big.bin"]
    _, rec, _, _ = tier("recover")
    _, v, _, dt = tier("restore", p)
    ok = sha(p) == h
    assert ok and not partial_at_final, "partial file exposed or checksum mismatch"
    return {"killed_mid_download": killed, "partial_at_final_path": partial_at_final, "temp_leftovers_before_recover": leftovers, "restore_retry_s": round(dt, 2), "sha256_match": ok}


for name, fn in [
    ("setup isolated home + test remote", setup),
    ("archive copy-only (3 files)", archive_copy_only),
    ("provider verification (full read-back)", provider_verify),
    ("evict to quarantine", evict_to_quarantine),
    ("reclaim --yes (remote re-verify, unlink)", reclaim),
    ("restore + sha256", restore_checksum),
    ("conflict: no-clobber then --keep-both", conflict_no_clobber),
    ("lose registry, rebuild from manifests, restore", rebuild_from_manifests),
    ("SIGKILL mid-upload, recover, retry", interrupted_upload),
    ("SIGKILL mid-download, recover, retry", interrupted_download),
]:
    step(name, fn)

_, objs, _, _ = tier("find", "pilot", ok=False)
report = {
    "remote": a.remote,
    "tier": subprocess.run([a.tier, "--version"], capture_output=True, text=True).stdout.strip(),
    "work_dir": work,
    "total_s": round(time.time() - T0, 1),
    "steps": steps,
    "failures": failures,
    "archived": objs,
}
if a.out:
    with open(a.out, "w") as f:
        json.dump(report, f, indent=2, default=str)
print(f"\n{len(steps) - len(failures)}/{len(steps)} steps passed in {report['total_s']} s; remote folder: {a.remote}")
if not a.keep and not failures:
    shutil.rmtree(work, ignore_errors=True)
sys.exit(1 if failures else 0)
