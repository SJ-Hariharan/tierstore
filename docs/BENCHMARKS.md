# Benchmarks

Reproduce with `cargo build --release && scripts/bench.sh`. Parameters: `SMALL`, `BIG_MB`, `BIG_N`
and `IDLE_SECS`. Everything happens in a fresh temp dir that is deleted afterwards. The data is
synthetic (random bytes).

**What these numbers are.** They use the local-directory backend on the same SSD, so they measure
tierstore's own overhead: hashing, staging, verification, SQLite and placement. They are **not** cloud
throughput. With Google Drive, the network and Drive's rate limits dominate (see the Drive section below).

Machine: Apple M1, 8 GB RAM, 256 GB SSD (~37 GB free), macOS 15.5. Release build, 2026-12-07.
There were two consecutive runs, and the spread between them is ordinary laptop I/O variance (other
apps were running).

| Measurement | Run 1 | Run 2 |
|---|---|---|
| Cold scan: 20,000 small files + 5 × 256 MiB, size-collision candidates fully hashed | 0.76 s | 1.90 s |
| Warm rescan, nothing changed | 0.23 s | 0.96 s |
| Scan peak RSS | 11.1 MiB | 10.8 MiB |
| Baseline `cp` of 1 GiB (same SSD) | 1.19 s (856 MiB/s) | 1.38 s (742 MiB/s) |
| Archive + verify 1 GiB (4 × 256 MiB) | 7.5 s (137 MiB/s) | 11.7 s (87 MiB/s) |
| Archive peak RSS | 12.0 MiB | 9.0 MiB |
| Archive of a 256 MiB duplicate | 1.2 s, 0 bytes uploaded | 2.6 s, 0 bytes uploaded |
| Restore 256 MiB after eviction + purge (copy, BLAKE3 verify, no-clobber place) | 0.64 s (402 MiB/s) | 1.13 s (226 MiB/s) |
| Restore peak RSS | 7.7 MiB | 8.0 MiB |
| Idle daemon after 60 s (no UI) | 3.4 MiB RSS, 0.08 s CPU | 3.6 MiB RSS, 0.09 s CPU |

## Reading the numbers

- **Archive is about 6–9× slower than `cp`** on the local backend, by design. Each byte is read to
  hash (BLAKE3 + MD5 in one pass), copied to `staging/`, then read back in full to verify, because
  the local backend has no server-side checksum. The single-threaded MD5 is the main CPU cost. With Drive,
  verification uses Drive's own MD5 instead of a read-back, and upload bandwidth will be the
  bottleneck.
- **Dedup** skipped the upload entirely. The time spent is hashing the local file plus re-verifying
  the existing remote object.
- **Memory stays flat** (about 8–12 MiB) regardless of file size, because transfers stream in fixed buffers.
- **Not measured:** a 10 GB+ run, sustained Drive throughput, and CPU under sustained watcher churn.

## Google Drive (real, via rclone 1.76.0) — 2026-12-07

Synthetic files only, sent to a separate `tierstore-test` folder through a `drive.file`-scoped
remote, on a home connection. These are small samples, so treat them as indicative only.

| Measurement | Result |
|---|---|
| Archive 1 MiB + 32 MiB (upload to staging, provider-MD5 verify, server-side move, manifests) | 95 s |
| Archive of a 32 MiB duplicate | 18 s, 0 bytes uploaded (only checks the remote object) |
| Restore 32 MiB (`rclone cat` → BLAKE3 verify → no-clobber place), 4 runs | 72 s, 141 s, 15 s, 15 s |
| Plain `rclone copyto` / `rclone cat` of the same 32 MiB, for comparison | 15 s up; 6–13 s down |
| Remote checks before eviction (`lsjson --stat --hash`) | ~5 s |

Almost all restore time is inside a single `rclone cat` call. The same command against the same object
took anywhere from 15 s to 141 s, and the fast runs match plain rclone. So the spread comes from Drive
or the network, not tierstore. Each tierstore operation also pays rclone's per-process
startup and Drive API latency (seconds), which dominates for small files.

