//! `tier integrate <client>` and the integration checks in `tier doctor`.
//!
//! For each client (Claude Code, Codex, Antigravity) this writes two things:
//!   1. the MCP server entry in the client's own config file, merged in place: only the
//!      `tierstore` entry changes; comments, key order and every other entry are preserved, and
//!      the result is re-parsed and compared semantically before it is written;
//!   2. a short instruction block (Claude Code skill file; a marked block in Codex's and
//!      Antigravity's global AGENTS.md).
//!
//! Nothing is written without `apply`. Every file is backed up first (data dir
//! `integrations/backups/`), written atomically, and refused if it changed while we worked.
//! Agent tokens are shown masked in every diff and never logged.
//!
//! Config locations (checked against the official docs on 2026-12-11):
//!   Claude Code: user-scope MCP servers in `~/.claude.json` under top-level `mcpServers`
//!                (code.claude.com/docs/en/mcp); skills in `~/.claude/skills/<name>/SKILL.md`.
//!   Codex:       `[mcp_servers.<name>]` in `$CODEX_HOME/config.toml` (default `~/.codex`);
//!                global instructions `$CODEX_HOME/AGENTS.md` (AGENTS.override.md wins if present).
//!   Antigravity: `~/.gemini/config/mcp_config.json` under `mcpServers` (antigravity.google/docs/mcp);
//!                global rules `~/.gemini/AGENTS.md` (antigravity.google/docs/rules).

use crate::brand;
use crate::engine::Engine;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub const CLIENTS: &[&str] = &["claude-code", "codex", "antigravity"];

pub fn normalize(client: &str) -> Result<&'static str> {
    Ok(match client {
        "claude-code" | "claude" => "claude-code",
        "codex" => "codex",
        "antigravity" | "agy" | "gemini" => "antigravity",
        "generic" | "neon" => "generic",
        other => bail!("unknown client {other:?} (claude-code | codex | antigravity | generic)"),
    })
}

struct Locs {
    mcp: PathBuf,
    instructions: PathBuf,
    /// true: the instruction file is ours alone (skill); false: a marked block in a shared file.
    own_file: bool,
}

fn locs(client: &str, home: &Path) -> Locs {
    match client {
        "claude-code" => Locs { mcp: home.join(".claude.json"), instructions: home.join(".claude/skills").join(brand::ID).join("SKILL.md"), own_file: true },
        "codex" => {
            let ch =
                std::env::var_os("CODEX_HOME").map(PathBuf::from).filter(|p| p.is_absolute() && p.starts_with(home)).unwrap_or_else(|| home.join(".codex"));
            Locs { mcp: ch.join("config.toml"), instructions: ch.join("AGENTS.md"), own_file: false }
        }
        _ => Locs { mcp: home.join(".gemini/config/mcp_config.json"), instructions: home.join(".gemini/AGENTS.md"), own_file: false },
    }
}

