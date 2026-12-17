# Recovery

Every multi-step operation is journaled and idempotent. `tier recover` (run automatically at
daemon start) resolves anything a crash left half-done:

| Left behind | Resolution |
|---|---|
| Transfer `running` with a dead worker pid | requeued from zero (no byte-level resume) |
| `.tierstore-partial-*` restore temp files | removed (never a final path) |
| Our own orphaned `staging/` uploads | removed remotely (`clean_staging`) |
| Artifact stuck in `evicting` | original still identical → `archived`; in quarantine → `quarantined`; a *different* file at the path → `source_changed` (remote kept); nothing local → `evicted` |
| Artifact stuck in `restoring` | if the file at the path hashes to the archived content → `restored`; else back to `quarantined`/`evicted` so the restore can be retried |

## Lost or corrupt local database

```bash
tier recover --fresh-db      # moves state.db aside, rebuilds from remote manifests
tier recover --rebuild       # merges remote manifests into an existing db
```

Managed roots are your authorisation, so they are never re-created from cloud data. They are kept
in `<data>/roots.json` (local only) next to `state.db`; a fresh database re-imports and re-validates
them. If `roots.json` is also gone (new machine), the rebuild reports how many archived paths are
`outside_roots`; re-add the folder with `tier roots add <dir>` and restore works.

### Repeatable restore drill (verified 2026-12-08 against real Google Drive)

`scripts/drive_pilot.py` runs the whole cycle on synthetic files in an isolated `TIERSTORE_HOME`
and a test folder you name, including deleting `state.db` and restoring from manifests:

```bash
python3 scripts/drive_pilot.py --tier ~/.local/bin/tier \
    --remote tierstore-gdrive:tierstore-test/drill-$(date +%Y%m%d)
```

On a real loss of the data directory:

1. Install tierstore (`scripts/install.sh`), then `tier backend set-rclone tierstore-gdrive:tierstore`
   (the rclone remote and its token live in `~/.config/rclone/rclone.conf`, not in tierstore).
2. `tier roots add <each folder you managed>`.
3. `tier recover --rebuild` — imports every manifest; files present locally with matching content
   become `restored`, absent ones `evicted`.
4. `tier restore <path>` or `tier restore-dir <dir>` (verified, never overwrites).

The remote folder is self-describing:
- `manifests/<artifact-id>.json` holds the original path, size, mode, mtime, BLAKE3, MD5,
  version and project.
- `objects/<b3[0..2]>/<b3>` holds the bytes.

## Common situations

- **Restore says "destination exists with different content"**. tierstore never overwrites.
  Use `tier restore <id> --to <other path>`.
- **`source_changed`**. The file was modified after hashing. Re-run `tier archive` to make a new
  version.
- **`missing_remote` / `corrupt_remote`**. The remote object disappeared or failed verification.
  If the local file still exists, re-archive it. If it was evicted, the data is gone unless the
  provider has a trash or version history.
- **Quarantine**. Evicted files sit in `<root>/.tierstore/quarantine/<id>` for
  `quarantine_hours` (default 24) before purge, and `tier restore` brings them back instantly.
  `tier clean undo <id>` does the same for cleaned directories.
