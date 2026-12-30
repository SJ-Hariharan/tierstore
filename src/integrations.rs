//! Agent integration snippets and the optional Claude Code SessionStart hook. Nothing here
//! edits any agent configuration; it only prints what the user can install.

use serde_json::{json, Value};
use std::io::Read;
use std::path::{Path, PathBuf};

pub fn snippets(exe: &str) -> Value {
    let claude = format!("claude mcp add --transport stdio --scope user tierstore -- {exe} mcp");
    let codex = format!("[mcp_servers.tierstore]\ncommand = \"{exe}\"\nargs = [\"mcp\"]\nstartup_timeout_sec = 20\ntool_timeout_sec = 300\n");
    let id = crate::brand::ID;
    let generic = json!({"mcpServers": {id: {"command": exe, "args": ["mcp"]}}});
    let antigravity = json!({"mcpServers": {id: {"command": exe, "args": ["mcp"], "timeoutSeconds": 300}}});
    let hook = json!({
        "hooks": {
            "SessionStart": [{"hooks": [{"type": "command", "command": format!("{exe} hook session-start")}]}],
            "PreToolUse": [{"matcher": "Read|Edit|Write|MultiEdit|Bash|Glob|Grep", "hooks": [{"type": "command", "command": format!("{exe} hook pre-tool-use")}]}],
            "PostToolUse": [{"matcher": "Write|Edit|MultiEdit", "hooks": [{"type": "command", "command": format!("{exe} hook post-tool-use")}]}],
            "PreCompact": [{"hooks": [{"type": "command", "command": format!("{exe} hook pre-compact")}]}]
        }
    });
    json!({
        "claude": claude,
        "claude_hook_settings_json": serde_json::to_string_pretty(&hook).unwrap_or_default(),
        "codex": codex,
        "codex_cli": format!("codex mcp add tierstore -- {exe} mcp"),
        "antigravity": serde_json::to_string_pretty(&antigravity).unwrap_or_default(),
        "generic": serde_json::to_string_pretty(&generic).unwrap_or_default(),
    })
}

/// SessionStart hook: never blocks; emits compact workspace + memory summary and any active alerts.
pub fn session_start_hook() -> anyhow::Result<()> {
    // Never break or slow the agent session: no network, no errors surfaced.
    let Ok(e) = crate::engine::Engine::open("hook") else {
        return Ok(());
    };
    if e.guard.roots().is_empty() {
        return Ok(());
    }
    let vols = crate::policy::volumes(&e);
    let disk = vols
        .iter()
        .map(|v| format!("{} free (target {})", crate::util::human_bytes(v.avail), crate::util::human_bytes(v.min_free)))
        .collect::<Vec<_>>()
        .join("; ");
    let summary = crate::memory::compact_workspace_summary(&e, std::env::current_dir().ok().as_deref()).unwrap_or_default();
    let ctx = format!(
        "{summary}\nDisk: {disk}. Managed roots: {}. Use `recall` / `ensure_local` / `reserve_storage`; never rm/mv managed files.",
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

/// Claude Code `PreToolUse` hook: transparently hydrates archived/quarantined files inside
/// managed roots before `Read`/`Edit`/`Write`/`Bash`/`Glob`/`Grep` touches them, and injects
/// rebuild recipes for cleaned reproducibles. Exits cleanly in <2ms on non-managed paths.
pub fn pre_tool_use_hook() -> anyhow::Result<()> {
    let mut input = String::new();
    let _ = std::io::stdin().take(256 * 1024).read_to_string(&mut input);
    if input.trim().is_empty() {
        return Ok(());
    }
    let Ok(e) = crate::engine::Engine::open("hook") else {
        return Ok(());
    };
    let out = handle_pre_tool_use(&e, &input);
    if out.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
        println!("{out}");
    }
    Ok(())
}

/// Pure testable core of the `PreToolUse` auto-hydration hook.
pub fn handle_pre_tool_use(e: &crate::engine::Engine, stdin_json: &str) -> Value {
    let roots = e.guard.roots();
    if roots.is_empty() {
        return json!({});
    }
    let Ok(msg) = serde_json::from_str::<Value>(stdin_json) else {
        return json!({});
    };
    let Some(tool_input) = msg.get("tool_input") else {
        return json!({});
    };
    let candidates = extract_candidate_paths(tool_input, roots);
    if candidates.is_empty() {
        return json!({});
    }

    let mut notes = Vec::<String>::new();
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let ctl = crate::backend::noop_ctl(&cancel);

    for p in candidates {
        let ps = p.to_string_lossy().to_string();
        // 1. Check archived/quarantined/evicted file artifacts matching this exact path.
        if e.cfg.mcp.allow_restore {
            let art = {
                let db = e.db();
                crate::archive::resolve(&db, &ps, None).ok()
            };
            if let Some(a) = art {
                if matches!(a.state.as_str(), "quarantined" | "evicted") {
                    match crate::restore::restore(e, &a.id, &crate::restore::Opts { dest: None, lease_minutes: 60, ctl: &ctl }) {
                        Ok(o) => {
                            notes.push(format!("auto-hydrated {} ({}, {} bytes, leased 60m)", o.path, o.method, o.bytes));
                        }
                        Err(err) => {
                            notes.push(format!("tierstore could not auto-hydrate {ps}: {err:#}"));
                        }
                    }
                }
            }
        }
        // 2. Check reproducible artifacts/dirs (quarantined -> restore; cleaned -> inject rebuild recipe).
        let repro_row: Option<(String, String, String, Option<String>)> = {
            let db = e.db();
            db.query_row("SELECT id, state, recipe, cleanup_id FROM reproducibles WHERE path=?1", [&ps], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .ok()
        };
        if let Some((rid, st, recipe, cleanup_id)) = repro_row {
            if st == "quarantined" {
                let res = if let Some(cid) = cleanup_id {
                    crate::archive::undo_clean(e, &cid).map(|_| ())
                } else {
                    crate::repro::regenerate(e, &rid, false, false, false, 60).map(|_| ())
                };
                match res {
                    Ok(()) => notes.push(format!("auto-restored quarantined reproducible {ps}")),
                    Err(err) => notes.push(format!("could not restore quarantined reproducible {ps}: {err:#}")),
                }
            } else if st == "cleaned" {
                notes.push(format!("reproducible output {ps} was cleaned locally; rebuild recipe: `{recipe}` (or call `regenerate_artifact`)"));
            }
        }
    }

    if notes.is_empty() {
        return json!({});
    }
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "additionalContext": format!("tierstore: {}", notes.join("; "))
        }
    })
}

