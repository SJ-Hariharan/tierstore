# tierstore — architecture and contracts

Working name: `tierstore` (binary: `tier`). Neutral, temporary.

## Shape

One Rust crate (`tierstore`), library + one binary. No async runtime: transfers run on a small
bounded thread pool, SQLite is synchronous, the UI server is `tiny_http`. Rationale: an 8 GB M1
target, idle memory, and fewer moving parts. Everything shares one SQLite database (WAL mode), so
the CLI, MCP server, daemon and UI see the same state without a separate IPC channel.

```
tier (bin)
 ├─ cli         clap commands → engine
 ├─ mcp         stdio JSON-RPC MCP server → engine (narrow, validated)
 ├─ daemon      watcher + scheduler + transfer workers + UI HTTP server (127.0.0.1, token)
 └─ ui/         static HTML/JS embedded in the binary
tierstore (lib)
 ├─ config      TOML config, defaults are non-destructive
 ├─ db          SQLite schema + migrations + typed queries
 ├─ paths       canonicalisation, managed-root checks, symlink/traversal guards, protected rules
 ├─ scan        walker: logical + allocated size, nlink, identity (dev, ino, mtime, ctime)
 ├─ classify    deterministic rules → category + action + reason (no LLM)
 ├─ project     project detection (git/node/rust/python/ml), git safety inspection
 ├─ repro       reproducible outputs registry, non-shell argv recipes, safe quarantine clean & regen
 ├─ scoring     multi-factor decision engine (reproducibility tier, active project, thrash, sensitivity)
 ├─ context     project continuity manifests, annotations/provenance, explain_path, storage_history
 ├─ alerts      deduplicated operational alerts (cloud_auth, cloud_quota, pressure) + macOS notify
 ├─ plan        dry-run optimisation plan
 ├─ hash        single-pass BLAKE3 (content id) + MD5 (Drive-native checksum)
 ├─ compress    smart Zstd compression (magic bytes + 64 KiB trial, keeps <92% ratio)
 ├─ chunks      FastCDC v2020 content-defined chunking (1/4/8 MiB) & cross-file dedup
 ├─ inspect     zero-LLM content digests (GGUF, Safetensors, NumPy npy/npz, CSV/TSV/JSONL/Parquet, MD, projects)
 ├─ memory      hybrid RRF memory (FTS5 BM25 + concept aliases + trigram) + graph links + MEMORY.md
 ├─ backend     Backend trait; GDriveBackend (native Drive API v3); LocalBackend; legacy rclone
 ├─ archive     archive state machine, verification, manifests (v1/v2), eviction, quarantine
 ├─ restore     verified, atomic, no-clobber restore; single-flight across processes
 ├─ transfer    persistent queue, workers, retry/backoff, pause/cancel, bandwidth limit
 ├─ policy      auto rules, budgets, pressure eviction with hysteresis
 ├─ recovery    startup reconciliation; inventory rebuild from remote manifests
 └─ journal     append-only audit log of every mutation
```

## Remote layout (per backend root, e.g. `gdrive:tierstore`)

```
objects/<b3[0..2]>/<b3>          content-addressed file bytes (raw or zstd, whole-file dedup)
chunks/<cid[0..2]>/<cid>         FastCDC content-defined chunks (files ≥ 32 MiB, optional zstd)
staging/<transfer-uuid>          uploads land here, are verified, then moved to objects/ or chunks/
manifests/<artifact-uuid>.json   one per archived artifact version (v1 raw / v2 compression + chunks)
bundles/<bundle-id>.json         bundle manifest: members with offset, length and BLAKE3; the pack
                                 itself is an ordinary objects/<b3> entry, members restored by ranged read
VERSION                          layout version
```

A manifest holds original path, name, project, content id (BLAKE3), MD5, size, mtime, mode,
version, timestamps. `tier recover rebuild` lists `manifests/` and rebuilds the registry, so a lost
or corrupt local database never makes archived data unreachable. Uninstalling leaves the remote
untouched; `objects/` + `manifests/` are readable with plain rclone.

