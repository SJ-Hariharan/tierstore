//! The product's names, in one place, so a rename is one edit here plus the crate/binary names in
//! Cargo.toml and the app bundle id in scripts/build-app.sh (see docs/RENAME.md).

/// Display name (menu bar, notifications, docs).
pub const PRODUCT: &str = "Tierstore";
/// Machine id: MCP server name, agent-config entry key, skill name, config-block markers,
/// data directory name.
pub const ID: &str = "tierstore";
/// Command-line binary.
pub const BIN: &str = "tier";
/// Environment variable carrying an agent token to `tier mcp`.
pub const TOKEN_ENV: &str = "TIERSTORE_AGENT_TOKEN";
/// macOS app bundle identifier (also in scripts/build-app.sh).
pub const BUNDLE_ID: &str = "dev.tierstore.app";

/// Replace `{product}`, `{id}` and `{bin}` in a text template.
pub fn render(t: &str) -> String {
    t.replace("{product}", PRODUCT).replace("{id}", ID).replace("{bin}", BIN)
}
