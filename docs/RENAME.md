# Renaming the product

The name lives in one place, `src/brand.rs`:

| constant | today | used for |
|---|---|---|
| `PRODUCT` | Tierstore | display name: notifications, instruction blocks, app |
| `ID` | tierstore | MCP server name, agent-config entry key (`mcpServers.<id>`, `[mcp_servers.<id>]`), skill name, config-block markers, data directory (`~/Library/Application Support/<id>`) |
| `BIN` | tier | command name in instruction blocks and hints |
| `TOKEN_ENV` | TIERSTORE_AGENT_TOKEN | env var carrying an agent token to `<bin> mcp` |
| `BUNDLE_ID` | dev.tierstore.app | macOS app bundle id |

Plus the places a compiler or packager owns, which cannot read a Rust constant:

1. `Cargo.toml`: `[package] name` (the library crate, `tierstore::…` in tests) and `[[bin]] name` (`tier`).
2. `scripts/build-app.sh`: `PRODUCT` and `BUNDLE_ID` at the top; `app/TierstoreApp.swift` (file name and
   the "Quit Tierstore" label).
3. `src/service.rs`: launchd label `dev.tierstore.daemon`.

## Doing it

1. Edit the constants and the three places above; `cargo build && cargo test`.
2. Before installing the renamed build, with the **old** binary: `tier service uninstall`, and
   `tier integrate <client> --remove` for each connected client (this also revokes the old tokens).
3. Move the data directory (`~/Library/Application Support/tierstore` → the new `ID`) so the registry,
   tokens and journal come along. Nothing in Drive changes: the remote folder is whatever
   `backend.remote` says.
4. Install, `tier service install`, then `tier integrate <client> --apply` and `tier doctor`.

## Deliberately not renamed by the constants

- Environment variables other than `TOKEN_ENV` (`TIERSTORE_HOME`, `TIERSTORE_FAULTS`,
  `TIERSTORE_ALLOW_FAULTS`, `TIERSTORE_FAILPOINTS`, `TIERSTORE_FAILPOINT_TRACE`): test and debug
  switches, renamed by search and replace if wanted.
- The launchd label: a change needs the old service uninstalled first (step 2), so it is a manual step.
- Remote layout (`objects/`, `manifests/`, `staging/`, `bundles/`): data format, not branding. Renaming
  it would orphan existing archives.
- Docs prose.