#[derive(Debug, Clone, Default)]
pub struct IntegrateOpts {
    pub apply: bool,
    pub remove: bool,
    /// Do not put an agent token in the entry (the session gets mcp.default_scopes).
    pub no_token: bool,
    /// Scopes for a newly issued token (default: mcp.default_scopes).
    pub scopes: Option<Vec<String>>,
    /// Write the instruction block (default true).
    pub skip_instructions: bool,
    /// Also install the Claude Code SessionStart hook into ~/.claude/settings.json.
    pub hook: bool,
    /// Override HOME (tests, or configuring another account's files you own).
    pub home: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct Change {
    pub path: String,
    /// mcp_entry | instructions
    pub what: String,
    /// create | update | remove | unchanged
    pub action: String,
    /// Unified-style diff, tokens masked.
    pub diff: String,
    pub backup: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct IntegrationPlan {
    pub client: String,
    pub command: String,
    /// keep | new | none | revoked
    pub token: String,
    pub agent_id: Option<String>,
    pub scopes: Vec<String>,
    pub applied: bool,
    pub changes: Vec<Change>,
    pub notes: Vec<String>,
}

const PLACEHOLDER: &str = "tsk_<issued-on-apply>";

fn marker_begin() -> String {
    format!("<!-- {}:begin (managed by `{} integrate`; edit outside these markers) -->", brand::ID, brand::BIN)
}
fn marker_end() -> String {
    format!("<!-- {}:end -->", brand::ID)
}

/// The MCP entry as JSON (Claude Code / Antigravity shapes).
fn json_entry(client: &str, exe: &str, token: Option<&str>) -> Value {
    let mut v = match client {
        "claude-code" => json!({"type": "stdio", "command": exe, "args": ["mcp"]}),
        _ => json!({"command": exe, "args": ["mcp"], "timeoutSeconds": 900}),
    };
    if let Some(t) = token {
        v["env"] = json!({ brand::TOKEN_ENV: t });
    }
    v
}

fn add_claude_hook(before: &str, exe: &str) -> Result<String> {
    let mut root: Value =
        if before.trim().is_empty() { json!({}) } else { serde_json::from_str(before).context("~/.claude/settings.json is not valid JSON; fix it first")? };
    let obj = root.as_object_mut().context("settings.json root must be an object")?;
    let hooks = obj.entry("hooks").or_insert_with(|| json!({})).as_object_mut().context("settings.json hooks must be an object")?;

    let ss_arr = hooks.entry("SessionStart").or_insert_with(|| json!([])).as_array_mut().context("hooks.SessionStart must be an array")?;
    let ss_cmd = format!("{exe} hook session-start");
    let has_ss =
        ss_arr.iter().any(|entry| entry["hooks"].as_array().map(|hs| hs.iter().any(|h| h["command"].as_str() == Some(ss_cmd.as_str()))).unwrap_or(false));
    if !has_ss {
        ss_arr.push(json!({"hooks": [{"type": "command", "command": ss_cmd}]}));
    }

    let ptu_arr = hooks.entry("PreToolUse").or_insert_with(|| json!([])).as_array_mut().context("hooks.PreToolUse must be an array")?;
    let ptu_cmd = format!("{exe} hook pre-tool-use");
    let has_ptu =
        ptu_arr.iter().any(|entry| entry["hooks"].as_array().map(|hs| hs.iter().any(|h| h["command"].as_str() == Some(ptu_cmd.as_str()))).unwrap_or(false));
    if !has_ptu {
        ptu_arr.push(json!({"matcher": "Read|Edit|Write|MultiEdit|Bash|Glob|Grep", "hooks": [{"type": "command", "command": ptu_cmd}]}));
    }

    let post_arr = hooks.entry("PostToolUse").or_insert_with(|| json!([])).as_array_mut().context("hooks.PostToolUse must be an array")?;
    let post_cmd = format!("{exe} hook post-tool-use");
    let has_post =
        post_arr.iter().any(|entry| entry["hooks"].as_array().map(|hs| hs.iter().any(|h| h["command"].as_str() == Some(post_cmd.as_str()))).unwrap_or(false));
    if !has_post {
        post_arr.push(json!({"matcher": "Write|Edit|MultiEdit", "hooks": [{"type": "command", "command": post_cmd}]}));
    }

    let pc_arr = hooks.entry("PreCompact").or_insert_with(|| json!([])).as_array_mut().context("hooks.PreCompact must be an array")?;
    let pc_cmd = format!("{exe} hook pre-compact");
    let has_pc =
        pc_arr.iter().any(|entry| entry["hooks"].as_array().map(|hs| hs.iter().any(|h| h["command"].as_str() == Some(pc_cmd.as_str()))).unwrap_or(false));
    if !has_pc {
        pc_arr.push(json!({"hooks": [{"type": "command", "command": pc_cmd}]}));
    }

    Ok(serde_json::to_string_pretty(&root)? + "\n")
}

fn remove_claude_hook(before: &str, exe: &str) -> Result<String> {
    if before.trim().is_empty() {
        return Ok(before.to_string());
    }
    let mut root: Value = serde_json::from_str(before).context("~/.claude/settings.json is not valid JSON")?;
    let ss_cmd = format!("{exe} hook session-start");
    let ptu_cmd = format!("{exe} hook pre-tool-use");
    let post_cmd = format!("{exe} hook post-tool-use");
    let pc_cmd = format!("{exe} hook pre-compact");
    let is_ours = |h: &Value| {
        h["command"]
            .as_str()
            .map(|c| {
                c == ss_cmd
                    || c == ptu_cmd
                    || c == post_cmd
                    || c == pc_cmd
                    || c.ends_with(" hook session-start")
                    || c.ends_with(" hook pre-tool-use")
                    || c.ends_with(" hook post-tool-use")
                    || c.ends_with(" hook pre-compact")
            })
            .unwrap_or(false)
    };
    for hook_name in ["SessionStart", "PreToolUse", "PostToolUse", "PreCompact"] {
        if let Some(arr) = root.get_mut("hooks").and_then(|h| h.get_mut(hook_name)).and_then(|s| s.as_array_mut()) {
            for entry in arr.iter_mut() {
                if let Some(hs) = entry.get_mut("hooks").and_then(|x| x.as_array_mut()) {
                    hs.retain(|h| !is_ours(h));
                }
            }
            arr.retain(|entry| entry["hooks"].as_array().map(|hs| !hs.is_empty()).unwrap_or(true));
        }
    }
    Ok(serde_json::to_string_pretty(&root)? + "\n")
}

fn read_opt(p: &Path) -> Result<Option<String>> {
    match std::fs::read(p) {
        Ok(b) => Ok(Some(String::from_utf8(b).with_context(|| format!("{} is not UTF-8", p.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
    }
}

/// The token currently configured for this client, if any.
fn current_token(client: &str, text: Option<&str>) -> Option<String> {
    let t = text?;
    let v = match client {
        "codex" => {
            let tb: toml::Table = t.parse().ok()?;
            let s = tb.get("mcp_servers")?.get(brand::ID)?.get("env")?.get(brand::TOKEN_ENV)?.as_str()?.to_string();
            return Some(s);
        }
        _ => serde_json::from_str::<Value>(t).ok()?,
    };
    v["mcpServers"][brand::ID]["env"][brand::TOKEN_ENV].as_str().map(String::from)
}

pub fn integrate(e: &Engine, client: &str, o: &IntegrateOpts) -> Result<IntegrationPlan> {
    let client = normalize(client)?;
    let exe = crate::integrations::agent_exe();
    if client == "generic" {
        let scopes = o.scopes.clone().unwrap_or_else(|| e.cfg.mcp.default_scopes.clone());
        let (tok_state, tok_val) = if o.no_token || o.remove {
            ("none".to_string(), None)
        } else if o.apply {
            ("new".to_string(), Some(crate::access::add(e, "generic", &scopes, Some("generic/Neon MCP client"))?))
        } else {
            ("new".to_string(), Some(PLACEHOLDER.to_string()))
        };
        let snippet = serde_json::to_string_pretty(&json!({"mcpServers": {brand::ID: json_entry("generic", &exe, tok_val.as_deref())}}))?;
        return Ok(IntegrationPlan {
            client: "generic".into(),
            command: format!("{exe} mcp"),
            token: tok_state,
            agent_id: (!o.no_token && !o.remove).then(|| "generic".into()),
            scopes,
            applied: o.apply,
            changes: vec![],
            notes: vec![
                format!("Add this MCP entry to your client (e.g. Neon, Cursor, Windsurf):\n{snippet}"),
                format!("Paste `{} integrate --instructions` into your client's system/workspace instructions.", brand::BIN),
            ],
        });
    }
    let home = match &o.home {
        Some(h) => h.clone(),
        None => crate::service::home()?,
    };
    let l = locs(client, &home);
    let mut notes = vec![];
    let mcp_before = read_opt(&l.mcp)?;

    // Token: keep a valid token already configured for this client; otherwise issue one on apply.
    let agent_id = client.to_string();
    let existing = current_token(client, mcp_before.as_deref());
    let valid = existing
        .as_deref()
        .and_then(|t| crate::access::identify(e, Some(t), client).ok())
        .filter(|i| i.invalid_token.is_none() && i.agent.as_deref() == Some(client));
    let scopes = o.scopes.clone().unwrap_or_else(|| e.cfg.mcp.default_scopes.clone());
    let (token_state, token): (String, Option<String>) = if o.remove || o.no_token {
        (if o.remove && valid.is_some() { "revoked" } else { "none" }.into(), None)
    } else if let (Some(t), Some(_)) = (&existing, &valid) {
        ("keep".into(), Some(t.clone()))
    } else {
        ("new".into(), Some(PLACEHOLDER.to_string()))
    };
    let shown_scopes = match (&token_state[..], &valid) {
        ("keep", Some(i)) => i.scopes.clone(),
        ("new", _) => scopes.clone(),
        _ => e.cfg.mcp.default_scopes.clone(),
    };

    // 1. MCP entry
    let entry_after = |tok: Option<&str>| -> Result<Option<String>> {
        if o.remove {
            return match &mcp_before {
                None => Ok(None),
                Some(t) => Ok(Some(remove_entry(client, t)?)),
            };
        }
        Ok(Some(set_entry(client, mcp_before.as_deref(), &exe, tok)?))
    };
    let preview = entry_after(token.as_deref())?;
    let mut changes = vec![plan_change(&l.mcp, "mcp_entry", mcp_before.as_deref(), preview.as_deref(), o.remove)];

    // 2. Instructions
    let instr_before = read_opt(&l.instructions)?;
    let instr_after = if o.skip_instructions {
        instr_before.clone()
    } else if l.own_file {
        if let Some(b) = &instr_before {
            anyhow::ensure!(
                b.contains(&marker_begin()),
                "{} exists and was not written by `{} integrate`; move it away first",
                l.instructions.display(),
                brand::BIN
            );
        }
        if o.remove {
            None
        } else {
            Some(skill_file())
        }
    } else {
        let t = instr_before.clone().unwrap_or_default();
        let nt = if o.remove { strip_block(&t) } else { put_block(&t, &crate::integrations::agent_instructions()) };
        if instr_before.is_none() && nt.trim().is_empty() {
            None
        } else {
            Some(nt)
        }
    };
    changes.push(plan_change(&l.instructions, "instructions", instr_before.as_deref(), instr_after.as_deref(), o.remove));
    let hook_path = home.join(".claude/settings.json");
    let hook_before = if client == "claude-code" { read_opt(&hook_path)? } else { None };
    let hook_after = if client == "claude-code" && (o.hook || o.remove) {
        if o.remove {
            hook_before.as_deref().map(|t| remove_claude_hook(t, &exe)).transpose()?
        } else {
            Some(add_claude_hook(hook_before.as_deref().unwrap_or(""), &exe)?)
        }
    } else {
        hook_before.clone()
    };
    if client == "claude-code" && (o.hook || hook_before != hook_after) {
        changes.push(plan_change(&hook_path, "session_start_hook", hook_before.as_deref(), hook_after.as_deref(), o.remove));
    }
    if client == "codex" && l.instructions.with_file_name("AGENTS.override.md").exists() {
        notes.push("AGENTS.override.md exists next to AGENTS.md: Codex reads the override instead; add the block there yourself".into());
    }
    if client == "claude-code" {
        notes.push("Claude Code also rewrites ~/.claude.json while running; quit open Claude Code sessions before --apply (the write is refused if the file changes meanwhile)".into());
    }
    if client == "antigravity" {
        notes.push("Antigravity's docs do not say whether config edits reload automatically: restart Antigravity or use its MCP manager's refresh".into());
    }
    notes.push(format!("restart {} sessions to load the change", client));

    let mut plan = IntegrationPlan {
        client: client.into(),
        command: format!("{exe} mcp"),
        token: token_state.clone(),
        agent_id: (token_state != "none").then_some(agent_id.clone()),
        scopes: shown_scopes,
        applied: false,
        changes,
        notes,
    };
    if !o.apply || plan.changes.iter().all(|c| c.action == "unchanged") {
        plan.applied = o.apply;
        return Ok(plan);
    }

    // Apply: issue the token first (so a written entry is never left with a placeholder).
    let real_token = match token_state.as_str() {
        "new" => Some(crate::access::add(e, &agent_id, &scopes, Some(&format!("{client} via {} integrate", brand::BIN)))?),
        "keep" => token,
        _ => None,
    };
    let mcp_after = entry_after(real_token.as_deref())?;
    let backups = backup_dir(e);
    for (path, before, after, idx, secret) in [
        (&l.mcp, &mcp_before, &mcp_after, 0usize, true),
        (&l.instructions, &instr_before, &instr_after, 1usize, false),
        (&hook_path, &hook_before, &hook_after, 2usize, false),
    ] {
        if idx == 2 && idx >= plan.changes.len() {
            continue;
        }
        if before == after {
            continue;
        }
        if let Some(b) = before {
            let name = format!(
                "{}-{}-{}-{}",
                crate::util::now(),
                &crate::util::rand_id()[..8],
                client,
                path.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default()
            );
            std::fs::create_dir_all(&backups)?;
            let bp = backups.join(name);
            write_private(&bp, b.as_bytes())?;
            plan.changes[idx].backup = Some(bp.to_string_lossy().into());
        }
        match after {
            Some(a) => write_atomic(path, before.as_deref(), a.as_bytes(), secret)?,
            None => {
                // Only our own skill file is ever removed; config files are edited, never deleted.
                if idx == 1 && l.own_file {
                    std::fs::remove_file(path)?;
                    let _ = std::fs::remove_dir(path.parent().unwrap_or(path));
                }
            }
        }
    }
    if o.remove && token_state == "revoked" {
        let _ = crate::access::revoke(e, &agent_id);
    }
    crate::journal::log(
        &e.db(),
        &e.actor,
        if o.remove { "integration_removed" } else { "integration_applied" },
        Some(&l.mcp.to_string_lossy()),
        None,
        json!({"client": client, "token": token_state, "backups": plan.changes.iter().filter_map(|c| c.backup.clone()).collect::<Vec<_>>()}),
    )?;
    plan.applied = true;
    Ok(plan)
}

fn backup_dir(e: &Engine) -> PathBuf {
    e.data_dir.join("integrations/backups")
}

fn plan_change(path: &Path, what: &str, before: Option<&str>, after: Option<&str>, remove: bool) -> Change {
    let action = match (before, after) {
        (a, b) if a == b => "unchanged",
        (None, Some(_)) => "create",
        (Some(_), None) => "remove",
        _ if remove => "remove",
        _ => "update",
    };
    Change {
        path: path.to_string_lossy().into(),
        what: what.into(),
        action: action.into(),
        diff: diff(before.unwrap_or(""), after.unwrap_or("")),
        backup: None,
    }
}

fn write_private(p: &Path, b: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(p).with_context(|| format!("write {}", p.display()))?;
    f.write_all(b)?;
    f.sync_all()?;
    Ok(())
}

/// Write `bytes` to `p` via a temp file + rename, refusing if `p` no longer has `expected`.
fn write_atomic(p: &Path, expected: Option<&str>, bytes: &[u8], secret: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = p.parent().context("no parent dir")?;
    std::fs::create_dir_all(dir)?;
    let mode = std::fs::metadata(p).map(|m| m.permissions().mode() & 0o7777).unwrap_or(if secret { 0o600 } else { 0o644 });
    let tmp = dir.join(format!(".{}.{}-tmp-{}", p.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default(), brand::ID, std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    write_private(&tmp, bytes)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(if secret { mode & 0o700 } else { mode }))?;
    let now = read_opt(p)?;
    if now.as_deref() != expected {
        let _ = std::fs::remove_file(&tmp);
        bail!("{} changed while {} was editing it; nothing written, try again", p.display(), brand::BIN);
    }
    std::fs::rename(&tmp, p).with_context(|| format!("replace {}", p.display()))?;
    Ok(())
}

// ---------- MCP entry editing ----------

fn set_entry(client: &str, before: Option<&str>, exe: &str, token: Option<&str>) -> Result<String> {
    if client == "codex" {
        return set_toml(before.unwrap_or(""), exe, token);
    }
    let want = json_entry(client, exe, token);
    let text = before.unwrap_or("");
    let out =
        if text.trim().is_empty() { serde_json::to_string_pretty(&json!({"mcpServers": {brand::ID: want}}))? + "\n" } else { json_splice(text, Some(&want))? };
    check_json_change(text, &out, Some(&want))?;
    Ok(out)
}

fn remove_entry(client: &str, before: &str) -> Result<String> {
    if client == "codex" {
        let mut doc: toml_edit::DocumentMut = before.parse().context("config.toml does not parse")?;
        if let Some(t) = doc.get_mut("mcp_servers").and_then(|t| t.as_table_like_mut()) {
            t.remove(brand::ID);
        }
        return Ok(doc.to_string());
    }
    if before.trim().is_empty() {
        return Ok(before.to_string());
    }
    let out = json_splice(before, None)?;
    check_json_change(before, &out, None)?;
    Ok(out)
}

fn set_toml(before: &str, exe: &str, token: Option<&str>) -> Result<String> {
    use toml_edit::{value, Array, DocumentMut, InlineTable, Item, Table};
    let mut doc: DocumentMut = before.parse().context("config.toml does not parse; fix it first")?;
    if doc.get("mcp_servers").is_none() {
        let mut t = Table::new();
        t.set_implicit(true);
        doc.insert("mcp_servers", Item::Table(t));
    }
    let servers = doc["mcp_servers"].as_table_mut().context("mcp_servers is not a table")?;
    let mut t = Table::new();
    t.insert("command", value(exe));
    let mut args = Array::new();
    args.push("mcp");
    t.insert("args", value(args));
    t.insert("startup_timeout_sec", value(20));
    t.insert("tool_timeout_sec", value(900));
    if let Some(tok) = token {
        let mut env = InlineTable::new();
        env.insert(brand::TOKEN_ENV, tok.into());
        t.insert("env", value(env));
    }
    servers.insert(brand::ID, Item::Table(t));
    let out = doc.to_string();
    // Semantic check: everything but our entry is identical.
    let mut a: toml::Table = if before.trim().is_empty() { toml::Table::new() } else { before.parse()? };
    let mut b: toml::Table = out.parse().context("edited config.toml does not parse")?;
    for x in [&mut a, &mut b] {
        if let Some(toml::Value::Table(s)) = x.get_mut("mcp_servers") {
            s.remove(brand::ID);
            if s.is_empty() {
                x.remove("mcp_servers");
            }
        }
    }
    anyhow::ensure!(a == b, "internal error: editing config.toml would change other settings; nothing written");
    Ok(out)
}

fn check_json_change(before: &str, after: &str, want: Option<&Value>) -> Result<()> {
    let strip = |s: &str| -> Result<Value> {
        let mut v: Value = if s.trim().is_empty() { json!({}) } else { serde_json::from_str(s)? };
        if let Some(m) = v.get_mut("mcpServers").and_then(|m| m.as_object_mut()) {
            m.remove(brand::ID);
            if m.is_empty() {
                v.as_object_mut().map(|o| o.remove("mcpServers"));
            }
        }
        Ok(v)
    };
    let a = strip(before).context("existing config is not valid JSON; fix it first")?;
    let b = strip(after).context("internal error: edited config is not valid JSON")?;
    anyhow::ensure!(a == b, "internal error: the edit would change other settings; nothing written");
    let got: Value = serde_json::from_str(after)?;
    match want {
        Some(w) => anyhow::ensure!(&got["mcpServers"][brand::ID] == w, "internal error: entry not written as expected"),
        None => anyhow::ensure!(got["mcpServers"].get(brand::ID).is_none(), "internal error: entry not removed"),
    }
    Ok(())
}

/// Members of the JSON object starting at `open` ('{'): (key, key_start, value_start, value_end).
/// (key, key_start, value_start, value_end)
type Member = (String, usize, usize, usize);

fn members(s: &[u8], open: usize) -> Result<(Vec<Member>, usize)> {
    anyhow::ensure!(s.get(open) == Some(&b'{'), "expected an object");
    let mut i = open + 1;
    let mut out = vec![];
    loop {
        i = skip_ws(s, i);
        match s.get(i) {
            Some(b'}') => return Ok((out, i)),
            Some(b',') => {
                i += 1;
                continue;
            }
            Some(b'"') => {
                let ks = i;
                let ke = skip_string(s, i)?;
                let key: String = serde_json::from_slice(&s[ks..ke])?;
                i = skip_ws(s, ke);
                anyhow::ensure!(s.get(i) == Some(&b':'), "expected ':'");
                let vs = skip_ws(s, i + 1);
                let ve = skip_value(s, vs)?;
                out.push((key, ks, vs, ve));
                i = ve;
            }
            _ => bail!("malformed JSON object"),
        }
    }
}

fn skip_ws(s: &[u8], mut i: usize) -> usize {
    while i < s.len() && s[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn skip_string(s: &[u8], i: usize) -> Result<usize> {
    let mut j = i + 1;
    while j < s.len() {
        match s[j] {
            b'\\' => j += 2,
            b'"' => return Ok(j + 1),
            _ => j += 1,
        }
    }
    bail!("unterminated string")
}

fn skip_value(s: &[u8], i: usize) -> Result<usize> {
    match s.get(i) {
        Some(b'"') => skip_string(s, i),
        Some(b'{') | Some(b'[') => {
            let mut depth = 0i32;
            let mut j = i;
            while j < s.len() {
                match s[j] {
                    b'"' => {
                        j = skip_string(s, j)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Ok(j + 1);
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            bail!("unterminated value")
        }
        Some(_) => {
            let mut j = i;
            while j < s.len() && !matches!(s[j], b',' | b'}' | b']') && !s[j].is_ascii_whitespace() {
                j += 1;
            }
            Ok(j)
        }
        None => bail!("unexpected end"),
    }
}

fn indent_of(s: &[u8], pos: usize) -> String {
    let ls = s[..pos].iter().rposition(|&c| c == b'\n').map(|p| p + 1).unwrap_or(0);
    s[ls..pos].iter().take_while(|c| **c == b' ' || **c == b'\t').map(|&c| c as char).collect()
}

fn pretty_at(v: &Value, indent: &str) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default().replace('\n', &format!("\n{indent}"))
}

/// Set (Some) or remove (None) `mcpServers.<id>` by editing only that span of the text.
fn json_splice(text: &str, want: Option<&Value>) -> Result<String> {
    let s = text.as_bytes();
    let open = skip_ws(s, 0);
    let (top, top_close) = members(s, open)?;
    let unit = {
        let i = top.first().map(|m| indent_of(s, m.1)).unwrap_or_else(|| "  ".into());
        if i.is_empty() {
            "  ".to_string()
        } else {
            i
        }
    };
    let Some(&(_, _, svs, sve)) = top.iter().find(|m| m.0 == "mcpServers") else {
        let Some(w) = want else { return Ok(text.to_string()) };
        let block = format!("\"mcpServers\": {{\n{unit}{unit}\"{}\": {}\n{unit}}}", brand::ID, pretty_at(w, &format!("{unit}{unit}")));
        return Ok(insert_member(text, &top, top_close, &block, &unit));
    };
    anyhow::ensure!(s[svs] == b'{', "mcpServers is not an object");
    let (srv, srv_close) = members(s, svs)?;
    let inner = srv
        .first()
        .map(|m| indent_of(s, m.1))
        .unwrap_or_else(|| format!("{}{unit}", indent_of(s, top.iter().find(|m| m.0 == "mcpServers").map(|m| m.1).unwrap_or(0))));
    let _ = sve;
    match (srv.iter().position(|m| m.0 == brand::ID), want) {
        (Some(k), Some(w)) => {
            let m = &srv[k];
            Ok(format!("{}{}{}", &text[..m.2], pretty_at(w, &inner), &text[m.3..]))
        }
        (Some(k), None) => {
            // Remove the member and one adjoining comma.
            let m = &srv[k];
            let (a, b) = if k + 1 < srv.len() {
                (m.1, srv[k + 1].1)
            } else if k > 0 {
                (srv[k - 1].3, m.3)
            } else {
                (skip_ws(s, svs + 1), m.3)
            };
            let mut out = format!("{}{}", &text[..a], &text[b..]);
            if srv.len() == 1 {
                // `{\n    \n  }` → `{}`
                let close_rel = srv_close - (b - a);
                let between = &out[svs + 1..close_rel];
                if between.trim().is_empty() {
                    out = format!("{}{}", &out[..svs + 1], &out[close_rel..]);
                }
            }
            Ok(out)
        }
        (None, Some(w)) => {
            let member = format!("\"{}\": {}", brand::ID, pretty_at(w, &inner));
            Ok(insert_member(text, &srv, srv_close, &member, &inner))
        }
        (None, None) => Ok(text.to_string()),
    }
}

/// Insert a member before the closing brace at `close`, after the last existing member.
fn insert_member(text: &str, ms: &[Member], close: usize, member: &str, indent: &str) -> String {
    match ms.last() {
        Some(last) => format!("{},\n{indent}{member}{}", &text[..last.3], &text[last.3..]),
        None => {
            let outer = indent_of(text.as_bytes(), close);
            let _ = outer;
            format!("{}\n{indent}{member}\n{}", &text[..close], &text[close..])
        }
    }
}

// ---------- instruction blocks ----------

fn put_block(text: &str, body: &str) -> String {
    let block = format!("{}\n{}\n{}\n", marker_begin(), body.trim_end(), marker_end());
    let (b, e) = (marker_begin(), marker_end());
    if let (Some(i), Some(j)) = (text.find(&b), text.find(&e)) {
        if j > i {
            let end = j + e.len();
            let end = if text[end..].starts_with('\n') { end + 1 } else { end };
            return format!("{}{}{}", &text[..i], block, &text[end..]);
        }
    }
    if text.is_empty() {
        block
    } else if text.ends_with("\n\n") {
        format!("{text}{block}")
    } else if text.ends_with('\n') {
        format!("{text}\n{block}")
    } else {
        format!("{text}\n\n{block}")
    }
}

fn strip_block(text: &str) -> String {
    let (b, e) = (marker_begin(), marker_end());
    match (text.find(&b), text.find(&e)) {
        (Some(i), Some(j)) if j > i => {
            let end = j + e.len();
            let end = if text[end..].starts_with('\n') { end + 1 } else { end };
            let head = text[..i].trim_end_matches('\n');
            let tail = text[end..].trim_start_matches('\n');
            if head.is_empty() {
                tail.to_string()
            } else if tail.is_empty() {
                format!("{head}\n")
            } else {
                format!("{head}\n\n{tail}")
            }
        }
        _ => text.to_string(),
    }
}

fn skill_file() -> String {
    format!(
        "---\nname: {id}\ndescription: Local disk space on this Mac is managed by {p}. Use when starting work in a project, before reading files that may have been archived or evicted, before large downloads or builds, when disk space is low, or when a file seems missing.\n---\n{m}\n\n{body}\n{e}\n",
        id = brand::ID,
        p = brand::PRODUCT,
        m = marker_begin(),
        body = crate::integrations::agent_instructions().trim_end(),
        e = marker_end()
    )
}

// ---------- diff and masking ----------

/// Mask agent tokens (`tsk_` + hex) in text shown to people.
pub fn mask(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("tsk_") {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 4..];
        let n = tail.bytes().take_while(|c| c.is_ascii_hexdigit() || *c == b'<' || *c == b'>' || *c == b'-' || c.is_ascii_lowercase()).count();
        out.push_str(&crate::access::mask(&rest[i..i + 4 + n]));
        rest = &tail[n..];
    }
    out.push_str(rest);
    out
}

/// A compact diff: common prefix and suffix lines are elided, with 3 lines of context.
pub fn diff(a: &str, b: &str) -> String {
    if a == b {
        return String::new();
    }
    let x: Vec<&str> = a.lines().collect();
    let y: Vec<&str> = b.lines().collect();
    let mut p = 0;
    while p < x.len() && p < y.len() && x[p] == y[p] {
        p += 1;
    }
    let mut q = 0;
    while q < x.len() - p && q < y.len() - p && x[x.len() - 1 - q] == y[y.len() - 1 - q] {
        q += 1;
    }
    let ctx = 3;
    let mut out = vec![format!("@@ line {} @@", p.saturating_sub(ctx) + 1)];
    for l in &x[p.saturating_sub(ctx)..p] {
        out.push(format!("  {l}"));
    }
    for l in &x[p..x.len() - q] {
        out.push(format!("- {l}"));
    }
    for l in &y[p..y.len() - q] {
        out.push(format!("+ {l}"));
    }
    for l in x[x.len() - q..].iter().take(ctx) {
        out.push(format!("  {l}"));
    }
    mask(&out.join("\n"))
}

// ---------- doctor: end-to-end check ----------

/// Check one client's integration end to end: config entry, command, MCP handshake, tool list,
/// identity (token valid, scopes), instructions installed.
pub fn check(client: &str, home: Option<&Path>) -> Result<Value> {
    let client = normalize(client)?;
    let home = match home {
        Some(h) => h.to_path_buf(),
        None => crate::service::home()?,
    };
    let l = locs(client, &home);
    let text = read_opt(&l.mcp)?;
    let entry: Option<Value> = match (client, text.as_deref()) {
        (_, None) => None,
        ("codex", Some(t)) => {
            let tb: toml::Table = t.parse().context("config.toml does not parse")?;
            tb.get("mcp_servers").and_then(|s| s.get(brand::ID)).map(|v| serde_json::to_value(v).unwrap_or(Value::Null))
        }
        (_, Some(t)) => serde_json::from_str::<Value>(t).ok().and_then(|v| v["mcpServers"].get(brand::ID).cloned()),
    };
    let instr = read_opt(&l.instructions)?.map(|t| t.contains(&marker_begin())).unwrap_or(false);
    let mut r = json!({"client": client, "config": l.mcp, "entry": entry.is_some(), "instructions": instr, "instructions_path": l.instructions});
    let Some(entry) = entry else {
        r["ok"] = json!(false);
        r["next_action"] = json!(format!("{} integrate {client} --apply", brand::BIN));
        return Ok(r);
    };
    let cmd = entry["command"].as_str().unwrap_or("").to_string();
    let args: Vec<String> = entry["args"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    r["command"] = json!(cmd);
    let current = crate::integrations::agent_exe();
    if cmd != current {
        r["warning"] = json!(format!("entry runs {cmd}, the current install is {current}: re-run `{} integrate {client} --apply`", brand::BIN));
    }
    let mut env: Vec<(String, String)> = vec![];
    if let Some(m) = entry["env"].as_object() {
        for (k, v) in m {
            if let Some(v) = v.as_str() {
                env.push((k.clone(), v.to_string()));
            }
        }
    }
    match handshake(&cmd, &args, &env) {
        Ok(h) => {
            let ok = h["tools"].as_u64().unwrap_or(0) > 0 && h["identity_ok"] == true;
            r["handshake"] = h;
            r["ok"] = json!(ok && instr);
            if !instr {
                r["next_action"] = json!(format!("{} integrate {client} --apply (instructions missing)", brand::BIN));
            }
        }
        Err(err) => {
            r["ok"] = json!(false);
            r["handshake"] = json!({"error": mask(&format!("{err:#}"))});
        }
    }
    Ok(r)
}

/// Launch the configured server like the client would and speak MCP to it.
fn handshake(cmd: &str, args: &[String], env: &[(String, String)]) -> Result<Value> {
    anyhow::ensure!(Path::new(cmd).is_file(), "command not found: {cmd}");
    let mut c = Command::new(cmd);
    c.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    for (k, v) in env {
        c.env(k, v);
    }
    let mut child = c.spawn().with_context(|| format!("start {cmd}"))?;
    let mut stdin = child.stdin.take().context("stdin")?;
    let stdout = child.stdout.take().context("stdout")?;
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let t0 = std::time::Instant::now();
    let ask = |stdin: &mut std::process::ChildStdin, id: i64, method: &str, params: Value| -> Result<Value> {
        writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        stdin.flush()?;
        loop {
            let l = rx.recv_timeout(Duration::from_secs(20)).map_err(|_| anyhow::anyhow!("no answer to {method} within 20 s"))?;
            let v: Value = serde_json::from_str(&l).with_context(|| "server wrote a non-JSON line to stdout")?;
            if v["id"] == id {
                return Ok(v);
            }
        }
    };
    let res = (|| -> Result<Value> {
        let init = ask(
            &mut stdin,
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": format!("{}-doctor", brand::ID), "version": crate::VERSION}}),
        )?;
        let pv = init["result"]["protocolVersion"].clone();
        writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        let tl = ask(&mut stdin, 2, "tools/list", json!({}))?;
        let n = tl["result"]["tools"].as_array().map(|a| a.len()).unwrap_or(0);
        let who = ask(&mut stdin, 3, "tools/call", json!({"name": "my_journal", "arguments": {"limit": 1}}))?;
        let ident_ok = who["result"]["isError"] == false;
        let actor = who["result"]["structuredContent"]["actor"].clone();
        let err = who["result"]["structuredContent"]["error"]["message"].clone();
        Ok(json!({"protocol_version": pv, "server": init["result"]["serverInfo"], "tools": n, "identity_ok": ident_ok, "actor": actor,
                  "identity_error": err, "elapsed_ms": t0.elapsed().as_millis() as u64}))
    })();
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    res
}
