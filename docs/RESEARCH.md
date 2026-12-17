# tierstore research notes

Researched 2026-12-07. "Verified" = read on the official page during this session. "Secondary" = search snippet or third-party page. "Unverified" = could not confirm.

## 1. MCP client configuration

### 1a. Claude Code
- `claude mcp add [options] <name> -- <command> [args...]`; `--transport stdio` (or `-t`), `--env KEY=value` (or `-e`, repeatable), `--scope`/`-s` = `local|project|user`. Everything after `--` goes to the server untouched. Put `--env` before other options, since it accepts multiple pairs. Verified: https://code.claude.com/docs/en/mcp
- Scopes (verified, same page):
  - local (default): current project only, stored in `~/.claude.json` under the project path.
  - project: `.mcp.json` in project root, committed to VCS.
  - user: all projects, stored in `~/.claude.json`.
  - Precedence local > project > user; fields not merged across scopes. Scope is fixed at add time (remove and re-add to change).
- `.mcp.json` format: top-level `mcpServers` object keyed by name; stdio entries use `command`, `args`, `env`; `type` may be omitted for stdio. Supports `${VAR}` and `${VAR:-default}` expansion in project files. Interactive sessions ask approval before using project-scoped servers. Verified: https://code.claude.com/docs/en/mcp
- Hooks: official reference lists 34 events, including `SessionStart`, `Setup`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `PostToolUseFailure`, `SessionEnd`, `Stop`, `PreCompact`, `CwdChanged`, `WorktreeCreate`, `WorktreeRemove`, and others. Cadence: `SessionStart`/`SessionEnd` once per session; `PreToolUse`/`PostToolUse` on every tool call. Verified: https://code.claude.com/docs/en/hooks
- SessionStart: exit 2 does NOT block (stderr shown to user only). Warnings via `systemMessage` JSON; `additionalContext` in `hookSpecificOutput` injects context for Claude. Verified: https://code.claude.com/docs/en/hooks
- PreToolUse: exit 2 blocks; or JSON `hookSpecificOutput.permissionDecision` = `allow|deny|ask|defer`. Matcher filters by `tool_name` (e.g. `Bash`, `Edit|Write`, regex like `mcp__memory__.*`). Verified: https://code.claude.com/docs/en/hooks
- Hook config lives in `hooks` key of `~/.claude/settings.json` (all projects), `.claude/settings.json` (shared), `.claude/settings.local.json` (gitignored). Verified: https://code.claude.com/docs/en/hooks

### 1b. OpenAI Codex CLI
- Config: `~/.codex/config.toml`; project-scoped `.codex/config.toml` only for trusted projects. Shared by Codex CLI, IDE extension, and desktop app. Verified: https://learn.chatgpt.com/docs/extend/mcp?surface=cli (developers.openai.com/codex/mcp redirects here)
- `[mcp_servers.<name>]` keys, stdio: `command` (required), `args`, `env` (inline map), `env_vars` (names to forward; entries can be strings or `{source = local|remote}` objects), `cwd`. Verified: same page.
- Keys for both transports: `startup_timeout_sec` (default 10), `tool_timeout_sec` (default 60), `enabled`, `required`, `startup_readiness` (`connection`|`catalog`), `enabled_tools`, `disabled_tools`, `default_tools_approval_mode` (`auto|prompt|writes|approve`), `tools.<tool>.approval_mode`, `tools.<tool>.output_token_limit`, `environment_id`. Verified: same page.
- HTTP transport keys: `url`, `bearer_token_env_var`, `http_headers`, `env_http_headers`, `auth` (default `oauth`). Verified: same page.
- CLI exists: `codex mcp add <server-name> --env VAR=VALUE -- <command>`; also `codex mcp list`, `codex mcp login <name> [--no-browser]`. Verified: same page.

