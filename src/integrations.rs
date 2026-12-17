//! Agent integration snippets and the optional Claude Code SessionStart hook. Nothing here
//! edits any agent configuration; it only prints what the user can install.

use serde_json::{json, Value};

pub fn snippets(exe: &str) -> Value {
    let claude = format!("claude mcp add --transport stdio --scope user tierstore -- {exe} mcp");
    let codex = format!("[mcp_servers.tierstore]\ncommand = \"{exe}\"\nargs = [\"mcp\"]\nstartup_timeout_sec = 20\ntool_timeout_sec = 300\n");
    let id = crate::brand::ID;
    let generic = json!({"mcpServers": {id: {"command": exe, "args": ["mcp"]}}});
    let antigravity = json!({"mcpServers": {id: {"command": exe, "args": ["mcp"], "timeoutSeconds": 300}}});
    let hook = json!({"hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": format!("{exe} hook session-start")}]}]}});
    json!({
        "claude": claude,
        "claude_hook_settings_json": serde_json::to_string_pretty(&hook).unwrap_or_default(),
        "codex": codex,
        "codex_cli": format!("codex mcp add tierstore -- {exe} mcp"),
        "antigravity": serde_json::to_string_pretty(&antigravity).unwrap_or_default(),
        "generic": serde_json::to_string_pretty(&generic).unwrap_or_default(),
    })
}

/// SessionStart hook: never blocks; prints a `systemMessage` only when a managed volume is
/// below its free-space target, so the agent knows to reserve space or restore selectively.
pub fn session_start_hook() -> anyhow::Result<()> {
    // Never break or slow the agent session: no network, no errors surfaced.
    let Ok(e) = crate::engine::Engine::open("hook") else {
        return Ok(());
    };
    if e.guard.roots().is_empty() {
        return Ok(());
    }
    let vols = crate::policy::volumes(&e);
    let cloud_only: i64 = e.db().query_row("SELECT COUNT(*) FROM artifacts WHERE state='evicted'", [], |r| r.get(0)).unwrap_or(0);
    let disk = vols
        .iter()
        .map(|v| format!("{} free (target {})", crate::util::human_bytes(v.avail), crate::util::human_bytes(v.min_free)))
        .collect::<Vec<_>>()
        .join("; ");
    let ctx = format!(
        "tierstore: {disk}; {cloud_only} archived file(s) are only in the cloud. Before using files under {}, call the tierstore `ensure_local` tool; reserve_storage before large builds; never rm/mv managed files.",
        e.guard.roots().iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(", ")
    );
    let mut out = json!({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": ctx}});
    let low: Vec<String> = vols
        .iter()
        .filter(|v| v.under_pressure)
        .map(|v| format!("{} free (target {})", crate::util::human_bytes(v.avail), crate::util::human_bytes(v.min_free)))
        .collect();
    let alerts = crate::alerts::active(&e).unwrap_or_default();
    let mut msgs = vec![];
    if !low.is_empty() {
        msgs.push(format!(
            "tierstore: local storage is low: {}. Use optimize_project / cold_candidates and propose_action; do not delete files yourself.",
            low.join("; ")
        ));
    }
    for a in alerts.iter().take(2) {
        msgs.push(format!("tierstore alert [{}]: {} — {}", a.severity, a.kind, a.next_action));
    }
    if !msgs.is_empty() {
        out["systemMessage"] = json!(msgs.join(" | "));
    }
    println!("{out}");
    Ok(())
}

/// Executable agents should launch: the stable install if present, else this binary.
pub fn agent_exe() -> String {
    let home = crate::service::home().unwrap_or_default();
    let stable = crate::service::stable_install_path(&home);
    if stable.is_file() {
        return stable.to_string_lossy().to_string();
    }
    std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| "tier".into())
}

pub use crate::onboard::{check, integrate, Change, IntegrateOpts, IntegrationPlan, CLIENTS};

/// Short instructions to paste into CLAUDE.md / AGENTS.md (printed by `tier integrate --instructions`).
pub const AGENT_INSTRUCTIONS_TEMPLATE: &str = include_str!("../docs/AGENTS.md");

/// The agent instruction block, with the product names filled in.
pub fn agent_instructions() -> String {
    crate::brand::render(AGENT_INSTRUCTIONS_TEMPLATE)
}