Second run, 2026-12-08 (phase 2, same folder and connection), two synthetic files of 256 KiB + 128 KiB:
upload + MD5 verify took 55 s for both, `tier reclaim --yes` (remote re-verify, then delete) took 10 s,
and each restore by download took about 7 s. Checksums matched. For small files the time is almost entirely
per-call rclone/Drive latency.

## Drive latency, per stage — 2026-12-08

`scripts/latency.py` puts a timing shim in front of rclone, so every call tierstore makes is
measured, then moves the same bytes with plain rclone. It used synthetic 8 MiB and 32 MiB files
in `tierstore-test/latency-20261208-*`, over the same home connection.

| Stage (one archived file) | Path addressing (c69e2fb) | Folder-ID pinning (7ab7767) |
|---|---|---|
| rclone process start (`rclone version`) | 0.04 s | 0.04 s |
| Resolve the folder ID (once per process) | — | 1.5–2.3 s |
| Pre-dedupe stat of `objects/…` | 3.0–5.0 s | 2.5–3.8 s |
| `about` (cloud free space) | 1.2 s | 1.1 s |
| Upload `copyto` → staging, 8 MiB / 32 MiB | 16.4 s / 30.7 s | 8.0 s / 64.2 s (bandwidth noise) |
| Stat staging (size + Drive MD5) | 4.8–5.4 s | 2.6–3.1 s |
| Stat `objects/…` before promotion | 3.8–4.8 s | 3.1–3.3 s |
| Server-side `moveto` staging → objects | 13.0–13.4 s | 7.4–9.1 s |
| Stat after the move | 5.7–6.1 s | 3.6–4.3 s |
| Manifest write + read-back | 9.8–13.6 s | 6.8–7.0 s |
| **Metadata total, excluding the upload** | **44–46 s** | **32–33 s** |
| Restore (`cat` + BLAKE3) | 9.6–11.4 s | 10.2–12.5 s |

Plain rclone on the same files: `copyto` took 10–114 s for 32 MiB across runs, `lsjson --stat`
~5 s, `moveto` ~9 s, and `cat` 9–11 s.

Findings:

- Each rclone invocation spends its time resolving the Drive path, about 0.4–0.65 s per folder level:
  root ID, then `tierstore-test`, then the subfolders. Doing the transfer is a small part of it.
  rclone's own debug log suggests pinning `root_folder_id`. tierstore now resolves the configured
  folder's ID once per process and addresses keys relative to it, and that cut metadata time per
  archived file by about 28%.
- A restore is a single download, so pinning neither helps nor hurts it overall: it saves path
  lookups and adds the one-off folder lookup.
- Upload bandwidth on this connection ran at 0.5–1 MB/s, and plain rclone was no faster. That
  bandwidth, not tierstore, bounds large files.
- What was **not** changed: the verification calls (stat staging, stat before promotion, stat after
  the move, manifest read-back). Each one is part of the safety model: no unverified promotion, no
  duplicate objects (Drive allows duplicate names), and a manifest proven readable. A long-lived
  `rclone rcd` would remove the per-process cost (implemented since; see the 2026-12-11 A/B below).
- No byte-level resume: an interrupted transfer restarts from zero.

## Real Drive pilot (`scripts/drive_pilot.py`) — 2026-12-08

Three synthetic files (1, 3 and 2 MiB) plus one large file for the interruption steps (48 MiB, then
24 MiB). Each run used an isolated home and `tierstore-test/pilot-20261208-*`.

| Step | Path addressing (run 2) | Folder pinning (run 3)\* |
|---|---|---|
| Archive 3 files, copy-only | 122 s | 125 s |
| `tier verify --all` (full read-back) | 45 s | 143 s |
| Evict 3 files | 19.5 s | 68.5 s |
| `reclaim --yes` (remote re-verify) | 17.5 s | 62.4 s |
| Restore + sha256 | 10.2 s | 10.3 s |
| Rebuild from manifests + restore | 49.2 s | 51.5 s |
| SIGKILL mid-download, recover, retry | 36.8 s | 37.7 s |
| Total | 394 s | 629 s |