## Artifact state machine

```mermaid
stateDiagram-v2
    [*] --> queued: archive / approved proposal / automation
    queued --> uploading: worker claims transfer
    uploading --> remote_verified: staging put + MD5 or read-back BLAKE3 + promote
    remote_verified --> archived: manifest written
    uploading --> queued: worker died (daemon re-queues every 30 s)
    uploading --> failed: error (retried with backoff up to max_attempts)
    uploading --> source_changed: file changed while hashing/uploading
    archived --> evicting: evict (all checks pass, journaled first)
    evicting --> quarantined: rename into <root>/.tierstore/quarantine/<id>
    evicting --> archived: crash before rename, original still identical
    quarantined --> evicted: purge after grace (remote re-verified first)
    quarantined --> restored: restore / undo (local rename back, verified)
    evicted --> restoring: restore / ensure_local / undo
    restoring --> restored: download → BLAKE3 verify → no-clobber link
    restoring --> evicted: download failed (nothing placed)
    restored --> evicting: evict again (same checks; no re-upload needed)
    archived --> missing_remote: verify finds object gone
    archived --> corrupt_remote: verify finds wrong bytes
```

Local bytes leave the Mac on exactly one edge: `quarantined → evicted` (purge), which only runs after
the grace period and after the remote object has been re-verified. Every other edge either keeps the
local file or puts it back. Small cold files travel as one **bundle** (a pack object with a per-member
offset and BLAKE3 in the manifest); each member keeps its own artifact row, is evicted on its own and is
restored by a ranged read of just its bytes.

Crash safety: 29 failpoints sit at every DB update and rename in archive, bundle, evict, purge and
restore. `tests/crash_matrix.rs` kills a real `tier` process at each one (54 cases), runs recovery, and
checks the invariant: wherever the local bytes are gone, a verified remote copy exists and the
registry restores it byte-identical (`bench/raw/crash-matrix-latest.md`).

Upload: hash (BLAKE3+MD5 in one pass, identity stat before/after must match) → dedup check
(`objects` table has verified content id → skip transfer) → upload to `staging/` → verify
(local backend: read-back BLAKE3; Drive: server-computed MD5 must equal local MD5; size must
match) → server-side move to `objects/` → write manifest → `archived`.
A successful upload response or matching size alone never counts as verified.

Eviction (the only path that removes local bytes) re-checks, immediately before acting:
inside a managed root; not protected; not pinned; no live lease; remote object verified;
path is a regular file, not a symlink (lstat); identity (dev, ino, size, mtime, ctime) equals
the recorded one; full re-hash equals the content id; nlink == 1 (otherwise no space would be
freed); not open by another process (`lsof`, best-effort). Then `rename` into the same-filesystem
quarantine `<root>/.tierstore/quarantine/<artifact-id>`, and the quarantined inode is checked again.
Quarantined files still use disk until the grace period ends (`quarantine_hours`, default 24) and
`purge` unlinks them. Any failed check → skip the file and leave it local.

Restore: download to `<dest dir>/.tierstore-partial-<uuid>` (0600) → verify BLAKE3 → set mode/mtime
→ `link(tmp, dest)` (fails if dest exists: no clobber) → unlink tmp. If dest exists with the same
content → no-op success; different content → `conflict` (caller may choose another destination).
If the file is still in quarantine, restore is a local rename (no download). Concurrent restores
of the same artifact (several agents, several processes) are single-flight via an exclusive
`flock` on `<data>/locks/<content-id>.lock`.

## Safety invariants

1. Nothing outside an explicitly added managed root is scanned, archived, evicted or restored to
   (restore to an alternative destination must also be inside a managed root).
2. Symlinks are never followed during scan or eviction; all paths are canonicalised and checked
   component-wise; `..`, NUL and control characters in agent-supplied paths are rejected.
3. Protected patterns (SSH keys, `.env*`, keychains, credentials, browser profiles, agent auth
   files, password DBs, private keys/certs) cannot be archived, evicted or cleaned by any path.
