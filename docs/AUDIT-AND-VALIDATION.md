# Tierstore — Audit, Architectural Evolution, Security Hardening, and Validation (2026-12-15 – 2026-12-17)

## 1. Repository Audit Summary

Auditing the original repository revealed a strong safety core — atomic same-volume quarantine, failpoint crash testing (`tests/crash_matrix.rs`), single-pass BLAKE3+MD5 verification, persistent `rclone rcd`, small-file bundles, remote JSON manifests for DB reconstruction, token-scoped MCP, and a static web UI + SwiftUI menu bar — alongside seven major autonomous-agent gaps:

1. **Host & Drive reality check**: On the target Apple Silicon Mac (`Darwin 24.5.0`, `arm64`, macOS 15.5), `/dev/disk3s5` (`/System/Volumes/Data`) was near capacity (initially ~4.2 GiB free of 228 GiB). Once the `tierstore-gdrive:` OAuth token was re-authorized, live checks verified **4.83 TiB free** and full BLAKE3 read-back of existing archived model weights (`141.1 MiB`). When OAuth tokens expire (`invalid_grant`), `transfer.rs` pauses retries with a `cloud_auth` alert until `rclone config reconnect`.
2. **Simplistic decision model**: `policy::cold_candidates` previously ranked purely by `size * idle_secs`, ignoring active project status, restore thrashing, reproducibility cost, sensitivity/importance, and dependencies.
3. **No closed-loop reproducibility**: `classify::regenerable_dir` was report-only for individual build outputs/datasets, lacking a persistent registry, quarantine cleanup tracking, input dependency checks, or non-shell regeneration.
4. **No project continuity across tiers**: Agents lacked structured cross-tier project manifests, provenance annotations, per-path scoring explanations, and cross-agent decision histories preserved in remote manifests.
5. **Auth/quota retry storms**: Expired OAuth or full quota burned 8 retries silently before failing, without a circuit breaker or surfaced alerts.
6. **Limited client onboarding & hooks**: Missing generic MCP snippet client and automatic `SessionStart` low-storage/alert surfacing for Claude Code, plus missing `ANTIGRAVITY_AGENT` guard in `person_only`.
7. **Security & edge-case exposures**: Identified via independent adversarial code audit after initial implementation (see §4).

## 2. Architectural Decisions

| Area | Decision | Why | Rejected |
|---|---|---|---|
| System shape | Keep & evolve Rust hybrid (`tier` CLI + LaunchAgent daemon + stdio MCP + static UI + SwiftUI app) | Single-binary deployment, <20 MiB peak RSS during soak, SQLite WAL shared state, 29-failpoint crash harness already verified | Green-field rewrite, FUSE/File Provider |
| Hydration model | Explicit MCP (`project_preflight`, `ensure_local`, `path_state`) rather than virtual filesystem | File Provider requires signed/privileged macOS app extension; explicit tools never fake transparent Finder/FS hydration | macOS File Provider / FUSE-T |
| Storage decisions | Deterministic multi-factor scoring (`src/scoring.rs`) | Weighted ranking (`clean` `3.0x` > `evict` `2.0x` > `archive_evict` `1.0x`) with active-project protection, `restore_count` thrash damping, sensitivity/importance multipliers, and dependency checks — zero LLM cost | Naive `size * age`, LLM-per-file classification |
| Reproducibility | `reproducibles` V3 table + `src/repro.rs` | Records `recipe_argv` (no shell), `workdir`, and `inputs`; cleans via quarantine with descendant/git/input checks; restores quarantined dir or rebuilds after restoring cloud-only inputs | Arbitrary shell commands, immediate deletion |
| Agent continuity | `annotations` V3 table + remote manifest metadata + `src/context.rs` | Persists `importance`, `sensitivity`, `provenance`, `summary`, `dependencies`, and `tags` across eviction and `recovery::rebuild_from_remote` | Ephemeral conversation memory |
| Failure resilience | `alerts` V3 table + `cloud_blocked` circuit breaker (`src/alerts.rs`, `src/transfer.rs`) | Stops retry storms on `ErrKind::Auth`/`Quota`; surfaces deduplicated alerts in CLI, UI, MCP, and `SessionStart` hook; parallel `restore_many` (`1..=4` workers) | Blind exponential retry loops |

