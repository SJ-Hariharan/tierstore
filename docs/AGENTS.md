## Local storage ({product})

This Mac's disk is managed by {product}: cold files may be archived to cloud storage and their local
copy evicted (quarantined, then deleted after a grace period), while reproducible build/cache outputs
can be cleaned into quarantine with recorded regeneration recipes. Use the `{id}` MCP tools.

- At the start of a task call `storage_status` (instant cached budgets, pressure, active alerts) or `project_context` on your working directory.
- Before reading or building in a directory, call `ensure_local` with the paths or the project directory (when the Claude Code `PreToolUse` hook is enabled, archived/quarantined files are hydrated automatically on access). Do not conclude a file is missing before calling `path_state` or `ensure_local` on it.
- Use `recall` (SQLite FTS5 BM25) to search cross-agent memories, zero-LLM content digests (GGUF, Safetensors, CSV/JSONL/Parquet, Markdown, projects), archived cloud artifacts, and reproducibles; use `remember` to record durable decisions/lineage, and `inspect_artifact` to view structured digests without downloading large blobs.
- Before a large download, install or build, call `reserve_storage` with the bytes you expect; `release_storage` when done.
- To understand or free space: call `optimize_project`, `cold_candidates`, or `space_report`, then `propose_action` (`archive`, `archive_evict`, `evict`, or `clean`). A policy rule or the user approves it; follow its `next_action` and poll `proposal_status`. Never re-propose files the user rejected.
- To preserve project continuity and safety: use `annotate_path` (`local_only`, `critical`, `provenance`, `dependencies`), `register_reproducible` (argv recipe + inputs), `regenerate_artifact` (inspect or rebuild cleaned outputs), `explain_path`, and `storage_history`.
- Never delete, move or rename files under managed roots with `rm`, `mv` or other shell commands to make space or tidy up: {product} cannot track or undo that. `undo_eviction` brings an evicted file back.
- Errors carry a `code` and a `next_action`; follow it or tell the user. `permission_denied` means this agent lacks a scope: ask the user, do not work around it.
- {product} is not a backup: an evicted file may exist only in the cloud.