4. Unknown files default to `keep`/`review`. Nothing is automatic unless `automation.enabled = true`
   (default false), and `tier pause` stops every automatic action and transfer at once.
5. Cloud objects are never deleted automatically (only our own unverified `staging/` uploads).
6. Every mutation is journaled before and after it happens, with the actor (`cli`, `ui`, `daemon`,
   `agent:<name>`, `mcp:<client>`).
7. Subprocesses (`rclone`, `git`, `lsof`, `pmset`, `ioreg`) are executed with argument vectors, never a
   shell; paths are passed after `--` where the tool supports it.
8. Automatic eviction and agent-driven eviction always go through quarantine with a grace period of at
   least `automation.min_grace_hours` (24). Only a person (CLI or app) can shorten it with `reclaim --yes`.
9. Git-tracked files, open files, pinned or leased files, hard-linked files and protected paths are
   never evicted by any path; regenerable caches outside the roots are never touched at all.
10. Agents act only within their token's scopes. Proposals execute as the proposing agent, so
    approval by a person never widens what runs (still quarantine + grace).

## Agent layer

| piece | where | what |
|---|---|---|
| Identity | `src/access.rs` | `tsk_` tokens (BLAKE3 stored; re-validated per MCP call), scopes `read reserve lease propose archive evict restore annotate regenerate`; invalid or revoked token → no scopes |
| Tools | `src/agent_tools.rs`, `src/mcp.rs` | 40 MCP tools, complete annotations; see docs/MCP.md |
| Context & Scoring | `src/scoring.rs`, `src/context.rs`, `src/repro.rs` | multi-factor scoring (`clean` > `evict` > `archive_evict`), reproducible registry + strict non-shell regeneration, `project_context` (`projects_index`), atomic per-root `<root>/.tierstore/catalog.json` (`0600`, skipped in un-ignored git trees), cross-agent journal & annotations |
| Alerts & Circuit Breaker | `src/alerts.rs`, `src/transfer.rs` | deduplicated `cloud_auth` / `cloud_quota` / `pressure` alerts; auth/quota circuit breaker stops retry storms and resolves when healthy |
| Proposals | `src/proposals.rs` | dry run (`archive`, `archive_evict`, `evict`, `clean`) → rule auto-approval (`approvals.rules`) or pending queue (CLI, app, web UI, notification) → executes as the agent |
| ensure_local | `src/agent_tools.rs` | exact-path restore (recreating emptied directories), auto-undo of quarantined reproducibles, verification, and session lease (released on MCP exit) |
| Undo | `tier undo`, `undo_eviction` | puts an evicted or quarantined file back at its original path, verified, never overwriting |
| Onboarding | `src/onboard.rs` | `tier integrate <client>` (`claude-code` + `--hook`, `codex`, `antigravity`, `generic`), `tier doctor` (live handshake) |
| Budgets | `src/policy.rs` | local free-space floor + target band (hysteresis), managed-root cap, Drive budget + reserve from `rclone about`, bounded reservations |

## Database (SQLite, `<data>/state.db`, schema v3)

`roots, files, projects, artifacts, objects, bundles, bundle_members, transfers, leases, reservations, proposals, agents, plans, cleanups, reproducibles, annotations, alerts, journal, kv`.
See `src/db.rs` for the authoritative schema and v1 → v2 → v3 migrations.

## UI HTTP API (daemon, 127.0.0.1 only, `Authorization: Bearer <token>` from `<data>/ui.token`)

Errors: `{error, code, next_action}` with code from the agent error set (conflict and backend_in_use→409, insufficient_space→507, permission_denied→403, else 400).

All JSON. Errors: `{ "error": "message" }` with 4xx/5xx.