## 3. Code & Schema Changes

- **SQLite V3 (`src/db.rs`)**: Forward-compatible `V3` migration adds `restore_count` and `sensitivity` to `artifacts`, creates `reproducibles`, `annotations`, and `alerts` (plus partial unique index `idx_alerts_active_kind`), and validates schema version bounds before enabling WAL.
- **Intelligence & Reproducibility (`src/scoring.rs`, `src/repro.rs`, `src/classify.rs`, `src/policy.rs`)**: Added `.venv-*` / `venv-*` / `.mlvenv` / `.cargo-home` classification, `InferredRecipe`, `clean` proposal action & `auto_clean_reproducible` policy, AI agent cache suggestions (`~/.claude`, `~/.codex`, `~/.gemini`, `~/.cache/uv`), and `scoring::rank_candidates`.
- **Context, Catalog, Alerts & Continuity (`src/context.rs`, `src/alerts.rs`, `src/transfer.rs`, `src/recovery.rs`, `src/project.rs`)**: Added `project_context` (with per-subproject `projects_index`, `relative_path`, and `restore_hint`), atomic per-root `<root>/.tierstore/catalog.json` manifests (skipped inside un-ignored git worktrees), `.mlvenv`/ML project discovery, `explain_path`, `optimize_project`, `annotate`, `storage_history`, `ensure_local`/`path_state` quarantine-reproducible & emptied-directory restoration, `alerts::{raise, resolve, active, list}`, circuit breaker + 6h rate-limited macOS notifications.
- **Agent & CLI Interfaces (`src/mcp.rs`, `src/agent_tools.rs`, `src/access.rs`, `src/onboard.rs`, `src/integrations.rs`, `src/main.rs`, `src/server.rs`, `ui/`)**: Added scopes `annotate` and `regenerate`, 8 new MCP tools (40 total), `generic` integration & `--hook` for Claude Code `SessionStart`, `ANTIGRAVITY_AGENT` person-only shell guard, CLI subcommands (`context`, `explain`, `annotate`, `repro`, `alerts`), and UI alerts banner + API endpoints (`/api/alerts`, `/api/reproducibles`, `/api/context`, `/api/explain`).

## 4. Independent Security & Reliability Audit Remediations

All 6 High-severity and 9 Medium-severity findings (+ read-path containment) identified during the independent adversarial audit were fixed and verified in `tests/security_audit.rs` (11/11 passing):