### 1c. Google Antigravity
- Global config: `~/.gemini/config/mcp_config.json`; workspace: `<workspace>/.agents/mcp_config.json`; plugins: `<plugin-root>/mcp_config.json`. Verified: https://antigravity.google/docs/mcp
- Format: root `mcpServers` map keyed by server name. Stdio: `command`, `args`, `env`, `cwd`. Remote: `serverUrl` (alias `url`), `headers`. Also `disabled`, `enabledTools`, `disabledTools`, `timeoutSeconds`, `authProviderType` (`"google_credentials"` for ADC), `oauth.clientId`/`clientSecret`. Legacy SSE/`httpUrl`/`sseUrl` unsupported. Verified: same page.
- Timeouts: connect/list 300 s; per tool call 180 s; `timeoutSeconds` overrides both. Verified: same page.
- Unconfigured MCP tools default to Ask (approval) mode. Secondary (search snippet): same page family.
- Codelab shows Antigravity 2.0, IDE and CLI share the global file: https://codelabs.developers.google.com/google-workspace-mcp-antigravity (secondary).

## 2. Google Drive API and rclone

### 2a. Quotas and limits
- Current Drive API limits page: per project 1,000,000 quota units/min; per user per project 325,000 quota units/min. Verified: https://developers.google.com/workspace/drive/api/guides/limits
- Drive MCP server quotas (requests/min): per project point-read 10,000, list 10,000, write 4,000, download 4,000; per user per project point-read 3,000, list 3,000, write 1,000, download 1,000. Verified: same page.
- The "per 100 seconds" figure in the question was NOT found in any source read. Older pages cited 12,000 queries/60 s. Treat the per-100-s premise as unverified.
- Upload: 750 GB/day per user across My Drive and shared drives, and copies count too. Once hit, no uploads/copies for 24 h. Verified: same page.
- Egress: 1 TiB/day per project, not yet enforced (per page). Verified: same page.
- Third-party claim "10 transactions/s per client ID" (fast.io guide): Unverified. https://fast.io/resources/rclone-google-drive.md

### 2b. Resumable uploads
- Session URI from `Location` header; expires after one week. Verified: https://developers.google.com/workspace/drive/api/guides/manage-uploads
- Chunks must be multiples of 256 KiB except the final chunk. Use `PUT` with `Content-Range`. Status query: empty `PUT` with `Content-Range: bytes */<total>`. `308` = continue from `Range` header; `200/201` = done; `404` = session expired, restart. Verified: same page.
- Retry: 5xx and 403 rate-limit retry; other 4xx restart with new session. Verified: same page.
- Client-provided checksums: page does not say. Unverified.
- Pre-generated file IDs make retries safe (`409` on duplicate). Verified: same page.

### 2c. Checksum fields
- `md5Checksum`, `sha1Checksum`, `sha256Checksum` are all output-only, server-computed. md5/sha256 only for binary content stored in Drive (not Docs Editors files). Verified: https://developers.google.com/workspace/drive/api/reference/rest/v3/files

### 2d. drive.file semantics
- Per-file access: files the app creates, files the user opens with the app (incl. its picker), files the user shares via Picker. Does not grant listing of the whole Drive. Verified: https://developers.google.com/workspace/drive/api/guides/api-specific-auth
- rclone `--drive-scope` default is `drive` (full access except appDataFolder). Choices: `drive.readonly`, `drive.file` (only rclone-created files), `drive.appfolder`, `drive.metadata.readonly`; comma-separated list allowed. Verified: https://rclone.org/drive/

