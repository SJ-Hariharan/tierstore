#!/usr/bin/env python3
"""Before/after performance on real Google Drive, synthetic files only.

Each run: fresh TIERSTORE_HOME, a fresh Drive folder under tierstore-gdrive:tierstore-test/
(so content dedup cannot help), the SAME synthetic files (fixed seeds), then
  archive (upload + verify + manifest)  ->  evict (re-verify + purge, grace 0)  ->  restore.
Variants run interleaved (A B A B ...) so network drift hits both. Measured per phase:
wall seconds, seconds per file, MB/s, peak RSS of the tier process tree (tier + rclone children,
sampled every 0.1 s) and the max single-process RSS from /usr/bin/time -l.

Usage: scripts/drive_perf.py --bin bench/bin/tier-perf --variants cli,rcd --rounds 2
Writes JSON lines to bench/raw/drive-perf-<timestamp>.jsonl. Never deletes Drive objects.
"""
import argparse, json, os, random, re, shutil, subprocess, sys, tempfile, threading, time

REMOTE_BASE = "tierstore-gdrive:tierstore-test"

VARIANTS = {
    # name: config patch applied on top of the base
    # (bundling is on by default in the binary, so every variant states it explicitly)
    "cli": {"backend": {"rcd": False}, "transfers": {"concurrency": 2}, "archive": {"bundle_small_files": False}},
    "rcd": {"backend": {"rcd": True}, "transfers": {"concurrency": 2}, "archive": {"bundle_small_files": False}},
    "rcd-c1": {"backend": {"rcd": True}, "transfers": {"concurrency": 1}, "archive": {"bundle_small_files": False}},
    "rcd-c4": {"backend": {"rcd": True}, "transfers": {"concurrency": 4}, "archive": {"bundle_small_files": False}},
    "rcd-bundle": {"backend": {"rcd": True}, "transfers": {"concurrency": 2}, "archive": {"bundle_small_files": True}},
    "rcd-bw256": {"backend": {"rcd": True}, "transfers": {"concurrency": 2, "upload_kbps": 256}, "archive": {"bundle_small_files": False}},
}


def tree_rss_kb(pid):
    """Sum RSS (KiB) of pid and its descendants."""
    try:
        out = subprocess.run(["/bin/ps", "-A", "-o", "pid=,ppid=,rss="], capture_output=True, text=True).stdout
    except Exception:
        return 0
    kids, rss = {}, {}
    for line in out.splitlines():
        p = line.split()
        if len(p) != 3:
            continue
        a, b, r = int(p[0]), int(p[1]), int(p[2])
        kids.setdefault(b, []).append(a)
        rss[a] = r
    total, stack = 0, [pid]
    while stack:
        x = stack.pop()
        total += rss.get(x, 0)
        stack.extend(kids.get(x, []))
    return total


def timed(cmd, env):
    """Run under /usr/bin/time -l, sampling the process tree RSS. Returns (secs, rc, out, peak_tree_kb, maxrss_bytes)."""
    t0 = time.time()
    p = subprocess.Popen(["/usr/bin/time", "-l"] + cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    peak = [0]
    stop = threading.Event()

    def sample():
        while not stop.is_set():
            peak[0] = max(peak[0], tree_rss_kb(p.pid))
            time.sleep(0.1)

    th = threading.Thread(target=sample, daemon=True)
    th.start()
    out, err = p.communicate()
    stop.set()
    th.join()
    secs = time.time() - t0
    m = re.search(r"(\d+)\s+maximum resident set size", err)
    return secs, p.returncode, out + err, peak[0], int(m.group(1)) if m else None


def make_files(root, n_small, small_kib, n_med, med_mib):
    files = []
    for i in range(n_small):
        p = os.path.join(root, "small", f"s{i:03d}.bin")
        files.append((p, random.Random(1000 + i).randbytes(small_kib * 1024)))
    for i in range(n_med):
        p = os.path.join(root, "medium", f"m{i:02d}.bin")
        files.append((p, random.Random(2000 + i).randbytes(med_mib << 20)))
    old = time.time() - 90 * 86400
    for p, b in files:
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "wb") as f:
            f.write(b)
        os.utime(p, (old, old))
    return files


