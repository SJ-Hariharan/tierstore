# Security model

**Assets.** The things to protect are your local files, the remote archive, and the credentials
rclone holds. Your agents' configuration matters too.

**Trust boundaries.**
- You at the CLI are trusted.
- MCP clients (coding agents) are semi-trusted. They act on your behalf but may be prompt-injected.
- The UI is reachable only from this machine, behind a token.
- The remote provider is trusted to store bytes but not to keep them intact, so everything it
  returns is re-verified.

## Controls

| Threat | Control |
|---|---|
| Scanning or moving data you didn't hand over | Only explicitly added roots are touched. The home dir, `/System`, `/usr`, `/Library` and `~/Library` are refused as roots. Every path is canonicalised and checked component-wise against its root. |
| Secrets leaving the machine | The `PROTECTED` glob list (`src/paths.rs`) covers ssh/gpg/aws/kube/gcloud/rclone configs, `.env*`, private keys and certs, password DBs, keychains, browser profiles, `.git`, `.tierstore` and agent auth files. These files cannot be archived, evicted or cleaned by any front end, and a directory clean is refused if any descendant matches (including descendant pins/leases via `is_dir_held`). `config.protected` adds patterns; `Guard::check_destination` enforces both `is_protected` and `is_excluded`. |
| Symlink / path traversal | Scan and eviction never follow symlinks (`lstat`, `O_NOFOLLOW`). Agent paths are rejected if they contain `..`, NUL or control characters, or are not absolute. Restores land via `renamex_np(RENAME_EXCL)`, so nothing is clobbered. Read-only lookups (`explain_path`, `project_context`) also enforce managed-root containment and exclude protected paths. |
| Command injection via filenames or regeneration recipes | `rclone`, `git`, `lsof` and `repro::regenerate` run with argv vectors and never through a shell. Operands follow `--`. Remote keys come only from hex hashes and random ids, and `valid_key` re-checks them. `register_reproducible` in MCP mode enforces bare allowlisted binaries (no paths/`./gradlew`/untrimmed names, no URLs) with per-tool subcommand and flag allowlists (e.g., no `uv run`, `make --eval`/`SHELL=`, `cargo --config`, `cmake -P`, `go run`/`-exec`, `python3 -c`/`-m pytest`) and validates workdir against protected/excluded paths. |
| Data loss from bad remote copies | Uploads go to `staging/` and are promoted only after a size check plus either provider MD5 or a full read-back BLAKE3. Before each eviction the remote content is checked **again** and the local file is fully re-hashed. `archive::evict`, `archive::queue_archive` and `proposals` refuse `local_only`, `critical` and `authoritative` targets. A purge from quarantine re-hashes first. A restore is verified before placement, and parallel `restore_many` coordinates in-flight space reservations to avoid mid-download exhaustion. |
| Agent overreach & downgrade attacks | Each agent has its own token and scopes (default `read reserve lease propose restore annotate`). Every MCP call re-validates token revocation and scopes against SQLite without restarting the server. `mcp.require_token = true` refuses tokenless sessions. Agents cannot downgrade `local_only`/`authoritative` sensitivity or `high`/`critical` importance, cannot mark a managed root `disposable`, cannot drop leases or storage reservations owned by other actors, and cannot reserve above volume capacity. `mcp.allow_restore = false` blocks `retrieve_file`, `retrieve_project`, `ensure_local`, `undo_eviction`, `project_preflight(restore=true)`, and `regenerate_artifact(restore_inputs=true/quarantine undo)`. Execution of `regenerate_artifact` requires both the `regenerate` scope and `mcp.allow_regenerate = true`, while `execute=false` is strictly read-only. |
| An agent approving its own proposal | Approval exists only in the CLI, app and web UI, never as an MCP tool. `tier approve`, `resume`, `policy set`, `agents add/scopes`, `roots add`, `backend set`, `integrate --apply` and destructive `--yes` commands refuse to run in a Claude Code or Codex shell (see "Not defended against"). |
| Agent config changes | `tier integrate` shows a diff and writes only with `--apply`: backup first (0600), atomic replace, refused if the file changed since it was read, and a semantic check that nothing outside the `tierstore` entry changed. Tokens are masked in every diff and log. |
| Local web attacks (DNS rebinding, CSRF) | Binds to 127.0.0.1 only. The Host header must be `127.0.0.1`/`localhost`. A bearer token from `<data>/ui.token` (0600) is required. Mutations require `Content-Type: application/json`. A strict CSP is set, and there are no external resources. |
| Cloud deletion | tierstore never deletes cloud objects automatically. It deletes only its own unverified `staging/` uploads. |
| Credential exposure | Native Google Drive stores OAuth credentials in `<data>/gdrive_auth.json` at mode `0600` (atomic write, locked silent refresh, `drive.file` scope limiting access strictly to Tierstore-created files); `setup::redact` scrubs token/secret fields before logging or surfacing errors. Legacy `rclone` stores its own credentials and stderr is redacted. |
| Transparent `PreToolUse` hook containment | Only absolute paths matching an explicitly configured managed root trigger hydration; non-managed paths exit immediately with `{}`. Auto-hydration respects `mcp.allow_restore`, verifies BLAKE3 before placement, never overwrites conflicting files, and never executes shell commands for cleaned reproducibles (injects rebuild recipe text only). |

## Not defended against

- Malware running as your user. It can read your files and rclone's token directly.
- **A hostile agent with a shell.** A coding agent that can run commands runs as you. It can delete
  files with `rm`, read `<data>/ui.token` and call the local API, or run `tier` with the agent-shell
  markers removed. The scopes and the person-only guard stop a well-meaning or confused agent from
  going around Tierstore; they do not contain a hostile one. Restrict the agent's shell with the
  client's own permission rules if that matters to you.
- A provider that returns matching MD5 for tampered bytes. Use `backend.always_readback = true`
  or an rclone `crypt` remote if that matters to you.
- Loss of the only copy. An evicted file lives only in the remote, so this is not a backup.
- Physical or root access to the machine.

Report issues privately to the repository owner. There is no telemetry and no outbound traffic
except to the backend you configure.
