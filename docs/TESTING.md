# Testing

```bash
source ./env.sh
cargo test                       # everything (see sandbox note)
cargo test --test scenarios      # the required scenarios, local backend + fault injection
cargo test --test rclone_contract
cargo test --test process        # real `tier` processes: SIGKILL, daemon, MCP over stdio
cargo test --test props          # property tests
cargo test --test phase2         # reclaim accounting, restore conflicts/space/reuse, agents, setup, service
cargo test --test crash_matrix   # kill a real `tier` at each of 29 failpoints (54 cases), recover, check the invariant
cargo test --test migrations     # every schema version upgrades to current with data intact
cargo test --test bundles        # small-file packs: per-member restore, eviction, recovery
cargo test --test policy         # budgets, cold score, quarantine-only automation, pause
cargo test --test agents         # tokens/scopes, proposals + approval rules, ensure_local, undo, annotations
cargo test --test onboard        # tier integrate/doctor for claude-code, codex, antigravity in a temp HOME
cargo test --test rcd_contract   # persistent rclone rcd backend against a fake rcd
cargo test --release --test scale -- --ignored --nocapture --test-threads 1   # 1 GiB file, 10k small files
```

Real-world scripts (synthetic files only; Drive runs use `tierstore-gdrive:tierstore-test/…`):

```bash
python3 scripts/demo.py --agent scripted|claude|codex   # the agent demo; results in bench/demo/
python3 scripts/drive_perf.py                          # interleaved Drive A/B → bench/raw/drive-perf-*.jsonl
python3 scripts/drive_failures.py --bin <tier>         # expired token, quota, network cut → bench/raw/drive-failures-*
```

Run process, crash_matrix, phase2 and the scripts outside a sandboxed shell (they need FSEvents, real
signals and, for Drive, the network). `scripts/drive_failures.py` cuts the network with a local CONNECT
proxy it kills mid-transfer; the expired-token case uses a throwaway rclone config with a fake token,
never your real one.

Every test runs in its own temp dir (`tests/common`) with a temp data dir, root and remote.
Nothing touches real user folders or the network. Faults are injected through the local
backend: interrupted, corrupt or slow transfers, full quota and offline. Fault injection is
honoured only when `TIERSTORE_ALLOW_FAULTS=1` or when set from test code.

**Sandbox note.** `process::daemon_watch_upload_ui_and_shutdown` needs FSEvents, which some
sandboxed shells block. It passes in a normal terminal.

## Required scenarios → tests

| # | Scenario | Test |
|---|---|---|
| 1 | Scan and classify existing files | `scenarios::s01_scan_and_classify` |
| 2 | Archive, verify, restore with identical content | `s02_archive_verify_evict_restore_roundtrip`, `s02b_quarantine_then_restore_locally` |
| 3 | Duplicates avoid re-upload | `s03_dedup_avoids_reupload` |
| 4 | Interrupted upload preserves original | `s04_interrupted_upload_preserves_original`, `s04b_corrupt_upload_detected` |
| 5 | Interrupted download exposes no partial file | `s05_interrupted_download_no_partial` |
| 6 | Process killed mid-transfer | `process::s06_sigkill_mid_upload_then_recover` (real SIGKILL) |
| 7 | Modified during upload is not evicted | `s07_modified_during_upload_not_evicted`, `s07b_modified_after_archive_evict_refused` |
| 8 | Protected files refused | `s08_protected_files`, `audit_clean_refuses_protected_descendant` |
| 9 | Symlinks cannot escape roots | `s09_symlinks_cannot_escape` |
| 10 | Cloud full → no local loss | `s10_cloud_full_no_data_loss`, `rclone_contract::rclone_quota_error_classified` |
| 11 | Concurrent agents, same file | `s11_concurrent_restore_single_flight` |
| 12 | New files enter the pipeline | `s12_new_files_enter_pipeline`, `process::daemon_watch_upload_ui_and_shutdown` (FSEvents) |
| 13 | Automatic archival needs permission | `s13_auto_archival_requires_opt_in` |
| 14 | Pins and leases respected | `s14_pins_and_leases`, `pressure_eviction_respects_pins` |
| 15 | Restore never silently overwrites | `s15_restore_conflict`, `props::rename_noclobber_never_clobbers` |
| 16 | Unpublished Git work survives | `s16_git_work_survives` |
| 17 | Rebuild metadata from cloud manifests | `s17_rebuild_from_manifests` |
| 18 | Logical vs allocated size | `s18_logical_vs_allocated` |
| 19 | Crash recovery | `process::s06_…` (recover after SIGKILL), `audit_recovery_evicting_with_replaced_file` |
| 20 | Malicious filenames | `s20_malicious_filenames`, `props::*` |
| 21 | CLI / MCP / UI agree | `s21_same_state_across_frontends`, `process::mcp_protocol_legacy_and_modern`, daemon UI checks |
| 22 | Network failure is safe and visible | `s22_offline_backend_observable` |
| 23 | Provider down, local ops still work | `s23_unavailable_provider_local_ops_work` |