def run_one(bin_, variant, run_id, args, log):
    # canonical path: the registry records /private/var/..., not /var/...
    work = os.path.realpath(tempfile.mkdtemp(prefix="tsperf-"))
    home, root = os.path.join(work, "home"), os.path.join(work, "root")
    os.makedirs(home)
    os.makedirs(root)
    env = dict(os.environ, TIERSTORE_HOME=home)
    env.pop("TIERSTORE_ALLOW_FAULTS", None)
    files = make_files(root, args.small, args.small_kib, args.medium, args.medium_mib)
    total = sum(len(b) for _, b in files)
    remote = f"{REMOTE_BASE}/{args.folder}/{run_id}"

    def tier(*a, check=True):
        r = subprocess.run([bin_] + list(a), env=env, capture_output=True, text=True)
        if check and r.returncode != 0:
            raise RuntimeError(f"tier {a}: {r.stdout}{r.stderr}")
        return r

    tier("backend", "set-rclone", remote)
    patch = {"archive": {"quarantine_hours": 0}, "budgets": {"cloud_min_free_bytes": 0}}
    for k, v in VARIANTS[variant].items():
        patch.setdefault(k, {}).update(v)
    for sect, kv in patch.items():
        for k, v in kv.items():
            tier("policy", "set", f"{sect}.{k}", json.dumps(v) if not isinstance(v, str) else v)
    tier("roots", "add", root)
    paths = [p for p, _ in files]
    rec = {"variant": variant, "run_id": run_id, "remote": remote, "files": len(files), "bytes": total, "version": tier("--version").stdout.strip()}

    secs, rc, out, peak, maxrss = timed([bin_, "--json", "archive", *paths, "--wait"], env)
    states = []
    try:
        states = [x.get("state") for x in json.loads(out[: out.rfind("]") + 1])]
    except Exception:
        pass
    rec["archive"] = {"secs": secs, "rc": rc, "s_per_file": secs / len(files), "MBps": total / 1e6 / secs, "peak_tree_rss_kb": peak, "max_rss_bytes": maxrss, "archived": states.count("archived")}

    t0 = time.time()
    for p in paths:
        tier("evict", p, "--yes")
    rec["evict_purge"] = {"secs": time.time() - t0, "s_per_file": (time.time() - t0) / len(files)}

    secs, rc, out, peak, maxrss = timed([bin_, "restore-dir", root], env)
    ok = all(os.path.exists(p) and open(p, "rb").read() == b for p, b in files)
    if not ok or rc != 0:
        rec["restore_output_tail"] = out[-2000:]
    rec["restore"] = {"secs": secs, "rc": rc, "s_per_file": secs / len(files), "MBps": total / 1e6 / secs, "peak_tree_rss_kb": peak, "max_rss_bytes": maxrss, "bytes_identical": ok}
    rec["ts"] = time.strftime("%Y-%m-%dT%H:%M:%S")
    log.write(json.dumps(rec) + "\n")
    log.flush()
    print(json.dumps(rec), flush=True)
    shutil.rmtree(work, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--variants", default="cli,rcd")
    ap.add_argument("--rounds", type=int, default=2)
    ap.add_argument("--small", type=int, default=12)
    ap.add_argument("--small-kib", type=int, default=64)
    ap.add_argument("--medium", type=int, default=2)
    ap.add_argument("--medium-mib", type=int, default=2)
    ap.add_argument("--folder", default="perf-" + time.strftime("%Y%m%d"))
    ap.add_argument("--out", default=None)
    args = ap.parse_args()
    bin_ = os.path.abspath(args.bin)
    os.makedirs("bench/raw", exist_ok=True)
    out = args.out or f"bench/raw/drive-perf-{time.strftime('%Y%m%d-%H%M%S')}.jsonl"
    variants = args.variants.split(",")
    with open(out, "a") as log:
        for r in range(args.rounds):
            for v in variants:  # interleaved: A B A B
                run_id = f"{v}-r{r + 1}-{int(time.time())}"
                try:
                    run_one(bin_, v, run_id, args, log)
                except Exception as x:  # record and keep going: one bad run must not lose the rest
                    rec = {"variant": v, "run_id": run_id, "error": str(x)[-2000:], "ts": time.strftime("%Y-%m-%dT%H:%M:%S")}
                    log.write(json.dumps(rec) + "\n")
                    log.flush()
                    print(json.dumps(rec), flush=True)
    print("wrote", out)


if __name__ == "__main__":
    sys.exit(main())