- **H1 (`src/repro.rs`)**: Replaced bare binary allowlisting in MCP mode with strict per-tool subcommand and flag allowlists (blocking `uv run`, `poetry run`, `make --eval`/`SHELL=`, `cargo --config`, `npm run`, URLs, `cmake -P`, `go run`/`-exec`, `swift -e`, `python3 -c`/`-m pytest`), removed `./gradlew` & path-based executables, rejected untrimmed `argv[0]`, and enforced non-protected / non-excluded `workdir` (also adding `**/.git` and `**/.tierstore` to `PROTECTED` in `src/paths.rs`).
- **H2 (`src/context.rs`, `src/scoring.rs`, `src/archive.rs`, `src/access.rs`)**: Blocked agent actors from downgrading `local_only`/`authoritative` sensitivity or `high`/`critical` importance, blocked marking managed roots `disposable`, merged competing annotation rows with deterministic "most protective wins" precedence in `scoring.rs`, and enforced `local_only`/`critical` checks inside `archive::evict`.
- **H3 (`src/agent.rs`, `src/agent_tools.rs`, `src/repro.rs`)**: Closed `mcp.allow_restore = false` bypasses across `agent::preflight` (`is_agent_actor`), `ensure_local`, `undo_eviction`, and `regenerate_artifact`.
- **H4 (`src/archive.rs`, `src/repro.rs`, `src/proposals.rs`)**: Added `archive::is_dir_held` to check descendant active leases and pinned artifacts before cleaning any directory.
- **H5 (`src/policy.rs`, `src/agent.rs`)**: Bounded `reserve_storage` to volume capacity using saturating arithmetic (`reserved_bytes`, `volumes`, `relieve_pressure`, `preflight`) to eliminate integer overflow/wraparound and spoofed pressure.
- **H6 (`src/transfer.rs`, `src/daemon.rs`, `src/archive.rs`, `src/setup.rs`)**: Added `transfer::probe_and_clear_cloud_block` checking `backend.check()` only for `auth` blocks and enforcing a 1-hour cooldown + `backend.capacity()` headroom verification for `quota` blocks.
- **M7 (`src/repro.rs`)**: Made `regenerate(..., execute=false, ...)` strictly read-only (never mutating quarantine or restoring cloud inputs).
- **M8 (`src/paths.rs`, `src/context.rs`, `src/repro.rs`)**: Added `is_excluded` enforcement to `Guard::check_destination` and restricted `check_existing` fallbacks strictly to missing paths (`symlink_metadata(p).is_err()`).
- **M9 (`src/restore.rs`, `src/policy.rs`)**: Restricted agent `release_lease` and `release_reservation` calls with `AND holder = ?2` (preventing cross-actor IDOR).
- **M10 (`src/mcp.rs`)**: Re-validates agent token revocation and scopes on every MCP tool invocation without waiting for session restart.
- **M11 (`src/agent_tools.rs`)**: Canonicalizes existing local paths before storing leases in `ensure_local`.
- **M12 (`src/proposals.rs`, `src/repro.rs`, `src/recovery.rs`)**: Added annotation protections, `first_protected_descendant`, project/descendant mtime checks, and revoked-agent verification in `proposals`; forced `source == "auto"` dirs through `archive::clean_dir`; repaired interrupted cleanup-to-reproducible transitions in `recovery`.
- **M13 (`src/restore.rs`)**: Coordinated in-flight byte budgets across `restore_many` worker threads (`InflightGuard`) and excluded `'failed'`/`'cancelled'`/`'source_changed'` versions in `artifacts_under`.
- **M14 (`src/transfer.rs`, `src/alerts.rs`, `src/db.rs`)**: Ensured `run_bundle` settles every bundle member even on individual settle errors, and made `alerts::raise` atomic inside `BEGIN IMMEDIATE` transactions backed by a partial unique index.
- **M15 & Low (`src/db.rs`, `src/context.rs`)**: Verified `0 <= version <= SCHEMA_VERSION` before switching SQLite to WAL mode or skipping migrations; enforced managed-root containment and non-protected checks in `context::explain_path`.

## 5. Verification Results (Post-Final Edit)

| Suite | Command | Result | Source |
|---|---|---|---|
| Formatting & Lints | `cargo fmt --check && cargo clippy --all-targets -- -D warnings` | Passed (`0` warnings) | Latest workspace check |
| Rust Test Suite | `cargo test` | **160 passed, 0 failed** (2 ignored opt-in `scale` tests; includes `11/11` `security_audit`, `37/37` `scenarios`, `24/24` `phase2`, `14/14` `agents`, `8/8` `policy`, `7/7` `rcd_contract`, `6/6` `migrations`, `5/5` `bundles`, `5/5` `onboard`, `5/5` `process`, `5/5` `rclone_contract`, `4/4` `intelligence`, `4/4` `resilience`, `4/4` `repro_and_context`, `2/2` `crash_matrix`, `15/15` unit) | `cargo test` |
| 14-Scenario E2E & 60s Soak | `python3 scripts/validate_e2e.py 60` | **14/14 passed** in `68.99 s` (`8.59 MB/s` archive+verify, `14 MiB` reclaimed, `0.144 s` / `55.36 MB/s` restore, `18.92 MiB` max RSS, `0:00.14` CPU) | [`bench/raw/e2e-validation-20261215.md`](../bench/raw/e2e-validation-20261215.md) |
| Agent Workflow Demo | `python3 scripts/demo.py --agent scripted` | All checks passed (`11 s`) | `scripts/demo.py` |
| MCP Contract Suite | `python3 scripts/mcp_check.py --tier ./target/debug/tier` | **20/20 passed** | `scripts/mcp_check.py` |