/// Claude Code `PostToolUse` hook: silently refreshes zero-LLM content digests when agents
/// write/edit supported files inside managed roots so memory stays up to date immediately.
pub fn post_tool_use_hook() -> anyhow::Result<()> {
    let mut input = String::new();
    let _ = std::io::stdin().take(256 * 1024).read_to_string(&mut input);
    if input.trim().is_empty() {
        return Ok(());
    }
    let Ok(e) = crate::engine::Engine::open("hook") else {
        return Ok(());
    };
    let out = handle_post_tool_use(&e, &input);
    if out.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
        println!("{out}");
    }
    Ok(())
}

pub fn handle_post_tool_use(e: &crate::engine::Engine, stdin_json: &str) -> Value {
    let roots = e.guard.roots();
    if roots.is_empty() {
        return json!({});
    }
    let Ok(msg) = serde_json::from_str::<Value>(stdin_json) else {
        return json!({});
    };
    let Some(tool_input) = msg.get("tool_input") else {
        return json!({});
    };
    for p in extract_candidate_paths(tool_input, roots) {
        if p.is_file() {
            crate::inspect::inspect_best_effort(e, &p);
        }
    }
    json!({})
}

/// Claude Code `PreCompact` hook: injects compact workspace + pinned memory state before context
/// compaction so agents never lose awareness of cloud-only files, leases, or decisions.
pub fn pre_compact_hook() -> anyhow::Result<()> {
    let Ok(e) = crate::engine::Engine::open("hook") else {
        return Ok(());
    };
    let out = handle_pre_compact(&e, std::env::current_dir().ok().as_deref());
    if out.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
        println!("{out}");
    }
    Ok(())
}

pub fn handle_pre_compact(e: &crate::engine::Engine, cwd: Option<&Path>) -> Value {
    if e.guard.roots().is_empty() {
        return json!({});
    }
    let summary = crate::memory::compact_workspace_summary(e, cwd).unwrap_or_default();
    let leases: i64 = e.db().query_row("SELECT COUNT(*) FROM leases WHERE expires_at > ?1", [crate::util::now()], |r| r.get(0)).unwrap_or(0);
    let mems = crate::memory::list_memories(e, None, 5).unwrap_or_default();
    let mut lines = vec![summary, format!("Active leases: {leases}")];
    for m in mems {
        lines.push(format!("- [{}] {}: {}", m.kind, m.title, m.content.lines().next().unwrap_or("")));
    }
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreCompact",
            "additionalContext": lines.join("\n")
        }
    })
}

fn extract_candidate_paths(tool_input: &Value, roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut raw = Vec::<String>::new();
    for key in ["file_path", "path", "notebook_path"] {
        if let Some(s) = tool_input.get(key).and_then(|v| v.as_str()) {
            raw.push(s.to_string());
        }
    }
    if let Some(arr) = tool_input.get("paths").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                raw.push(s.to_string());
            }
        }
    }
    if let Some(cmd) = tool_input.get("command").and_then(|v| v.as_str()) {
        for tok in cmd.split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | ';' | '|' | '&' | '(' | ')' | '>' | '<')) {
            if tok.starts_with('/') {
                raw.push(tok.to_string());
            }
        }
    }
    let root_strs: Vec<String> = roots.iter().map(|r| r.to_string_lossy().to_string()).collect();
    let mut out = Vec::<PathBuf>::new();
    for s in raw {
        let p = Path::new(&s);
        if !p.is_absolute() {
            continue;
        }
        let matches_root = root_strs.iter().any(|r| s == *r || s.starts_with(&format!("{r}/")));
        if matches_root && !out.iter().any(|x| x == p) {
            out.push(p.to_path_buf());
        }
        if out.len() >= 16 {
            break;
        }
    }
    out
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
