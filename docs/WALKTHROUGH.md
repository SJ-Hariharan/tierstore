# Walkthrough: how Tierstore works, and how to defend it

This is for you, the owner, to explain and defend the design without reading the code. Each section
names the file to open if someone pushes further.

## 1. The one-sentence version

Tierstore moves cold files from your Mac to Google Drive. It deletes the local copy only after it has
proved the Drive copy is good, and even then it waits (quarantine plus a grace period) so that every
step can be undone. Coding agents drive it through MCP tools, but they can only ask: a rule you wrote,
or you, approves anything that frees space.

## 2. The state machine (one file's life)

```
queued → uploading → remote_verified → archived → evicting → quarantined → evicted
                                          ↑                       │             │
                                          └──── restored ←── restoring ←────────┘
```

| state | where the bytes are | what moves it on |
|---|---|---|
| `queued` | Mac | a transfer worker picks it up |
| `uploading` | Mac (+ partial upload in Drive `staging/`) | upload finishes and is verified |
| `remote_verified` | Mac + Drive (verified) | manifest written |
| `archived` | Mac + Drive | eviction (yours, a rule's, or an approved proposal) |
| `evicting` | Mac (about to be renamed) | rename into `<root>/.tierstore/quarantine/<id>` |
| `quarantined` | Mac (quarantine dir) + Drive | grace period ends → purge, or undo/restore |
| `evicted` | Drive only | restore / `ensure_local` / undo |
| `restoring` → `restored` | Drive → Mac (verified) | — |

"Verified" means checked: Drive's own MD5 of the uploaded object must equal our MD5 of the local file
(or, for remotes without checksums, a full read-back BLAKE3), and the size must match. "Upload succeeded"
alone never counts. Code: `src/archive.rs` (`process_upload`, `evict`, `purge_due`), `src/restore.rs`.

**The one dangerous edge** is `quarantined → evicted`: the purge that unlinks local bytes. It runs only
after the grace period (24 h by default, and never less than 24 h for automation or agents). Just before
it runs, the Drive object is verified again and the quarantined file's identity is re-checked. If either
check fails, the file stays where it is.

**Crashes.** 29 failpoints sit at every database update and rename on these paths. The crash-matrix
test kills a real `tier` process at each one, runs recovery, and checks the invariant: wherever local
bytes are gone, a verified remote copy exists and restores byte-identical. Run `cargo test --test
crash_matrix`; the latest table is in `bench/raw/crash-matrix-latest.md`.

## 3. The permission model (who may do what)

| actor | how it is identified | what it may do |
|---|---|---|
| You at the CLI / app / dashboard | your terminal (not an agent shell) / the UI token | everything, including approving and reclaiming early |
| An agent via MCP | its own token `tsk_…` in its MCP entry (only a hash is stored) | its scopes only |
| The daemon | `daemon` | what your config enables (`automation.*`), never more |

Agent scopes: `read`, `reserve`, `lease`, `propose`, `restore` (the defaults), plus `archive` and
`evict`, which are off by default and also need `mcp.allow_archive` / `mcp.allow_evict`.

How an agent frees space: `propose_action` → a dry run (bytes reclaimed, files, a risk note) →
either a rule in `approvals.rules` matches **every** eligible file and approves it at once, or it waits in
`tier approvals` / the app / the dashboard. Approved work runs **as the agent**, so even your approval
cannot skip quarantine and the 24 h grace. Code: `src/access.rs`, `src/proposals.rs`.

What it cannot do: delete, purge, clean, change policy, approve its own proposal (no MCP tool exists;
the CLI refuses inside agent shells), or touch anything outside managed roots.

## 4. The budget policy (when automation acts)

- **Local floor.** `budgets.min_free_bytes` (default 20 GiB) is the floor; `hysteresis_bytes` (5 GiB)
  above it is the target band. Under the floor, automation works until free space is back above
  floor + band. That band stops it from flapping around one number.
- **Managed-folder cap** (`budgets.max_managed_bytes`): the same logic for the total size of your roots.
- **Drive budget.** `budgets.cloud_budget_bytes` caps what Tierstore stores, and `cloud_min_free_bytes`
  (10 GiB) keeps the account from filling. Both are checked against `rclone about` before queuing, so an
  upload that would break them is refused while the file is still safe on the Mac.
- **What goes first.** The cold score is size × idle time, where idle time is measured from the latest
  of the modification time, the last restore and the access time. Big and long-untouched files go first.
- **Never touched:** pinned or leased files, open files, git-tracked files (only git-ignored ones are
  eligible), protected paths (keys, `.env`, keychains, browser profiles…), hard-linked files.
  Regenerable caches (node_modules, DerivedData, Docker…) are listed with their own cleanup commands and
  never deleted.
- **Order:** evict files already verified in Drive first (no upload needed), then archive cold files,
  then warn if the target cannot be met safely. Bytes already in quarantine count as leaving, so
  automation never purges early.
- **Off by default.** `automation.enabled` and `automation.pressure_eviction` are false; `tier pause`
  stops everything. Code: `src/policy.rs` (`relieve_pressure`, `cold_candidates`).

## 5. Eight probe questions, with answers

**Q1. "If my Mac crashes halfway through an eviction, can I lose the file?"**
No. Eviction starts only once the Drive copy is verified (`archived`). A crash before the rename leaves
the original in place; recovery sees it is unchanged and sets it back to `archived`. A crash after the
rename leaves it in quarantine. Since the 2026-12-11 review, recovery accepts the file in quarantine only
if its hash matches; otherwise it leaves that file alone and treats the artifact as cloud-only, which is
still restorable. The crash matrix tests every one of these points.

**Q2. "Drive said the upload worked. Why don't you trust that?"**
A success response or a matching size can hide a truncated or corrupt object. Tierstore compares
Drive's server-computed MD5 with its own, uploads into `staging/` first, and promotes the object to
`objects/` only after that check passes. Before every eviction and every purge, it checks the remote
object again.

**Q3. "Can an agent delete my files?"**
Not through Tierstore: there is no delete, purge or clean tool, and an eviction an agent causes always
goes through quarantine with at least 24 h grace. An agent with shell access can still run `rm`, as any
program running as you can. Tierstore is not a sandbox. The instruction block tells agents never to
do that, and the client's own permission settings are how you enforce it.

**Q4. "What happens when the Google token expires or Drive is full?"**
The upload fails, the local file is untouched, and the transfer is retried with exponential backoff up
to 8 attempts, then marked failed. `tier status` and `tier doctor` show the auth or quota error. A
budget or reserve that would be exceeded is refused before anything is uploaded. Nothing is evicted
without a verified copy, so neither failure can cost data. `scripts/drive_failures.py` exercises both
against the real Drive test folder.

**Q5. "An agent is reading a file and automation evicts it. What then?"**
It can't happen through the normal path. `ensure_local` leases the file for the agent's session.
Eviction refuses leased, pinned and open files (checked with `lsof`), and it re-hashes the file and
compares its identity immediately before the rename. The `lsof` check is best-effort: a file opened in
the microseconds after the check is missed. The file then sits in quarantine, where undo is a local rename.

**Q6. "Why quarantine at all? Isn't the Drive copy enough?"**
Quarantine makes every mistake cheap to undo. Undo from quarantine is a local rename with no download,
and it works even when you're offline or Drive is having a bad day. Purge happens later, after the
grace period and a fresh check of the Drive copy.

**Q7. "Is this a backup?"**
No, and the README says so in the first paragraph. After purge the file exists in exactly one place.
If the Google account is lost or the object is deleted in Drive, that file is gone. Keep Time Machine
or a similar backup of anything you can't afford to lose.

**Q8. "How do you know the agent integration works and isn't just a config file?"**
`tier doctor` launches each configured MCP command exactly as the client would and does a real
handshake: initialize, list tools, then one tool call that proves the token is valid. The demo
(`scripts/demo.py --agent claude|codex`) runs a real agent with only the instruction block and checks
15 outcomes from the journal and the files on disk, not from what the agent says.
Local demo runs write transcripts and summaries to `bench/demo/` (gitignored).

## 6. One change you could make yourself

**Make the agent grace period configurable per rule.** Today every automatic or agent-driven eviction
gets `max(archive.quarantine_hours, automation.min_grace_hours)`. You might want a longer grace for
datasets than for installers.

1. In `src/config.rs`, add `pub grace_hours: Option<u64>` to `ApprovalRule` (with `#[serde(default)]`).
2. Grace is decided at purge time, in `purge_due` (`src/archive.rs`, the `let hours = …` line). Give the
   `artifacts` table a nullable `grace_hours` column with a new migration in `src/db.rs` (there is a
   migration test in `tests/migrations.rs` to copy).
3. In `src/proposals.rs`, when a rule auto-approves and the proposal runs, write `rule.grace_hours` into
   that column for each file it evicts. In `purge_due`, use
   `max(row.grace_hours.unwrap_or(0), the hours it computes today)`, so a rule can only lengthen the
   grace, never shorten it.
4. Add a test next to `a04` in `tests/agents.rs`: a rule with `grace_hours = 72` leaves the file in
   quarantine when `purge_due` runs 48 h later, and purges it after 72 h.

This is a good first change because it touches the config, the approval flow and the one dangerous edge,
while the floor in step 3 keeps it from making anything less safe.