## 6. Remaining Limitations

- **Google Drive verification & OAuth**: Live `tierstore-gdrive:` connectivity (`4.83 TiB` free) and full BLAKE3 read-back verification (`141.1 MiB` artifact) succeeded once OAuth was connected; large multi-GB Drive uploads remain governed by Google Drive's 750 GB/24h upload quota and rclone rate limits. Automated test suites use `LocalBackend` and `tests/fake-rclone` (`tests/rclone_contract.rs`, `tests/rcd_contract.rs`, `tests/resilience.rs`, `scripts/validate_e2e.py`).
- **No transparent filesystem / Finder hydration**: Evicted files leave the local disk until restored via `ensure_local`, `project_preflight(restore=true)`, `retrieve_file`, or `tier restore`/`tier undo`.
- **Single-machine scope & macOS focus**: Cross-machine locking is not supported; Linux compatibility and APFS-free filesystems remain untested; web UI lacks automated browser tests.

## 7. Tierstore v2.0 Upgrade & Verification (2026-12-30)

Major architectural upgrade eliminating `rclone` bottlenecks, blocking status checks, opaque blobs, and manual-only friction:

- **Schema V4 (`src/db.rs`)**: Added `drive_nodes`, `objects.{compression, stored_size, chunks_json}`, `chunks`, `transfers.resume_uri`, `digests`, `memories`, and `search_fts` (SQLite FTS5 `porter unicode61`).
- **Native Rust Google Drive API v3 (`src/backend/gdrive.rs`)**: Built with `ureq` + `rustls` (zero `rclone` subprocesses), 8 MiB resumable uploads handling `ureq`'s `Ok(308 Resume Incomplete)` semantics with `Range` offset recovery, persistent `drive_nodes` ID cache, server-side `PATCH` promotion, `md5Checksum` verification, `staging/`-only `DELETE` guard, `0600` locked silent OAuth refresh, and one-command import via `tier backend use-gdrive --from-rclone <name>`.
- **Smart Zstd + FastCDC (`src/compress.rs`, `src/chunks.rs`)**: Magic-byte + 64 KiB trial ratio check (`<92%` kept) and FastCDC v2020 chunking (`1/4/8 MiB`, default threshold `32 MiB`) with cross-file chunk dedup, wired into `archive.rs`, `restore.rs`, and `recovery.rs` (v1/v2 backward-compatible manifests).
- **Zero-LLM Content Digests & Unified FTS5 Memory (`src/inspect.rs`, `src/memory.rs`)**: Header-only digests for GGUF, Safetensors, CSV/TSV/JSONL/Parquet, Markdown/text, and project manifests (`Cargo.toml`, `package.json`, `pyproject.toml`, `README.md`); FTS5 BM25 `remember`/`recall`/`forget`/`inspect_artifact` (44 MCP tools total), `<root>/.tierstore/MEMORY.md`, and MCP Resources (`tierstore://workspace`, `tierstore://memory`, `tierstore://projects`).
- **Non-blocking status & rcd leak fix (`src/status.rs`, `src/daemon.rs`, `src/engine.rs`)**: `tier status` reads cached SQLite quota state only; background daemon refreshes every 300 s; legacy `rclone` disables `rcd` outside `daemon`/`test`.
- **Autonomous 3-zone presets & `PreToolUse` auto-hydration (`src/policy.rs`, `src/integrations.rs`, `src/onboard.rs`)**: Added `tier auto on [balanced|aggressive|conservative]`, `off`, `status`, acute pressure relief (`avail < min_free / 2` triggers `purge_due` past grace + idle reproducibles ≥ 1 d), and Claude Code `PreToolUse` transparent auto-hydration hook.
- **Verification**:
  - `cargo fmt && cargo clippy --all-targets -- -D warnings`: **0 warnings**.
  - `cargo test`: **165 passed, 0 failed** (3 ignored: 2 opt-in `scale` tests + 1 live `live_gdrive_v2_benchmark`), including new `tests/gdrive_native.rs` (`1/1`, caught & fixed real `ureq` HTTP `308` bug) and `tests/memory_and_hooks.rs` (`3/3`, covering digests, FTS5 BM25, MCP resources, `PreToolUse` auto-hydration, Zstd ratio, FastCDC cross-file dedup, and `tier auto` presets).
  - Live OAuth probe (`live_gdrive_v2_benchmark`): `GDriveAuth::import_from_rclone_conf` succeeded in `17.2 ms` (`0600`) and native TLS call to `oauth2.googleapis.com/token` returned `HTTP 400 invalid_grant` (`Token has been expired or revoked`, properly classified as `ErrKind::Auth` in `0.38 s` with zero leaked secrets). Re-run `cargo test --test gdrive_native live_gdrive_v2_benchmark -- --ignored --nocapture` after re-authorizing Google Drive OAuth to record live upload/restore timings.