\*Run 3 overlapped the 141 MiB real-world archive on the same uplink, so its times are not a clean
comparison. The isolated per-stage numbers above are the ones to compare. Both runs passed 10/10.

## Drive A/B: persistent `rclone rcd` and small-file bundles — 2026-12-11

`scripts/drive_perf.py`, real Google Drive (`tierstore-gdrive:tierstore-test/perf-20261211/…`), the
same 14 synthetic files (4.75 MiB: 10 small + 4 larger) for every run, debug build `4abbea1`.
Variants ran **interleaved** (cli → rcd → rcd-bundle, then again) so network drift hits all three.
Each run: archive + verify everything, evict + purge, then restore everything and compare bytes.
Raw: `bench/raw/drive-perf-20261211-154923.jsonl`, `bench/raw/drive-perf-ab.log`.

| variant | round | archive s | s/file | KB/s | evict+purge s | restore s | restore s/file | peak RSS MiB (archive / restore) | restored bytes identical |
|---|---|---|---|---|---|---|---|---|---|
| cli | 1 | 755 | 53.9 | 7 | 289 | 129 | 9.2 | 124 / 64 | yes |
| rcd | 1 | 132 | 9.4 | 38 | 66 | 41 | 2.9 | 68 / 64 | yes |
| rcd-bundle | 1 | 29 | 2.1 | 171 | 143 | 49 | 3.5 | 103 / 63 | yes |
| cli | 2 | 366 | 26.1 | 14 | 127 | 73 | 5.2 | 122 / 68 | yes |
| rcd | 2 | 124 | 8.9 | 40 | 58 | 40 | 2.8 | 89 / 69 | yes |
| rcd-bundle | 2 | 29 | 2.1 | 170 | 59 | 34 | 2.4 | 123 / 70 | yes |

**Decision.** Keep both. A persistent `rclone rcd` (one process, warm Drive directory cache)
cut archive time 3–6× and restore time 2–3× against one `rclone` process per call. Bundling small files
on top cut archive time another 4×, with identical restores. Costs and caveats: rcd used *less* process-tree
memory than spawning rclone per call (68–89 vs 122–124 MiB peak while archiving); bundling added memory
back (103–123 MiB) while building packs. Bundle evict+purge was 143 s in round 1 and 59 s in round 2, and
bundle restore 49 s then 34 s (Drive metadata latency varies), so those columns are noise at this sample
size. Two rounds
of 14 files is a small sample; the archive improvement is far larger than the spread between rounds.

## Scale on the local backend — 2026-12-11

`cargo test --release --test scale -- --ignored --nocapture --test-threads 1`; raw:
`bench/raw/scale-local-20261211-1500.txt`. Same SSD, so this is Tierstore's own overhead.

| test | size | archive | evict+purge | restore | peak RSS |
|---|---|---|---|---|---|
| one 1 GiB file | 1 GiB | 6.4 s (168 MB/s) | 7.6 s | 1.6 s (683 MB/s), identical | 17 MiB |
| 10,000 small files | 44 MiB | 141 s (71 files/s) | 192 s | 91 s (110 files/s), identical | 27 MiB |

Memory stays flat regardless of file size or count. Many small files are dominated by per-file
fsync, hashing and SQLite work; on Drive, bundles matter far more than this.

## Autonomous Agent-First E2E Validation (`scripts/validate_e2e.py`) — 2026-12-15

14-scenario validation harness (`target/debug/tier`, `LocalBackend` on `/System/Volumes/Data` + `tests/fake-rclone` contract shim for auth/offline testing, isolated `$TMPDIR` workspaces, 60 s daemon soak). Raw: `bench/raw/e2e-validation-20261215.md`, `bench/raw/e2e-validation-20261215.json`.

| Metric | Measured Result |
|---|---|
| Scenarios passed | **14/14** in `68.99 s` |
| Archive + verify throughput (3 files, 14 MiB total) | `1.64 s` (`8.59 MB/s`) |
| Reclaimed local storage from quarantine | `14,790,656 bytes` (`14 MiB`) |
| `ensure_local` restore latency & throughput (8 MiB model, BLAKE3 + SHA256 verified) | `0.144 s` (`55.36 MB/s`) |
| Safe regeneration roundtrip (`clean` → `reclaim` → cloud input restore → `make` rebuild) | Byte-identical SHA256 output |
| 60 s autonomous daemon soak (`max RSS`, CPU time) | `18.92 MiB` max RSS, `0:00.14` CPU |