| Method & path | Result |
|---|---|
| GET /api/status | `{space:{uploaded_still_local_bytes, quarantine:{items, alloc_bytes, purgeable_now_bytes, next_purgeable_at, grace_hours}, reclaimed_bytes, note}, disk:{total,free,avail}, managed:{roots:[{path}], files, logical_bytes, alloc_bytes}, archive:{artifacts, verified_bytes, evicted_bytes, quarantined_bytes}, cloud:{backend, available, total, used, free, error}, transfers:{active, queued, failed, paused}, daemon:{pid, started_at, automation}, savings:[{day, reclaimed_bytes}]}` |
| GET /api/categories | `[{category, files, logical_bytes, alloc_bytes}]` |
| GET /api/files?q&category&action&limit&offset | `{total, items:[{path, size, alloc_size, mtime, category, action, reason, nlink}]}` |
| GET /api/projects | `[{path, kind, size, last_activity, regenerable_bytes, git:{is_repo, branch, dirty, untracked, unpushed, stashes, worktrees}}]` |
| GET /api/duplicates | `[{content_id, size, wasted_bytes, paths:[..]}]` |
| POST /api/scan | `{files, bytes, duration_ms}` |
| POST /api/plan | plan (below); GET /api/plan/latest same |
| POST /api/plan/{id}/execute `{items:[item_id], exclude:[path]}` | `{queued, cleaned, skipped:[{path, reason}]}` |
| GET /api/transfers?state | `[{id, kind, path, bytes_total, bytes_done, state, attempts, error, next_attempt_at, started_at, updated_at, throughput_bps}]` |
| POST /api/transfers/{id}/{pause,resume,cancel}; POST /api/transfers/{pause_all,resume_all} | `{ok:true}` |
| GET /api/archives?q&project&limit | `[{id, path, name, project, size, version, state, pinned, leased, content_id, created_at}]` |
| POST /api/archives/{id}/{restore,pin,unpin,verify} (`restore` body `{dest?, keep_both?}`) | `{ok, state, path?, error?}` |
| GET /api/policy; PUT /api/policy (partial config JSON) | effective config |
| POST /api/roots `{path}`; DELETE /api/roots `{path}` | `{ok}` |
| GET /api/agents | `{mcp_command, snippets:{claude, codex, generic}, leases:[..], reservations:[..], recent:[journal]}` |
| GET /api/setup?check=1 | `{version, data_dir, ready, next_action, backend, items:[{id, label, ok, detail, action}]}` (check=1 adds a live remote probe) |
| GET /api/remotes | `{rclone, remotes:[name], current, kind}` (names only, never config contents) |
| POST /api/backend `{remote, replace_backend?}` | `{ok, message}`; refuses an unknown remote or replacing a different configured backend without `replace_backend` |
| GET /api/reclaim | `{items:[{id, kind, path, quarantine_path, size, alloc_bytes, quarantined_at, purgeable_at, purgeable_now}], estimated_bytes, local_snapshots, grace_hours, warning}` |
| POST /api/reclaim `{ids:[..], confirm:true}` | `{purged, kept, estimated_freed_bytes, avail_before, avail_after}`; explicit ids and confirm required; each archived file is re-verified remotely before deletion |
| GET /api/journal?limit | `[{id, ts, actor, op, path, detail}]` |
| GET /api/recovery | `{last_run, recovered, conflicts:[..], failed:[..], missing_remote:[..]}` |
| GET /api/alerts | `[{id, kind, severity, message, next_action, detail, created_at, updated_at, resolved_at}]` |
| GET /api/reproducibles | `[{id, path, kind, category, recipe, recipe_argv, workdir, inputs, state, ...}]` |
| GET /api/context?path=… | `project_context` continuity manifest JSON for one project directory |
| GET /api/explain?path=… | `explain_path` classification, multi-factor score breakdown, annotations and history JSON |

Plan: `{id, created_at, summary:{reclaimable_bytes, archive_bytes, clean_bytes, dedup_bytes, transfer_bytes, est_transfer_seconds, cloud_required_bytes, cloud_free_bytes}, items:[{id, action, path, size, alloc_size, category, reason, risk}], excluded:[{path, reason}], risks:[..]}`
