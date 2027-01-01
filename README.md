# Tierstore

Storage management for a small-SSD Mac, built to be driven by coding agents. Tell Claude Code, Codex or
Antigravity to "use Tierstore", and the agent can see what uses the disk, archive cold files directly to
Google Drive API v3 (native Rust, zero `rclone` overhead — plus optional `rclone` or local disk backends),
smart-compress compressible blobs with Zstd, deduplicate large files with FastCDC content-defined chunks,
index models/datasets/docs with zero-LLM content digests and unified SQLite FTS5 BM25 memory, free local
space only once a verified copy exists, and transparently hydrate files back the moment they are needed.
You stay in charge: every agent has its own scoped token, anything outside your auto-approve rules waits
for you, `tier pause` stops all automation, and any eviction can be undone with one command.

It is **not a backup tool**. An evicted file has exactly one copy: the remote one. See
[docs/LIMITATIONS.md](docs/LIMITATIONS.md).

## What an agent does with it

```text
storage_status          → managed folder 76 MiB used of a 48 MiB budget; Drive 5.29 TB free
cold_candidates         → installer.dmg (12 MiB, idle 120 d), datasets/d00…d07 (8 MiB each, idle 120 d)
propose_action          → archive_evict 4 files: 36 MiB reclaimed, risk note, rule "cold-files" auto-approved
                          (daemon: upload → verify → move to quarantine; 24 h grace; the person may reclaim early)
…later, another session
ensure_local [d00]      → restored from the cloud, BLAKE3-verified, leased for this session → agent reads it
undo_eviction installer → back at its original path, byte-identical
```

The agent never deletes anything. A proposal that no rule covers goes to the approval queue (CLI,
menu bar, web dashboard, with a macOS notification). Even an approved eviction only moves files into
quarantine with at least 24 h grace, and the remote copy is verified again before the local copy is purged.

## 3-minute demo (synthetic data, local backend)

```bash
source ./env.sh && cargo build
python3 scripts/demo.py --agent scripted   # the agent's MCP calls replayed; no agent needed (~1 min)
python3 scripts/demo.py --agent claude     # a real Claude Code session with only the instruction block
python3 scripts/demo.py --agent codex      # a real Codex session
```

It builds a throwaway folder in `$TMPDIR` (8 cold datasets, an old installer, a project), sets a 48 MiB
budget and one auto-approve rule ("archive+evict files idle ≥ 30 days, ≤ 1 GiB per proposal"), starts
a daemon on a local-directory "cloud", and then checks, with no help from the script:

1. the agent sees the folder over budget,
2. it proposes an action, and the rule auto-approves it,
3. the files it chose are archived, verified and moved to quarantine, then (you) `tier reclaim --yes`,
4. a later session calls `ensure_local` before reading one of them and reports the right hash,
5. a third session undoes one eviction, byte-identical, and nothing was ever purged by the agent.

Results, journal and agent transcripts go to `bench/demo/<time>-<agent>/` (gitignored locally).
`--keep` leaves the state behind for poking at with `TIERSTORE_HOME=… tier status`.

## Safety, in one screen

- **Local bytes leave the Mac only after verification or safe reproducibility.** Cloud eviction removes local bytes only by purge from quarantine after the grace period and a fresh remote verification. Regenerable directories and registered reproducible outputs (`tier repro`) stay in quarantine for `quarantine_hours` and can be restored instantly (`ensure_local` also auto-restores quarantined reproducibles and recreates emptied archived directories at their exact original paths) or regenerated from recorded non-shell recipes (with cloud input restoration). Crash-tested at 29 failpoints (`cargo test --test crash_matrix`).
- **Project-organized cross-tier catalog.** Each managed root maintains an atomic `<root>/.tierstore/catalog.json` (`0600`, skipped inside un-ignored git worktrees) alongside `project_context` (`projects_index`, `relative_path`, `restore_hint`) so coding agents immediately find offloaded datasets, models, and cleanable build directories per project.
- Only folders you add as roots are touched. System folders, `~/Library`, Photos/Mail libraries,
  keychains, credentials, `.env*`, git-tracked files, open, pinned or leased files (including descendants of cleaned directories), `local_only`/`critical`/`authoritative` annotated paths, and excluded paths are protected.
