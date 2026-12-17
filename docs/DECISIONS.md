# Decisions

| Decision | Why | Rejected |
|---|---|---|
| Rust, sync threads, no async runtime | Small binary, low idle RSS (~3–5 MiB measured) on an 8 GB machine. The work is mostly disk and subprocess I/O. | tokio (complexity for no measured gain) |
| rclone as the cloud transport | It is mature, already handles Drive's OAuth, resumable chunks, rate limits and 40+ providers, and the user keeps their own credentials. | Direct Drive REST client (re-implementing OAuth and resumable uploads, and owning tokens) |
| BLAKE3 content id + MD5 in the same pass | BLAKE3 is fast and secure for identity and dedup. MD5 matches Drive's server-computed checksum, so verification needs no download. | SHA-256 only (slower, and Drive's sha256 isn't guaranteed) |
| Content-addressed objects + per-file JSON manifests | Gives free dedup, and the remote is self-describing (DB can be rebuilt). | Mirroring the folder tree (renames re-upload, no dedup) |
| Staging → verify → server-side move | An unverified object never appears under `objects/`. | Upload straight to the final key |
| Quarantine (same-volume rename) before purge | Eviction is undoable for `quarantine_hours`. The rename is atomic and needs no extra space. | Immediate unlink |
| SQLite (WAL) registry, single process writer | Crash-safe and transactional, and the whole state is inspectable with standard tools. | sled / flat JSON |
| Rule-based classifier | Deterministic, explainable and offline. No LLM. | ML/LLM classification |
| MCP without destructive tools | Agents may be prompt-injected. Freeing space stays a human decision (CLI/UI with `--yes`). | Exposing evict behind a flag |
| UI as static files served by the daemon | No Electron and no build step. A browser is already installed. | Tauri/Electron app |
| Evolve existing Rust hybrid CLI/daemon/MCP engine instead of rewrite | Core upload/verify/evict/restore/crash-recovery/bundles/rcd/agents/UI were already solid and crash-tested at 29 failpoints. Gaps were intelligence, reproducibility, context continuity, operational alerting, and strict MCP hardening. | Green-field rewrite, Python daemon |
| Explicit MCP preflight + `ensure_local` over macOS File Provider / FUSE | Avoids signed/notarized Apple Developer File Provider entitlement requirement, kernel extension risk, and silent sync deadlocks on an 8 GB SSD-constrained Mac; never fakes transparent filesystem hydration. | FUSE-T / File Provider extension |
| Multi-factor deterministic scoring (`scoring.rs`) over `size × age` or LLM calls | Zero-cost, explainable weighting across reproducibility tier (`clean` > `evict` > `archive_evict`), active-project protection, restore-thrash damping (`restore_count`), sensitivity/importance annotations, and active dependencies. | Simple `size * age` sort, per-file LLM calls |
| Reproducible outputs registry + quarantine undo + strict `argv` regeneration | Recovers space from idle build outputs/datasets into reversible quarantine without cloud upload, and regenerates from recorded `argv` (never shells) after restoring any cloud-only inputs. | Shell-command strings, blind deletion |
| Auth & quota circuit breaker + deduplicated alerts (`alerts.rs`) | Prevents retry storms and burned attempt budgets when OAuth expires (`invalid_grant`) or quota hits; raises one deduplicated alert + surfaces in `status`, MCP, UI, and `SessionStart` hooks. | 8 blind retries followed by silent failure |
| Defense-in-depth MCP hardening (`security_audit`) | Exact per-tool build subcommand allowlists, no annotation downgrades by agents, descendant hold checks on dir clean, cross-actor IDOR blocks, bounded storage reservations, and per-call token re-validation. | Trusting tool-name allowlists or session-cached auth |
