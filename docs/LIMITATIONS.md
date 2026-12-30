# Known limitations

- **Not a backup.** After eviction the remote holds the only copy. Provider-side deletion, account
  loss, a revoked OAuth client or a lost `crypt` password loses that data. Keep real backups
  (Time Machine or similar) of anything you cannot lose; Tierstore only moves bytes.
- **Google Drive: validated on synthetic files only**, up to 48 MiB per file on Drive and 1 GiB per file
  on the local backend (`tests/scale.rs`). Real-Drive runs: the 2026-12-08 pilot (10/10), the
  2026-12-11 performance A/B, and the 2026-12-11 failure cases in `scripts/drive_failures.py`
  (expired token, quota/budget refusal, network cut mid-upload and mid-download: all 5 pass). Not exercised:
  multi-GB files on Drive, the 750 GB/day upload quota, Drive returning 403 for a full account
  (covered only by contract tests against a fake rclone), long outages, shared drives.
- **Drive is slow per file.** Even with one persistent `rclone rcd` and small-file bundles, a file costs
  roughly 2–9 s of Drive metadata round trips (BENCHMARKS, 2026-12-11). Thousands of small files take hours
  on the first archive. Upload bandwidth here was 0.5–1 MB/s.
- **Auth and quota failures trip a circuit breaker and raise deduplicated alerts.** When `rclone` reports expired/revoked OAuth (`ErrKind::Auth`) or quota exhaustion (`ErrKind::Quota`), `transfer.rs` pauses queued uploads (`cloud_blocked` in SQLite), preserves transfer `attempts`, and raises a deduplicated critical alert in `alerts` (surfaced in `tier status`, the web dashboard, MCP `storage_status`, and the `SessionStart` hook, with rate-limited macOS notifications). Auth blocks clear automatically once `backend.check()` succeeds (e.g., after `rclone config reconnect`); quota blocks enforce a 1-hour cooldown before auto-probing and require `backend.capacity()` to confirm headroom above `budgets.cloud_min_free_bytes`. Local operations continue uninterrupted offline.
- **Google Drive connectivity & OAuth.** Google Drive uploads and full BLAKE3 read-back verification (`4.83 TiB` free via `rclone`) were verified on the target remote (`tierstore-gdrive:`). If the user's Google OAuth grant expires (`invalid_grant`), the circuit breaker pauses retries and raises a `cloud_auth` alert until `rclone config reconnect <remote>:` is run. Automated unit/contract suites use `LocalBackend` and `tests/fake-rclone` (`tests/rclone_contract.rs`, `tests/rcd_contract.rs`, `tests/resilience.rs`, `scripts/validate_e2e.py`).
- **Folder-ID pinning (Drive)** is resolved once per process. If the configured folder is trashed
  and re-created while a daemon runs, that daemon keeps addressing the old folder until it restarts
  (`tier service restart`). A duplicate folder name falls back to path addressing.
- **Readiness.** `tier setup --offline` and the UI's default view report `ready_unverified`. Only a
  live check (`tier doctor`, `tier setup`, or "Check connection") can report `ready_verified`.
- **Reclaimed bytes are an estimate.** They are the blocks the purged files held. APFS local
  snapshots, clones and hard links elsewhere can keep blocks allocated. `tier reclaim` prints the
  measured free-space change, which other activity also affects.
- **Stale-build detection uses `tier --version`** (crate version + git commit, `-dirty` for uncommitted
  changes). Two builds of the same dirty tree report the same version. `scripts/install.sh` always
  restarts an installed service, so this only matters if you copy binaries by hand.
- **`tier integrate` edits agent config files directly** (`~/.claude.json`, `$CODEX_HOME/config.toml`,
  `~/.gemini/config/mcp_config.json`) after a backup, and refuses if the file changed since it was read.
  A client that rewrites its config *while running* (Claude Code rewrites `~/.claude.json` often) can
  still overwrite the change or be overwritten in the instant between that check and the rename. Apply
  with the client closed, then run `tier integrate <client> --check`.
- **Antigravity** is integrated from its official docs (antigravity.google/docs/mcp, /docs/rules):
  `~/.gemini/config/mcp_config.json` and `~/.gemini/AGENTS.md`. `tier doctor` launches the configured
  command and does a real MCP handshake, but no Antigravity agent session has been driven end to end,
  and the docs do not say whether a config change needs an Antigravity restart (assume it does).
- **Managed roots are local authorisation.** They are kept in `state.db` and `roots.json` in the data
  directory and are never restored from cloud data. On a new machine, re-add them before restoring.
