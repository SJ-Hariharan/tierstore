# MCP interface

`tier mcp` is an MCP server on stdio. It speaks the stateless **2026-07-28** revision (`server/discover`,
per-request `_meta` protocol version, `ttlMs`/`cacheScope` hints on list results) and the legacy
`initialize` handshake for **2024-11-05, 2025-03-26, 2025-06-18 and 2025-11-25**. Checked against the
specification changelog at modelcontextprotocol.io on 2026-12-11 (2026-07-28 is the latest revision).
`tests/process.rs` exercises both handshakes over a real stdio process; `tier doctor` and
`tier integrate <client> --check` launch the configured command and do the handshake end to end.
Clients verified by hand: Claude Code 2.1.x and Codex CLI 0.173.0.

## Identity and scopes

Each client gets its own token (`tier agents add <name>`, or `tier integrate <client>` which writes it into
that client's MCP entry as `TIERSTORE_AGENT_TOKEN`). Only the token's BLAKE3 is stored. The journal records
the actor as `agent:<name>`; a session without a token is `mcp:<client name>`.

| scope | allows |
|---|---|
| `read` | status, usage trees, cold candidates, path state, proposals, own journal |
| `reserve` | reserve/release local space |
| `lease` | leases and pins (protect files while in use) |
| `restore` | restore, `ensure_local`, `undo_eviction` (verified, never overwrites) |
| `propose` | `propose_action`; runs only when a rule or a person approves (`archive`, `archive_evict`, `evict`, `clean`) |
| `archive` | queue archival directly (also needs `mcp.allow_archive`) |
| `evict` | `evict_file` directly (also needs `mcp.allow_evict`; still quarantine + grace) |
| `annotate` | attach importance, sensitivity, provenance, dependencies and tags (`annotate_path`), register reproducible build outputs (`register_reproducible`) |
| `regenerate` | execute recorded non-shell regeneration recipes (`regenerate_artifact` with `execute=true`; also needs `mcp.allow_regenerate`) |

Defaults (`mcp.default_scopes`, also used for new tokens): `read, reserve, lease, propose, restore, annotate`.
An unknown or revoked token gets **no** scopes (fail closed; token state is re-validated on every call), and `mcp.require_token = true` refuses tokenless sessions. Every call is checked before any work; a missing scope returns `permission_denied` with the command the user can run to grant it.

## Proposals

`propose_action {action: archive | archive_evict | evict | clean, paths, reason?}` returns a dry run (`files`, `eligible_files`, `bytes_reclaimed`, `bytes_uploaded`, `risk`, per-item `step`/`eligible`/`note`). Ineligible items (protected, git-tracked, pinned/leased including descendants, critical/authoritative/local_only annotated, open, missing inputs, not yet verified in the cloud) are listed with the reason and never run. If an `approvals.rules` entry matches **every** eligible item (action,
globs, categories, minimum idle days, file and byte limits, agent), it is approved at once
(`auto_approved_by`); otherwise it waits in the queue (`tier approvals`, dashboard, menu bar; a macOS
notification is posted) and expires after `approvals.ttl_hours`. Execution re-checks everything and runs
**as the proposing agent**, so evictions always go to quarantine with the automatic grace period
(max of `archive.quarantine_hours` and `automation.min_grace_hours`), whoever approved. Paused
automation (`tier pause`) disables auto-approval.

## Response conventions

- Results are JSON objects in `structuredContent` (and the same JSON as text content). Keys are
  snake_case and stable; new keys may be added, existing ones are not renamed.
- Sizes are bytes (integers), times are Unix seconds.
- Errors: `isError: true` with `{"error": {"code", "message", "next_action"}}`. Codes:
  `invalid_arguments`, `permission_denied`, `not_found`, `outside_roots`, `protected_path`,
  `insufficient_space`, `offline`, `auth`, `quota`, `conflict`, `busy`, `cancelled`, `no_backend`,
  `backend_in_use`, `backend_error`, `remote_missing`, `remote_corrupt`.
- Long operations (`ensure_local`) block up to `wait_seconds` and report `in_progress` items to poll.
- `path_state.state`: `on_disk` · `quarantined_local` · `cloud_only` · `unavailable` · `not_archived` ·
  `not_managed` · `not_found`; each answer has a `next_action`.

## Tools (generated from `tools/list`)

| tool | scope | arguments (`?` optional) | description |
|---|---|---|---|
| `storage_status` | read | — | Disk space of managed volumes, archive totals, transfers, cloud status. `space` separates uploaded-but-still-local, locally quarantined (still on disk, with purge dates) and actually reclaimed bytes. |
| `storage_scan` | read | `root`? | Rescan managed roots (or one managed root) and classify files. Read-only on files. |
| `storage_plan` | read | `limit`? | Build a dry-run optimisation plan (nothing is executed; the user approves plans in the CLI or app). |
| `project_preflight` | read (+restore/lease/reserve per argument) | `lease_minutes`?, `path`, `reserve_bytes`?, `restore`? | Call before working in a project directory: lists archived files there that are not on disk, whether restoring them fits in free space, and optionally restores them (with a lease) and reserves build space. Never evicts or deletes. |
| `find_artifacts` | read | `limit`?, `project`?, `query` | Search archived files by name, path fragment or content id without downloading. Each result has `availability`: on_disk / quarantined_local / cloud_only / unavailable. |
| `artifact_info` | read | `artifact_id`?, `path`? | Details and version history of one archived file (by id or original path). |
| `retrieve_file` | restore | `artifact_id`?, `destination`?, `lease_minutes`?, `path`?, `version`?, `wait_seconds`? | Restore one archived file (verified; never overwrites a different existing file). If the content is already on disk it is reused, not downloaded again. Optional destination inside a managed root, version, and lease (the returned lease_id is released with release_lease). |
| `retrieve_project` | restore | `lease_minutes`?, `path` | Restore every evicted file under a directory or project path (latest versions). |
| `archive_file` | archive | `path` | Queue a file for verified cloud archival. The local copy is kept (agents cannot evict). Requires mcp.allow_archive = true. |
| `archive_project` | archive | `path` | Queue archival of every archivable (classified 'archive') file under a project path; local copies kept. Requires mcp.allow_archive = true. |
| `pin_artifact` | lease | `artifact_id`?, `path`? | Pin an archived file so it is never evicted. |
| `unpin_artifact` | lease | `artifact_id`?, `path`? | Remove a pin. |
| `acquire_lease` | lease | `minutes`?, `path` | Temporarily protect a path from eviction while you use it. |
| `release_lease` | lease | `lease_id`?, `path`? | Release a lease by id, or every lease on a path / under a directory. |
| `reserve_storage` | reserve | `bytes`, `minutes`?, `path`? | Announce that you need local space (bytes) soon; pressure management keeps it free. |
| `release_storage` | reserve | `reservation_id` | Release a storage reservation. |
| `transfer_status` | read | `transfer_id` | Status of one transfer. |
| `list_transfers` | read | `limit`?, `state`? | Active and recent uploads/downloads. |
| `list_archives` | read | `limit`?, `project`? | Recently archived files. |
| `storage_policy_status` | read | — | Budgets, free-space targets, pressure state, reservations. |
| `disk_usage` | read | `depth`?, `limit`?, `path`? | Disk usage tree of a managed directory from the last scan: children sorted by allocated bytes. Without `path`, each managed root. |
| `space_report` | read | — | What is using space: categories, biggest directories and files, archived-but-still-local bytes, quarantine, regenerable build/dependency directories, and caches outside the managed roots (suggestions with their own cleanup commands; tierstore never deletes them). |
| `cold_candidates` | read | `limit`? | Coldest files (size × idle time) under the managed roots: archived files whose local copy could be evicted, then never-archived eligible files. Use with propose_action. |
| `drive_usage` | read | `refresh`? | Cloud usage and quota: provider total/free, bytes tierstore holds, the configured cloud budget and keep-free reserve, and the remaining headroom. |
| `path_state` | read | `paths` | Where each path's bytes are now: on_disk / quarantined_local / cloud_only (including emptied dirs) / unavailable / reproducible_quarantined / reproducible_cleaned / reproducible_present / not_archived / not_managed, plus protection, pins, leases, versions and what to do next. |
| `ensure_local` | restore + lease | `lease_minutes`?, `paths`, `wait_seconds`? | Call before reading files that may be archived or cleaned. Restores any evicted/quarantined file, recreates emptied archived directories at their exact original paths, auto-undoes quarantined reproducibles (or returns the recipe if purged), verifies bytes, and leases them for this session. Blocks up to wait_seconds; call again for any in_progress item. |
| `propose_action` | propose | `action`, `paths`, `reason`? | Propose archive (copy only), archive_evict or evict for files or directories. Returns a dry run (files, bytes reclaimed, bytes uploaded, risk note, ineligible items with reasons). A policy rule may approve it at once; otherwise the user approves it (`tier approvals`). Eviction always waits for a verified cloud copy and keeps a quarantine copy for the grace period. |
| `proposal_status` | read | `proposal_id` | State of one proposal: pending / approved / rejected / executed / failed / expired, with per-file results once executed. |
| `list_proposals` | read | `limit`?, `mine`?, `state`? | Recent proposals (newest first). |
| `undo_eviction` | restore | `artifact_id`?, `path`? | Undo an eviction: put the file back at its original path (from quarantine instantly, or downloaded and verified). Never overwrites a different file. |
| `my_journal` | read | `limit`? | This agent's own audit journal (newest first). |
| `evict_file` | evict | `artifact_id`?, `path`? | Evict one archived file directly (needs the `evict` scope and mcp.allow_evict). The cloud copy is re-verified first; the local copy goes to quarantine for the grace period. Prefer propose_action. |
| `project_context` | read | `path` | Full cross-tier manifest and agent continuity snapshot for a project or root (`projects_index` summary per subproject, local files, quarantined/cloud-only files with `relative_path`, `restore_hint`, provenance/tags, reproducibles, active leases/pins/reservations, recent decisions, optimization preview). |
| `explain_path` | read | `path` | Explain tier location, classification, multi-factor score breakdown, annotations, reproducible recipe and cross-agent history for one managed path. |
| `optimize_project` | read | `limit`?, `path` | Deterministic prioritized storage actions for a project (`clean_reproducible`, `evict_archived`, `archive_evict_cold`), ordered by multi-factor score without LLM calls. |
| `annotate_path` | annotate | `dependencies`?, `importance`?, `path`, `provenance`?, `sensitivity`?, `summary`?, `tags`?, `target_type` | Attach importance, sensitivity, provenance, dependencies and tags to a project, artifact or reproducible entry (agents cannot downgrade `local_only`/`authoritative` sensitivity or `high`/`critical` importance). |
| `register_reproducible` | annotate | `category`?, `inputs`?, `note`?, `path`, `recipe`?, `recipe_argv`, `regen_cost_secs`?, `workdir`? | Record a reproducible output and its non-shell argv recipe; MCP enforces bare allowlisted build tools with strict subcommand/flag allowlists and rejects protected/excluded workdirs. |
| `list_reproducibles` | read | `limit`?, `project`?, `state`? | List registered and auto-detected reproducible entries under managed roots. |
| `regenerate_artifact` | read (`execute=true` requires `regenerate` + `mcp.allow_regenerate`; restoring inputs/quarantine also requires `mcp.allow_restore`) | `execute`?, `id_or_path`, `restore_inputs`?, `timeout_seconds`? | Dry-run (`execute=false`, strictly read-only) plan or safe non-shell regeneration from recorded `recipe_argv`, restoring quarantined outputs or cloud inputs first when permitted. |
| `storage_history` | read | `actor`?, `limit`?, `op`?, `path`? | Filtered cross-agent audit journal of storage decisions and transfers. |
| `remember` | annotate | `content`, `kind`?, `paths`?, `pinned`?, `project`?, `related_ids`?, `supersedes`?, `tags`?, `title` | Store a persistent cross-agent memory (fact, decision, note, lineage, preference) indexed with hybrid FTS5 BM25 + trigram memory and optional graph links. |
| `recall` | read | `entity_type`?, `include_superseded`?, `limit`?, `project`?, `query` | Hybrid RRF search (FTS5 BM25 + concept alias expansion + trigram subword matching) across memories, zero-LLM content digests (GGUF, Safetensors, NumPy npy/npz, CSV/JSONL/Parquet, Markdown, projects), archived cloud artifacts, and reproducible outputs. |
| `forget` | annotate | `id` | Delete a stored episodic memory by id. |
| `inspect_artifact` | read | `path`, `refresh`? | Return (or extract with zero LLM calls) a structured content digest for a model file, dataset, document, or project directory. |

## Resources (`resources/list`, `resources/read`)

Tierstore advertises the MCP `resources` capability (both `server/discover` and `initialize`) and exposes three read-only resources (requiring the `read` scope):

| URI | MIME | Contents |
|---|---|---|
| `tierstore://workspace` | `text/plain` | Compact workspace + memory summary (backend, auto mode, cloud-only/quarantined counts, memories, digests). |
| `tierstore://memory` | `application/json` | Recent and pinned cross-agent memories (up to 50). |
| `tierstore://projects` | `application/json` | Detected projects with sizes, regenerable bytes, and last activity. |

## Claude Code `PreToolUse` auto-hydration hook

`tier integrate claude-code --apply --hook` installs both `SessionStart` (`tier hook session-start`) and `PreToolUse` (`tier hook pre-tool-use`, matching `Read|Edit|Write|MultiEdit|Bash|Glob|Grep`). Non-managed paths return `{}` in `<2 ms`. When a tool targets a managed path that is quarantined or cloud-evicted (and `mcp.allow_restore` is enabled), the hook restores, verifies, and leases it for 60 minutes transparently; for cleaned reproducibles, it injects the rebuild recipe via `additionalContext`.