### 2e. rclone drive notes
- Shared client_id: "rclone's shared Google Drive client_id is being retired and will stop working during 2026." Config section says own client ID "strongly recommended"; the "Making your own client_id" section says "required". Verified: https://rclone.org/drive/ (exact retirement date: not stated.)
- `--drive-chunk-size` default 8Mi (power of 2, min 256k; buffered per transfer). `--drive-upload-cutoff` default 8Mi. Verified: https://rclone.org/drive/
- Pacing: `--drive-pacer-min-sleep` (100 ms), `--drive-pacer-burst` (100). Verified: same page.
- Upload-relevant flags: `--drive-stop-on-upload-limit` (page cites undocumented 750 GiB/day), `--drive-import-formats`, `--drive-keep-revision-forever`, `--drive-use-created-date`/`--drive-use-shared-date`. Verified: same page.
- `rclone about remote:` supported for Drive (quota, usage, trash size). Verified: same page.
- Config file: `rclone config file` shows path. Default `~/.config/rclone/rclone.conf` on Linux/macOS (honours `XDG_CONFIG_HOME`); `%APPDATA%/rclone/rclone.conf` on Windows; a rclone.conf beside the binary takes priority. Verified: https://rclone.org/docs/
- Config encryption: `RCLONE_CONFIG_PASS` and `rclone config encryption` details were on a section not reached. Unverified here; see "Configuration encryption" on https://rclone.org/docs/
- Server-side move within Drive via `rclone moveto`: NOT confirmed. Page only documents server-side moves for `rclone backend moveid` and that server-side copies have a separate rate limit. Unverified for moveto.
- VFS cache for mounts: `--vfs-cache-mode` off (default)|minimal|writes|full; `full` sparse-caches downloads; `--vfs-cache-max-size` default off; `--cache-dir` has no stated default on the page. Verified: https://rclone.org/commands/rclone_mount/

## 3. Drive for desktop / iCloud file eviction on macOS

- Google Drive for desktop "Stream files" uses Apple File Provider on macOS 12.1+. Streamed files appear under "Locations" in Finder; cache location cannot be changed; apps with hard-coded streaming paths need updating. Secondary (search snippet): https://support.google.com/drive/answer/12178485 and https://support.google.com/drive/answer/13401938
- `brctl download` / `brctl evict`: a third-party tool README (icloud-tools) says Apple removed them in macOS 14 Sonoma, and `fileproviderctl materialize` in 14.4. Secondary: https://awesome.ecosyste.ms/projects/github.com%2Ficanhasjonas%2Ficloud-tools (not verified against Apple).
- `NSFileProviderManager evictItemWithIdentifier:completionHandler:` is documented on Apple forums as working pre-Ventura. Current behaviour for iCloud/Drive items on macOS 14+: Unverified. Forum reports of eviction failing with resource-busy or -2008 errors: https://developer.apple.com/forums/thread/739295 , https://developer.apple.com/forums/thread/741529 (secondary, forum posts).
- Third-party replacement CLI `icloud-tools` (macOS 14+, Swift 6): evict makes files cloud-only, skips pinned files. Secondary, unverified: https://awesome.ecosyste.ms/projects/github.com%2Ficanhasjonas%2Ficloud-tools
- Apple forum: a public API for on-demand placeholder files in an arbitrary existing folder is an open question. Secondary: https://developer.apple.com/forums/thread/850403
- Conclusion: no official, documented public API found for programmatically evicting iCloud Drive files on current macOS. A File Provider extension (for apps that are providers) is the supported route, but it is a large project. Other third-party or Drive-side eviction: Unverified.

## 4. Overlapping tools