## Tierstore v2.0 Verification — 2026-12-30

- **Rust test suite (`cargo test`)**: **165 passed, 0 failed** (3 ignored: 2 opt-in `scale` tests + 1 live `live_gdrive_v2_benchmark`).
- **`tests/gdrive_native.rs`** (`tiny_http` in-process Drive API v3 mock): `1.69 s` — verifies 9 MiB resumable upload across `308 Resume Incomplete`, `PATCH` move, `Range` download, `drive_nodes` cache hit (zero extra `list` calls), `401` silent OAuth refresh (`0600`), `429` retry, `403` quota mapping, `staging/` delete guard, and `rclone.conf` import.
- **`tests/memory_and_hooks.rs`**: `5.22 s` — verifies GGUF/Safetensors/CSV/JSONL/Markdown/project zero-LLM digests, FTS5 BM25 `remember`/`recall`/`forget`, MCP `resources/list` + `resources/read`, `PreToolUse` auto-hydration, smart Zstd compression (`<50%` stored ratio on repetitive logs), FastCDC cross-file chunk dedup (two 11 MiB files sharing 10 MiB prefix), and `tier auto` presets.
- **Live Google Drive v2 probe (`live_gdrive_v2_benchmark`)**: `GDriveAuth::import_from_rclone_conf` completed in `17.2 ms` (`0600`); TLS refresh probe to `oauth2.googleapis.com/token` returned `HTTP 400 invalid_grant` (existing OAuth grant expired 2026-12-22) and classified cleanly as `ErrKind::Auth` in `0.38 s` with zero leaked secrets. Re-run `cargo test --test gdrive_native live_gdrive_v2_benchmark -- --ignored --nocapture` after re-authorizing OAuth to record live Drive throughput numbers.

## Live Google Drive API v3 Benchmark (v2.0 vs v2.5) — 2026-12-30

Synthetic files (`bench_logs.jsonl` `2,097,107 B` + `bench_rand.bin` `1,048,576 B` = `3,145,683 B` raw) uploaded, verified, evicted, and restored end-to-end against `tierstore-test-v2-bench` on real Google Drive API v3 (`4.8 TiB` free, zero `rclone` subprocesses):

| Measurement | v2.0 (`d872b30`) | v2.5 (inline MD5 + streaming) | Legacy `rclone` (256+128 KiB, 2026-12-08) |
|---|---|---|---|
| `auth_import_ms` (`rclone.conf` → `0600`) | `17.2 ms` | `18.0 ms` | — |
| `drive_check_ms` | `1,293.9 ms` | `572.8 ms` | `1,500–2,300 ms` |
| `drive_capacity_ms` | `337.8 ms` | `354.0 ms` | `1,200 ms` |
| `status_latency_ms` (in-process cached) | `0.63–1.65 ms` | `0.63–2.03 ms` | — |
| Upload + verify both files (3.0 MiB raw) | `14,780.6 ms` | **`12,049.5 ms`** (`-18.5%`) | `55,000 ms` (0.375 MiB raw) |
| Zstd ratio on 2 MiB JSONL | `2,097,107 B → 281 B` (`provider_md5_zstd`) | `2,097,107 B → 281 B` (`provider_md5_zstd`) | uncompressed |
| Incompressible 1 MiB random `.bin` | `compression=none` (`provider_md5`) | `compression=none` (`provider_md5`) | uncompressed |
| Restore 2 MiB JSONL (decompressed, BLAKE3 OK) | `1,693.2 ms` | `1,799.5 ms` | `~7,000 ms` |
| Restore 1 MiB random `.bin` (BLAKE3 OK) | `1,822.4 ms` | `3,023.5 ms` (network variance) | `~7,000 ms` |

- **v2.5 Rust test suite**: **167 passed, 0 failed** (3 ignored: 2 opt-in `scale` + `live_gdrive_v2_benchmark`).