Additional tests:
- Cleaning regenerable dirs and undoing a clean.
- APFS clone dedupe.
- The plan is a dry run.
- Reservations and transfer pause/resume/cancel.
- Audit regressions: remote re-verify before evict, hashing quarantine on restore.
- The rclone backend against `tests/fake-rclone`, a mock of rclone's documented CLI and JSON
  output. These tests check our argv, parsing, MD5 verification and error classification.
  They are **not** a test of real rclone or Google Drive.

`tests/phase2.rs` covers:
- Space accounting: uploaded, quarantined and reclaimed are kept separate; grace is respected.
- Reclaim: explicit ids only; purge keeps the file in quarantine when the cloud copy is missing; purge refuses a tampered
  or symlinked quarantine location; the CLI preview never purges.
- Restore: conflict → `--keep-both`; typed `insufficient_space` before download; reuse of a verified local copy
  (a changed one is not trusted); restore and preflight by project name.
- Agents: MCP error codes and `next_action`; `project_preflight` restore, lease and reservation; path lease
  release only drops the agent's own leases.
- Setup and backend: setup report with `tests/fake-rclone listremotes`; backend selection that refuses
  unknown remotes and silent replacement.
- Service: plist escaping, program-path parsing, never a build dir.
- Integrate: `tier integrate` dry-run and idempotent `--apply`, with fake `claude` / `codex` CLIs and a temp HOME.
- Hook and UI: session hook output; `tier ui --start`.

- Readiness (p17): a requested live check that fails (offline, auth, missing remote) makes
  `ready=false`. The report separates configured, last-known and verified state, and secrets are
  redacted (p17b).
- Interrupted transfers through rclone (p18): fault-injected partial upload and download. The
  original is intact, nothing unverified is promoted, there is no partial file at the final path, and
  a retry succeeds.
- Roots survive database loss (p19). Lease release works with a symlinked path spelling (p20).
- MCP 2026-07-28 results carry `ttlMs` / `cacheScope` (p21). Codex 0.173 (rmcp) rejected the
  handshake without them; that was found by a real `codex exec` run.
- Drive folder-ID pinning (rclone contract), including the real rclone behaviour of a
  directory `--stat` without an ID.

### Real-backend and agent checks (scripts, not `cargo test`)

- `scripts/drive_pilot.py --remote <remote>:tierstore-test/<name>` runs the full cycle against
  real Drive in an isolated `TIERSTORE_HOME`, on synthetic random files only.
- `scripts/mcp_check.py --tier ~/.local/bin/tier` runs the agent flow over MCP stdio in an
  isolated home: archive refused, then enabled; git-safety refusal; human evict; preflight
  restore, lease and reservation; lease blocks evict; no evict/purge tool. `--real` runs read-only
  calls against the real installation.
- `scripts/latency.py` gives per-rclone-call timings versus plain rclone.

## Last run

2026-12-08 (second pass), Apple M1 / macOS 15.5 (Darwin 24.5): 11 unit, 37 scenarios, 24 phase2,
3 process, 5 rclone contract and 5 property tests (85). Real Drive pilot 10/10 (twice: before and
after folder pinning), MCP agent check 20/20 in isolation, and the read-only MCP check against the
installed binary. Fresh `claude -p` and `codex exec` sessions each called a tierstore tool. All passed when run outside the shell sandbox (`process` and
`phase2::p16_ui_start` start real daemons). `cargo clippy --all-targets` is clean.