- **Menu-bar app** is a thin SwiftUI front end over the CLI (built with Command Line Tools, ad-hoc
  signed, not notarised). It has a headless `--selftest`, but its menus have not been tested by UI
  automation. macOS may ask to confirm opening it the first time.
- **MCP clients verified:** Claude Code (`claude -p`, 2026-12-11) and Codex CLI 0.173.0 ran the full
  demo through MCP. Codex asks a person before tools that are not annotated read-only or explicitly
  non-destructive; Tierstore annotates every tool, and only `evict_file` is destructive.
- **Agent permissions are not a sandbox.** Scopes, proposals and approvals govern what an agent can do
  *through Tierstore*. An agent with a shell runs as you: it can `rm` files, read the UI token in the data
  directory and call the local API, or edit the config. `tier approve`, `policy set` and the other
  person-only commands refuse to run inside a Claude Code or Codex shell, but that is a guard against a
  well-meaning agent, not a boundary against a hostile one. Use the client's own permission rules (e.g.
  deny `Bash(tier approve:*)`) if you need more.
- **No transparent Finder / File Provider hydration.** Evicted files are gone from Finder (macOS File Provider requires a signed/notarized Apple Developer extension, and `mount_nfs` requires `sudo`). When the Claude Code `PreToolUse` hook is enabled (`tier integrate claude-code --apply --hook`), agent tool calls targeting quarantined/evicted managed paths hydrate transparently before execution; otherwise agents call `ensure_local` and people use `tier restore`/`tier undo`.
- **Resumable uploads require `GDriveBackend`.** The native Google Drive API v3 backend supports 8 MiB resumable chunks with `308 Resume Incomplete` offset continuation persisted in `transfers.resume_uri`. Legacy `rclone` transfers restart from byte zero on interruption.
- **Files only.** Directories are archived as their files, and a restore recreates parent dirs but not their
  metadata. Extended attributes, ACLs, resource forks and Finder tags are **not** preserved. Mode
  and mtime are.
- **One writer per artifact path.** Restores are single-flight per content id via file locks on one machine.
  There is no multi-machine coordination.
- **iCloud Drive / Dropbox folders** are not handled specially. Don't add them as roots, because evicting a
  synced file also deletes it from that service.
- **Idle time is approximate.** The cold score uses the latest of mtime, the last restore and atime where
  the volume records it (APFS updates atime lazily, and our own hashing reads are ignored). A file read
  daily but never written can still look idle: pin it, or lease it while in use.
- **Unknown file types are not cold candidates.** The classifier marks files it does not recognise as
  `review`, and only `archive`-class files (plus auto-detected regenerable dirs and registered reproducibles)
  appear in `cold_candidates` (`scoring::rank_candidates`). An agent can still propose or annotate them
  explicitly; `local_only`/`critical`/`authoritative` annotations are protected and cannot be downgraded by agents.
- **Regenerable caches outside managed roots are suggestions only; inside roots they use quarantine + explicit opt-in.**
  `space_report` lists Xcode DerivedData, npm/pip/uv/Hugging Face/Docker and AI coding agent caches (Claude/Codex/Antigravity) outside managed roots with their own cleanup commands and never deletes them. Inside managed roots, regenerable dirs (`target/`, `node_modules/`, `.venv*`, `.cargo-home/`) and registered `reproducibles` move safely to `.tierstore/quarantine/` with grace periods; automatic cleaning requires `automation.auto_clean_reproducible = true` (off by default) and MCP recipe execution requires `mcp.allow_regenerate = true` plus the `regenerate` scope and strict build-tool allowlists.
- **Idle/AC upload gating** reads `pmset` and `ioreg`. If either cannot be read, uploads are not deferred.
- **`lsof` "open by another process" check** is best effort. Files opened after the check aren't
  seen. The final rename into quarantine is still atomic, and the file is restorable during the grace period.
- **Linux** is untested. It uses `renameat2(RENAME_NOREPLACE)`, and APFS-clone dedupe is macOS-only.
- **Sandboxed shells** may block FSEvents. The daemon then still works through periodic reconcile scans.
- **UI** has been checked in a browser against a scratch data dir: checklist, space figures, reclaim
  review → purge, and the backend panel. Its API routes are tested from the CLI and over HTTP. There are no
  automated browser tests.
- **Residual races** (from the 2026-12-11 security review, accepted): purge and dedupe re-check identity
  immediately before unlinking by path; restore checks the destination before its no-clobber placement;
  eviction re-checks the moved inode right after the rename. A process that swaps a file in the
  microseconds between a check and the syscall is not prevented, because macOS has no unlink-by-inode.
  The paths involved are Tierstore's own quarantine directory and the file being restored.