- Mole (`mo`), https://github.com/tw93/Mole, GPL-3.0, macOS 12+: `mo clean` (caches/logs), `mo purge` (deletes rebuildable `node_modules`, `target`, `dist`, `build`), `mo analyze`, `mo installer`. Gap: deletion only, no offload, no remote tiers, no per-project age policy beyond its own rules. Verified.
- ClearDisk, https://github.com/bysiber/cleardisk (MIT), menu-bar app for macOS 14+; scans DerivedData, node_modules; can move to Trash. Secondary (search snippet).
- TidyDisk, https://github.com/prateekcode/tidydisk; xcclean, https://github.com/plokmij/xcclean (Xcode only); DevStrip, https://docs.rs/devstrip/0.1.0; Raycast Dev Cache Cleaner, https://www.raycast.com/Undolog/dev-cache-cleaner. All secondary; delete-oriented.
- "DevDisk": not found under that name. Unverified.
- npkill (`mklement0/npkill`): GitHub page 404 on fetch; description unverified from this session.
- kondo, https://github.com/tbillington/kondo: cleans `node_modules`, `target`, `build` across 20+ project types; prompts before deletion; no dry-run or trash documented; the README calls it "essentially `rm -rf` with a prompt". Verified (via this page).
- git-annex, https://git-annex.branchable.com/: manages large files outside git; tracks which remotes hold content. Verified (general). Its `whereis`/`drop` copy-count commands: Unverified on the fetched page.
- DVC, https://doc.dvc.org/start: small metadata files in git, data in a local cache synced to remote storage. Verified.
- restic, https://restic.readthedocs.io/en/stable/: snapshot-based backup, encrypted repos, many backends (S3, B2, GCS, SFTP, REST). Deduplication not confirmed on the page fetched.
- Kopia, https://kopia.io/: encryption, compression, deduplication; cloud backends; CLI and GUI. Verified.
- rclone mount + VFS cache: see 2e. Cache is a cache, not a tiering policy; `full` mode keeps local sparse copies.

## 5. Claude Code and Codex storage issues (GitHub)

Claude Code:
- anthropics/claude-code #24207 (mirror at https://claudeissues.com/issue/24207-bug-no-disk-space-management-claude-grows-unbounded-cascade-failure-destroys-set): `~/.claude` grows unbounded; no cap or warning; transcripts largest; file-history also large. Mirror site, not GitHub itself.
- anthropics/claude-code #11646: feature request for a `claude clean` command (regular/deep modes). Source: https://github.com/anthropics/claude-code/issues/11646 (via search; body not read).
- anthropics/claude-code #26725 (https://github.com/anthropics/claude-code/issues/26725): stale `.claude/worktrees` never garbage-collected across sessions.
- anthropics/claude-code #84162 (https://claudeissues.com/issue/84162-bug-worktree-cleanup-is-unsafe-on-windows-git-worktree-remove-force-destroys-ntf): Windows, 136 registered worktrees, about 130 GB; `git worktree remove --force` cleanup is unsafe. Mirror site, not GitHub.
- #63087 (https://claudeissues.com/issue/63087-agent-worktrees-are-never-cleaned-up-silently-consuming-disk-space): subagent worktrees never cleaned despite docs promising it. Mirror site.
- Retention: quoted docs say `cleanupPeriodDays` (default 30) prunes `projects/`, `file-history/`, `plans/`, `debug/` on startup; coverage of `file-history/` disputed across sources. Unverified against official docs; source: https://github.com/anthropics/claude-code/issues/51779 (search snippet).

Codex CLI:
- openai/codex #34061 (https://github.com/openai/codex/issues/34061): ~755 GiB of JSONL under `~/.codex/sessions`, mostly from 2,393 subagent files spawned by one resumed parent thread.
- openai/codex #28224 (https://github.com/openai/codex/issues/28224): continuous writes to `~/.codex/logs_2.sqlite` (plus WAL/SHM); estimated ~37 TB written in ~21 days. The file name in the query (`logs_1.sqlite`) was not found; `logs_2.sqlite` is the name in the issue text.
- Deleted-but-open WAL files keep space until the process exits; check with `lsof -nP +L1`. Secondary write-up: https://braindetox.kr/en/posts/codex_cli_disk_bloat_2026.html
- Fix status: unverified.

## 6. APFS space accounting