- Auth and quota circuit breakers pause retry storms immediately on OAuth expiry or quota exhaustion and surface deduplicated alerts in `tier status`, the dashboard, MCP tools, and the optional Claude Code `SessionStart` hook.
- Agents: tokens with scopes `read reserve lease propose archive evict restore annotate regenerate`; defaults are
  `read reserve lease propose restore annotate` (re-validated per call; agents cannot downgrade sensitivity/critical importance). Details: [docs/MCP.md](docs/MCP.md), [docs/SECURITY.md](docs/SECURITY.md),
  state machine, multi-factor scoring and invariants: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md),
  and [docs/AUDIT-AND-VALIDATION.md](docs/AUDIT-AND-VALIDATION.md).

## Install

Requires a recent stable Rust (developed with 1.99) and macOS (Apple Silicon or Intel). Linux builds but is untested.

```bash
scripts/install.sh        # release build → ~/.local/bin/tier (PREFIX=… to change), checks `tier --version`
tier setup                # checklist: PATH, rclone + remotes, backend reachability, roots, service, agents
```

Re-run `scripts/install.sh` to update; an installed service is re-pointed and restarted.

## Connect your agents

```bash
tier integrate claude-code          # dry run: shows the exact diff to ~/.claude.json and the skill file
tier integrate claude-code --apply  # backup, write, issue this client's own token
tier integrate claude-code --apply --hook  # also installs SessionStart, PreToolUse, PostToolUse & PreCompact hooks
tier integrate codex --apply        # $CODEX_HOME/config.toml + a section in $CODEX_HOME/AGENTS.md
tier integrate antigravity --apply  # ~/.gemini/config/mcp_config.json + ~/.gemini/AGENTS.md
tier integrate generic --json       # standard mcpServers snippet + token for Neon or any MCP client
tier doctor                         # per client: config present, MCP handshake, tools listed, token valid
tier integrate codex --remove       # restores your config exactly and revokes the token
```

Each client gets an MCP entry with its own token and a short instruction block
([docs/AGENTS.md](docs/AGENTS.md)): call `storage_status` at the start, `ensure_local` before reading,
`reserve_storage` before big downloads or builds, `propose_action` to free space, and never `rm`/`mv`
managed files. Config locations follow each client's official docs (checked 2026-12-11).

## Budgets, rules and automation

```bash
tier policy set budgets.min_free_bytes 30GiB          # keep ≥ 30 GB free on the volume (target band above it)
tier policy set budgets.cloud_budget_bytes 2TiB       # Drive: never use more than this
tier policy set budgets.cloud_min_free_bytes 100GiB   # …and leave this much free in the account
tier cold                                             # coldest files: size × idle time
tier approvals / tier approve <id> / tier reject <id> # the queue (also in the app and dashboard)
tier pause / tier resume                              # stop every automatic action and transfer
tier undo <path|artifact>                             # put an evicted file back
tier journal --actor agent:claude-code                # what one agent did
```

Approval rules live in `approvals.rules` (action, globs, categories, minimum idle days, max files/bytes,
which agents). Automation (`automation.enabled`, `automation.pressure_eviction`) is off by default.
Background uploads can wait for AC power (`transfers.only_on_ac`) or user idle
(`transfers.only_when_idle_secs`).

## Using it yourself

```bash
tier setup --root ~/Downloads --remote tierstore-gdrive:tierstore   # only folders you add are ever scanned
tier scan && tier plan                     # read-only, then a dry run with reasons
tier archive ~/Downloads/big.iso --wait    # upload + verify; the local file stays (no space freed)
tier evict ~/Downloads/big.iso --yes       # move to local quarantine (still on disk; 24 h grace)
tier status                                # uploaded / in quarantine (purgeable date) / reclaimed, separately
tier reclaim                               # review quarantined items; `--yes` frees them now
tier where ~/Downloads/big.iso             # on disk, in quarantine, or cloud only, and what to do next
tier restore ~/Downloads/big.iso           # verify BLAKE3, place without clobbering (`--keep-both` on conflict)
```

Every destructive command is a dry run without `--yes`. Space is reported in three separate figures:
**uploaded** (still on disk), **quarantined** (still on disk until purged), **reclaimed** (deleted, an
estimate: APFS snapshots and clones can keep blocks allocated; `tier reclaim` prints the measured change).