## 8. Tierstore v2.5 Live Production Optimizations & Hybrid Memory (2026-12-30)

Live diagnostics on the user's Mac after activating `gdrive:tierstore` + `tier auto on balanced` (34.2 GiB quarantined across 95 items, 107 uploads queued) surfaced four concrete real-world issues, all fixed and verified:

1. **Instant `tier status` (`src/archive.rs`, `src/status.rs`, `src/policy.rs`)**: Replaced recursive `fsutil::dir_usage` walks over quarantined `cleanups` in `status_json` with `quarantine_summary_fast`, made `managed_budget` query SQLite `files` first, and fixed `pending_purge_bytes(e, Some(dev))` to include quarantined `cleanups` on that volume via single `lstat` calls.
2. **Daemon reload `rclone rcd` leak fix (`src/daemon.rs`)**: Dropped the startup `Arc<Engine>` before entering the scheduler loop so switching backends cleanly drops any legacy `RcdBackend` child process.
3. **Bounded-memory streaming FastCDC + inline MD5 (`src/chunks.rs`, `src/archive.rs`)**: Rewrote `split_and_upload` into `workers`-sized windows (`≤ 32 MiB` peak RAM even on multi-GB `.npy` arrays), added monotonic cumulative progress reporting (fixing `read_b3` progress jitter via `noop_ctl`), and skipped redundant staging `stat` calls when `put_file_resumable` returns a verified server `md5Checksum` (`14.78 s → 12.05 s` on live Google Drive).
4. **Zero-LLM NumPy `.npy`/`.npz` digests, Schema V5 Hybrid RRF Memory & Lifecycle Hooks (`src/inspect.rs`, `src/db.rs`, `src/memory.rs`, `src/integrations.rs`, `src/onboard.rs`)**: Added `.npy`/`.npz` header digests, V5 `memory_links` + `superseded_by` + `search_trigram` FTS5 table, Reciprocal Rank Fusion (`k=60`) across BM25 (`porter unicode61` + concept aliases) and trigram subword matching with pin/workspace/recency boosts, plus `PostToolUse` (auto-digest on write/edit) and `PreCompact` (workspace + pinned memory continuity).
5. **Verification**: `cargo fmt && cargo clippy --all-targets -- -D warnings` (**0 warnings**); `cargo test` (**167 passed, 0 failed**, 3 ignored); live Google Drive API v3 benchmark **PASSED** (`2.0 MiB` JSONL compressed `2,097,107 B → 281 B`, verified `provider_md5_zstd`, `12.05 s` both files, `1.8–3.0 s` restore, zero `rclone` processes).