- `du` and Finder "size on disk" count each clone's blocks; sources disagree on whether `du` sums clone `st_blocks` fully. Secondary: https://discussions.apple.com/thread/251041214 , https://edmondo-vault.pages.dev/2---Areas/Tech/Operating-Systems/macOS/APFS---Copy-on-Write-and-Clones
- Disk Utility nets out clone savings, so its totals differ from Finder. Secondary: https://eclecticlight.co/2026/09/05/when-the-finders-size-on-disk-is-misleading/
- Deleting one clone frees only blocks not shared with the other clone. So a `st_blocks` sum over a clone set overstates freed space. Consistent with the above; verify with a test on a scratch volume.
- `clonefile(2)` is the API; `cp -c` uses it. Apple DTS engineer confirmation via forum: https://developer.apple.com/forums/thread/743665 (secondary).
- Purgeable space: Time Machine local snapshots count as purgeable and are normally removed after 24 h or when space is needed. Secondary: https://eclecticlight.co/2026/08/24/arent-snapshots-purgeable/ and https://eclecticlight.co/2026/11/25/what-space-is-purgeable-and-how-to-purge-it/
- `volumeAvailableCapacityForImportantUsage` figures come from the CacheDelete daemon and include purgeable space; can disagree briefly with raw free space. Secondary: https://eclecticlight.co/2023/04/27/where-does-macos-get-its-volume-free-space-figures-from/
- `statfs`/`statvfs` `f_bavail`: one secondary source says purgeable bytes are added in the kernel. Unverified against Apple. Apple's own doc page for `volumeAvailableCapacityForImportantUsage` returned 404 on fetch; Apple docs for `du`/`st_blocks` not located.

## Implications for tierstore

- Register the MCP server with `claude mcp add --transport stdio tierstore -- tierstore mcp` (user or project scope); project scope needs `.mcp.json` approval at first use. Use user scope for personal use.
- Preflight hook: `SessionStart` cannot block (exit 2 is ignored); use it to print a `systemMessage` warning on low space. For blocking, use `PreToolUse` with `permissionDecision: "deny"` on matchers like `Bash` or `mcp__tierstore__.*`.
- Codex: same server goes in `~/.codex/config.toml` under `[mcp_servers.tierstore]` with `command`, `args`, `env`, and `startup_timeout_sec` (default 10 s is short for a Rust binary doing a cold scan; consider raising). Or `codex mcp add`.
- Antigravity: `~/.gemini/config/mcp_config.json` with `mcpServers`, using `command`/`args`/`env`; set `timeoutSeconds` for long scans.
- Drive: do not rely on the shared rclone client_id; document creating own OAuth client (required per rclone docs before 2026 retirement). Use `--drive-scope drive.file` only if tierstore is willing to lose visibility into files it did not create.
- Quota design: budget uploads under 750 GB/day per user; use resumable uploads with 256 KiB-aligned chunks; expect 24-hour lockout on hit. Track `md5Checksum` (or sha256 if available) from metadata instead of re-downloading for verify. Note: md5/sha256 are absent for Docs Editors files.
- rclone: use `rclone about` for quota preflight. Do not assume server-side `moveto`; verify with `--dry-run`/logs before depending on it. Set config encryption via rclone's own flow (verify the env var name first).
- Eviction: no supported programmatic iCloud eviction found. Treat "online-only" as a Drive-side concept for tierstore; for local APFS, use `clonefile` only for dedup-safe copies and measure freed space by actual `statfs` deltas, not `du`.
- Freed-space reporting: report both `statfs` free space and `volumeAvailableCapacityForImportantUsage`; note purgeable and snapshot effects; never equate `st_blocks` sums with reclaimable space.
- Prior art gap: Mole/kondo/npkill/DevCleaners delete rebuildable artifacts; none provide offload to a remote tier with a verifiable manifest. That is tierstore's niche. restic/kopia/git-annex cover backup/tracking but not interactive preflight on an agent workflow.
- Retention for agent state: Claude Code and Codex both accumulate unbounded logs and worktrees (issues above). tierstore can offer `claude`/`codex` directory audits with explicit, opt-in deletion; never auto-delete `.git/worktrees` entries without `git worktree prune`.