## Autonomous 3-zone mode & agent memory

```bash
tier auto on balanced        # enables pressure relief, auto-clean reproducibles, safe auto-approval rules
tier auto on conservative    # longer grace (72 h) and copy-only cold archival
tier auto on aggressive      # shorter grace (6 h) and faster idle offload
tier auto status             # inspect active mode and auto-approval rules
tier auto off                # disable automation

tier inspect path/to/model.gguf                     # zero-LLM digest (GGUF/Safetensors/CSV/JSONL/Parquet/MD/project)
tier remember --kind decision "Quantization" "Use Q4_K_M checkpoint after eval passes" --tag ml
tier recall "Q4_K_M"                                # unified SQLite FTS5 BM25 search across memories/digests/artifacts
tier forget <memory-id>
```

## Google Drive (native Rust API v3 — zero rclone required)

Switch directly to the native `ureq` + `rustls` Google Drive API v3 backend (supports 8 MiB resumable
uploads with `308 Resume Incomplete` recovery, persistent SQLite `drive_nodes` folder/file ID caching,
server-side `PATCH` promotion, `md5Checksum` verification, and locked silent OAuth refresh):

```bash
# Option A: import existing OAuth credentials from rclone into gdrive_auth.json (0600)
tier backend use-gdrive --from-rclone tierstore-gdrive --folder tierstore

# Option B: interactive loopback OAuth2 login (drive.file scope, no rclone needed)
tier auth gdrive --client-id <ID> --client-secret <SECRET> --folder tierstore
```

Legacy `rclone` remotes (`tier backend set-rclone <remote>:<folder>`) remain supported as an optional fallback.
`tier backend gdrive-setup` prints the step-by-step Google OAuth Desktop app setup instructions.

Drive verifies uploads by its server-computed MD5. Smart Zstd compression skips already-compressed formats
via magic bytes and a 64 KiB trial ratio check, and files ≥ 32 MiB use FastCDC content-defined chunking
(`1 MiB` min / `4 MiB` avg / `8 MiB` max) for cross-file chunk deduplication.

## Background service, dashboard and menu bar

```bash
tier service install     # launchd agent → ~/.local/bin/tier (never a build dir)
tier ui                  # prints http://127.0.0.1:47821/#token=…  (`--start` if no service; `--open`)
scripts/build-app.sh --install    # Tierstore.app (SwiftUI menu bar) into ~/Applications
```

The daemon watches roots (FSEvents), drains the transfer queue, re-queues uploads left by exited
processes, and every 30 s purges expired quarantine and applies policy. The dashboard has the approval
queue, agent tokens, a pause toggle, space figures and a reclaim panel that asks before **Free space
now**. The menu bar shows free disk, pending approvals and the pause state, with **Review approvals…**.

## Uninstall

```bash
tier service uninstall
tier status          # check nothing is 'quarantined' you still want; `tier restore` what you need
rm ~/.local/bin/tier
rm -rf ~/Library/Application\ Support/tierstore   # local index only
```

Archives stay in the remote folder as content-addressed objects with a JSON manifest per file.
Restore them later with a fresh install and `tier recover --rebuild`. Or read them by hand:
`manifests/<id>.json` names each file's original path and its `objects/<xx>/<blake3>` key.
Quarantined files are kept in `<root>/.tierstore/quarantine/` until purged. Restore them before
uninstalling.
(note to self ,still under beta, im using it end-end and facing no problem, human-needed for audit before deletion.)
## Docs

[MCP tools](docs/MCP.md) · [Agent instructions](docs/AGENTS.md) · [Architecture](docs/ARCHITECTURE.md) ·
[Audit & Validation](docs/AUDIT-AND-VALIDATION.md) · [Security](docs/SECURITY.md) ·
[Limitations](docs/LIMITATIONS.md) · [Benchmarks](docs/BENCHMARKS.md) ·
[Testing](docs/TESTING.md) · [Recovery](docs/RECOVERY.md) · [Walkthrough](docs/WALKTHROUGH.md) ·
[Renaming](docs/RENAME.md) · [Decisions](docs/DECISIONS.md) · [Research](docs/RESEARCH.md)
