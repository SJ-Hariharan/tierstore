#!/usr/bin/env bash
# Synthetic benchmarks. Everything lives under $BENCH_DIR (default: a fresh temp dir) and is
# removed at the end. Never points at real user folders. Uses the local-directory backend
# (same volume), so transfer numbers measure tierstore overhead, not network/cloud speed.
set -euo pipefail
BIN=${BIN:-$(cd "$(dirname "$0")/.." && pwd)/target/release/tier}
BENCH_DIR=${BENCH_DIR:-$(mktemp -d "${TMPDIR:-/tmp}/tier-bench.XXXXXX")}
SMALL=${SMALL:-20000}        # small files for the scan benchmark
BIG_MB=${BIG_MB:-256}        # size of each large file
BIG_N=${BIG_N:-4}            # number of large files
export TIERSTORE_HOME="$BENCH_DIR/home"
R="$BENCH_DIR/root"; REM="$BENCH_DIR/remote"
mkdir -p "$R/small" "$R/big" "$REM" "$TIERSTORE_HOME"
trap 'rm -rf "$BENCH_DIR"' EXIT

ms() { python3 -c 'import time;print(int(time.time()*1000))'; }
peak() { /usr/bin/time -l "$@" 2>&1 >/dev/null | awk '/maximum resident set size/{printf "%.1f MiB", $1/1048576}'; }

echo "# tierstore benchmark  $(date -u +%FT%TZ)  $(sysctl -n machdep.cpu.brand_string)  $(( $(sysctl -n hw.memsize)/1073741824 )) GiB RAM"
echo "binary: $BIN"

# --- data ---
python3 - "$R/small" "$SMALL" <<'EOF'
import os, sys
d, n = sys.argv[1], int(sys.argv[2])
for i in range(n):
    sub = os.path.join(d, f"d{i // 500:03d}")
    os.makedirs(sub, exist_ok=True)
    with open(os.path.join(sub, f"f{i:05d}.txt"), "wb") as f:
        f.write(os.urandom(512 + (i % 7) * 300))
EOF
for i in $(seq 1 "$BIG_N"); do head -c $((BIG_MB * 1048576)) /dev/urandom > "$R/big/blob$i.bin"; done
cp "$R/big/blob1.bin" "$R/big/blob1-copy.bin"          # duplicate for dedup
TOTAL_MB=$((BIG_MB * BIG_N))
"$BIN" roots add "$R" >/dev/null
"$BIN" backend set-local "$REM" >/dev/null

# --- scan ---
t0=$(ms); "$BIN" scan >/dev/null; t1=$(ms)
echo "scan (cold, $SMALL small + $((BIG_N + 1)) large files, size-collision candidates hashed): $((t1 - t0)) ms"
t0=$(ms); "$BIN" scan >/dev/null; t1=$(ms)
echo "scan (warm, unchanged): $((t1 - t0)) ms"
echo "scan peak RSS: $(peak "$BIN" scan)"

# --- baseline copy ---
t0=$(ms); cp "$R"/big/blob[0-9].bin "$BENCH_DIR/" ; t1=$(ms); rm -f "$BENCH_DIR"/blob*.bin
echo "baseline cp of ${TOTAL_MB} MiB: $((t1 - t0)) ms ($(( TOTAL_MB * 1000 / (t1 - t0 + 1) )) MiB/s)"

# --- archive (upload + verify, no eviction) ---
t0=$(ms)
RSS=$(peak "$BIN" archive "$R"/big/blob[0-9].bin --wait)
t1=$(ms)
echo "archive+verify ${TOTAL_MB} MiB (local backend): $((t1 - t0)) ms ($(( TOTAL_MB * 1000 / (t1 - t0 + 1) )) MiB/s), peak RSS $RSS"
before=$(du -sk "$REM" | cut -f1)
t0=$(ms); "$BIN" archive "$R/big/blob1-copy.bin" --wait >/dev/null; t1=$(ms)
after=$(du -sk "$REM" | cut -f1)
echo "duplicate archive: $((t1 - t0)) ms, remote grew $(( (after - before) / 1024 )) MiB (avoided ${BIG_MB} MiB upload)"

# --- evict + restore ---
SUM=$(shasum -a 256 "$R/big/blob2.bin" | cut -d' ' -f1)
"$BIN" evict "$R/big/blob2.bin" --yes >/dev/null
"$BIN" purge --now --yes >/dev/null
t0=$(ms); RSS=$(peak "$BIN" restore "$R/big/blob2.bin"); t1=$(ms)
[ "$(shasum -a 256 "$R/big/blob2.bin" | cut -d' ' -f1)" = "$SUM" ] || { echo "ERROR: restored bytes differ" >&2; exit 1; }
echo "restore ${BIG_MB} MiB after eviction (download + BLAKE3 verify + place): $((t1 - t0)) ms ($(( BIG_MB * 1000 / (t1 - t0 + 1) )) MiB/s), peak RSS $RSS"

# --- idle daemon ---
"$BIN" daemon --no-ui >/dev/null 2>&1 &
DP=$!
sleep "${IDLE_SECS:-60}"
ps -o rss=,time= -p "$DP" | awk -v s="${IDLE_SECS:-60}" '{printf "idle daemon after %ss: RSS %.1f MiB, CPU time %s\n", s, $1/1024, $2}'
kill -TERM "$DP"; wait "$DP" 2>/dev/null || true
