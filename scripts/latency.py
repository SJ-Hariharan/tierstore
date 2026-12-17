#!/usr/bin/env python3
"""Measure where Drive time goes: tierstore's archive/restore per rclone call vs plain rclone.

A shim placed in front of rclone records every invocation tierstore makes (argv + wall time), so
stages (stat/dedupe, upload to staging, provider hash check, server-side move, manifest write +
read-back, download) are measured directly rather than inferred. The same synthetic file is then
moved with plain rclone (copyto, lsjson --stat, moveto, cat) for comparison.

Usage: scripts/latency.py --tier target/release/tier --remote tierstore-gdrive:tierstore-test/latency-x [--mib 8 32]
"""
import argparse, json, os, shutil, statistics, subprocess, sys, tempfile, time

ap = argparse.ArgumentParser()
ap.add_argument("--tier", required=True)
ap.add_argument("--remote", required=True)
ap.add_argument("--mib", type=int, nargs="+", default=[8, 32])
ap.add_argument("--rclone", default=shutil.which("rclone") or "/opt/homebrew/bin/rclone")
ap.add_argument("--out")
a = ap.parse_args()
assert "test" in a.remote, "use a clearly named test folder"

work = tempfile.mkdtemp(prefix="tierstore-latency-")
home, root = os.path.join(work, "home"), os.path.join(work, "root")
os.makedirs(home); os.makedirs(root)
log = os.path.join(work, "rclone-calls.jsonl")
shim = os.path.join(work, "rclone-shim")
with open(shim, "w") as f:
    f.write(f"""#!/usr/bin/env python3
import json, subprocess, sys, time
t = time.time()
p = subprocess.run([{a.rclone!r}] + sys.argv[1:])
with open({log!r}, "a") as f:
    f.write(json.dumps({{"argv": sys.argv[1:], "s": round(time.time() - t, 3), "rc": p.returncode}}) + "\\n")
sys.exit(p.returncode)
""")
os.chmod(shim, 0o755)
env = dict(os.environ, TIERSTORE_HOME=home)


def tier(*args):
    t = time.time()
    p = subprocess.run([a.tier, *args], env=env, capture_output=True, text=True)
    if p.returncode:
        raise SystemExit(f"tier {args}: {p.stderr}")
    return time.time() - t


def rc(*args, stdout=subprocess.DEVNULL):
    t = time.time()
    p = subprocess.run([a.rclone, *args], stdout=stdout, stderr=subprocess.PIPE, text=True)
    if p.returncode:
        raise SystemExit(f"rclone {args}: {p.stderr[-400:]}")
    return time.time() - t


CMDS = {"copyto", "lsjson", "moveto", "rcat", "cat", "about", "deletefile", "lsf", "listremotes"}


def stage(argv):
    cmd = next((x for x in argv if x in CMDS), "?")
    s = " ".join(argv)
    if cmd == "copyto":
        return "upload (copyto → staging)"
    if cmd == "lsjson" and "--stat" in argv:
        return "stat (size/MD5)"
    if cmd == "lsjson":
        return "list"
    if cmd == "moveto":
        return "server-side move staging→objects"
    if cmd == "rcat":
        return "manifest write (rcat)"
    if cmd == "cat":
        return "manifest read-back (cat)" if "manifests/" in s else "download / read-back (cat)"
    return cmd


def calls_since(n):
    with open(log) as f:
        rows = [json.loads(l) for l in f][n:]
    return rows


def ncalls():
    return sum(1 for _ in open(log)) if os.path.exists(log) else 0


tier("backend", "set-rclone", a.remote)
tier("policy", "set", "backend.rclone_bin", json.dumps(shim))
tier("roots", "add", root)
report = {"remote": a.remote, "rclone": subprocess.run([a.rclone, "version"], capture_output=True, text=True).stdout.split("\n")[0], "runs": []}

# Baselines: process start without network, and one cheap API call.
report["rclone_startup_version_s"] = statistics.median(rc("version") for _ in range(3))
report["rclone_list_api_s"] = statistics.median(rc("lsjson", "--max-depth", "1", a.remote.rsplit("/", 1)[0] + "/") for _ in range(3))
report["rclone_about_s"] = rc("about", "--json", a.remote.split(":")[0] + ":")

for mib in a.mib:
    p = os.path.join(root, f"lat-{mib}m.bin")
    with open(p, "wb") as f:
        f.write(os.urandom(mib << 20))
    run = {"mib": mib}
    n0 = ncalls()
    run["tier_archive_wait_s"] = round(tier("archive", "--wait", p), 2)
    run["tier_archive_calls"] = calls_since(n0)
    tier("evict", p, "--yes")
    tier("reclaim", "--yes")
    n0 = ncalls()
    run["tier_evict_reclaim_calls"] = None
    run["tier_restore_s"] = round(tier("restore", p), 2)
    run["tier_restore_calls"] = calls_since(n0)

    # Plain rclone, same bytes, same remote, separate key prefix.
    k = f"{a.remote}/plain/lat-{mib}m.bin"
    run["plain_upload_copyto_s"] = round(rc("copyto", "--no-traverse", p, k + ".staging"), 2)
    run["plain_stat_s"] = round(rc("lsjson", "--stat", "--hash", k + ".staging"), 2)
    run["plain_moveto_s"] = round(rc("moveto", k + ".staging", k), 2)
    run["plain_download_cat_s"] = round(rc("cat", k), 2)
    run["plain_total_equivalent_s"] = round(run["plain_upload_copyto_s"] + run["plain_stat_s"] + run["plain_moveto_s"], 2)
    by = {}
    for c in run["tier_archive_calls"]:
        by.setdefault(stage(c["argv"]), []).append(c["s"])
    run["tier_archive_stages"] = {k2: {"calls": len(v), "total_s": round(sum(v), 2)} for k2, v in by.items()}
    run["tier_archive_rclone_total_s"] = round(sum(c["s"] for c in run["tier_archive_calls"]), 2)
    run["tier_archive_overhead_s"] = round(run["tier_archive_wait_s"] - run["tier_archive_rclone_total_s"], 2)
    report["runs"].append(run)
    print(json.dumps({k2: v for k2, v in run.items() if not k2.endswith("_calls")}, indent=1), flush=True)

print(json.dumps({k: v for k, v in report.items() if k != "runs"}, indent=1))
if a.out:
    json.dump(report, open(a.out, "w"), indent=1)
