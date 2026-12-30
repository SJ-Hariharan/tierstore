//! Agent identity and scopes.
//!
//! Each agent client (Claude Code, Codex, Antigravity, …) can get its own token from
//! `tier agents add <name>`. The MCP server reads it from `TIERSTORE_AGENT_TOKEN`; only the
//! token's BLAKE3 is stored. A session without a token gets `mcp.default_scopes`; an invalid or
//! revoked token gets nothing (fail closed).
//!
//! Scopes are direct capabilities:
//!   read     — status, usage, search, plans, journal (never changes files)
//!   reserve  — announce space needs (reservations)
//!   lease    — protect paths from eviction while in use (leases, pins)
//!   restore  — bring archived files back (verified, never overwrites)
//!   propose  — ask for archive/evict; executed only when a policy rule or a person approves
//!   archive  — queue archival directly (also needs mcp.allow_archive)
//!   evict    — evict directly (also needs mcp.allow_evict; quarantine + grace period still apply)

use crate::engine::Engine;
use crate::util::now;
use anyhow::{bail, Context, Result};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;

pub const SCOPES: &[&str] = &["read", "reserve", "lease", "propose", "archive", "evict", "restore", "annotate", "regenerate"];

#[derive(Debug, Clone, Serialize)]
pub struct Identity {
    /// Journal actor: `agent:<id>` for a token, `mcp:<client>` without one.
    pub actor: String,
    pub agent: Option<String>,
    pub scopes: Vec<String>,
    /// Set when a token was presented but is not valid: every call is refused.
    pub invalid_token: Option<String>,
}

impl Identity {
    pub fn has(&self, scope: &str) -> bool {
        self.invalid_token.is_none() && self.scopes.iter().any(|s| s == scope)
    }

    /// Error (permission_denied for agents) unless the scope is held.
    pub fn require(&self, scope: &str) -> Result<()> {
        if let Some(why) = &self.invalid_token {
            return Err(crate::agent::denied(format!("{why}; ask the user for a new token (`tier agents add <name>`)")));
        }
        if !self.has(scope) {
            return Err(crate::agent::denied(format!(
                "this agent ({}) lacks the `{scope}` scope; the user can grant it with `tier agents scopes {} <scopes>`",
                self.actor,
                self.agent.as_deref().unwrap_or("<name>")
            )));
        }
        Ok(())
    }
}

/// True when `actor` represents an external coding agent / MCP client rather than the local user or daemon.
pub fn is_agent_actor(actor: &str) -> bool {
    actor == "mcp" || actor.starts_with("agent:") || actor.starts_with("mcp:")
}

fn hash(token: &str) -> String {
    blake3::hash(token.as_bytes()).to_hex().to_string()
}

pub fn parse_scopes(s: &str) -> Result<Vec<String>> {
    let mut v: Vec<String> = vec![];
    for x in s.split(',').map(str::trim).filter(|x| !x.is_empty()) {
        anyhow::ensure!(SCOPES.contains(&x), "unknown scope {x:?} (known: {})", SCOPES.join(", "));
        if !v.iter().any(|y| y == x) {
            v.push(x.to_string());
        }
    }
    Ok(v)
}

fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 48 && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Create (or rotate) an agent's token. The token is returned once and never stored.
pub fn add(e: &Engine, name: &str, scopes: &[String], note: Option<&str>) -> Result<String> {
    anyhow::ensure!(valid_name(name), "agent name: letters, digits, '-', '_' or '.', at most 48");
    let mut raw = [0u8; 24];
    getrandom::getrandom(&mut raw).map_err(|x| anyhow::anyhow!("random: {x}"))?;
    let token = format!("tsk_{}", hex::encode(raw));
    let db = e.db();
    db.execute(
        "INSERT INTO agents(id, token_hash, scopes, note, created_at) VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT(id) DO UPDATE SET token_hash=excluded.token_hash, scopes=excluded.scopes, note=excluded.note, created_at=excluded.created_at, revoked_at=NULL",
        params![name, hash(&token), serde_json::to_string(scopes)?, note, now()],
    )?;
    crate::journal::log(&db, &e.actor, "agent_token_issued", None, None, serde_json::json!({"agent": name, "scopes": scopes}))?;
    Ok(token)
}

pub fn set_scopes(e: &Engine, name: &str, scopes: &[String]) -> Result<()> {
    let db = e.db();
    let n = db.execute("UPDATE agents SET scopes=?1 WHERE id=?2 AND revoked_at IS NULL", params![serde_json::to_string(scopes)?, name])?;
    anyhow::ensure!(n == 1, "no active agent named {name}");
    crate::journal::log(&db, &e.actor, "agent_scopes_changed", None, None, serde_json::json!({"agent": name, "scopes": scopes}))?;
    Ok(())
}

pub fn revoke(e: &Engine, name: &str) -> Result<()> {
    let db = e.db();
    let n = db.execute("UPDATE agents SET revoked_at=?1 WHERE id=?2 AND revoked_at IS NULL", params![now(), name])?;
    anyhow::ensure!(n == 1, "no active agent named {name}");
    crate::journal::log(&db, &e.actor, "agent_token_revoked", None, None, serde_json::json!({"agent": name}))?;
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct AgentRow {
    pub id: String,
    pub scopes: Vec<String>,
    pub note: Option<String>,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
    pub last_seen_at: Option<i64>,
}

pub fn list(e: &Engine) -> Result<Vec<AgentRow>> {
    let db = e.db();
    let mut st = db.prepare("SELECT id, scopes, note, created_at, revoked_at, last_seen_at FROM agents ORDER BY id")?;
    let v = st
        .query_map([], |r| {
            let sc: String = r.get(1)?;
            Ok(AgentRow {
                id: r.get(0)?,
                scopes: serde_json::from_str(&sc).unwrap_or_default(),
                note: r.get(2)?,
                created_at: r.get(3)?,
                revoked_at: r.get(4)?,
                last_seen_at: r.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(v)
}

/// Resolve the identity of an MCP session: by token if one is given, else the defaults.
pub fn identify(e: &Engine, token: Option<&str>, client: &str) -> Result<Identity> {
    match token.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => {
            let row: Option<(String, String, Option<i64>)> = e
                .db()
                .query_row("SELECT id, scopes, revoked_at FROM agents WHERE token_hash=?1", [hash(t)], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;
            match row {
                Some((id, sc, None)) => {
                    let _ = e.db().execute("UPDATE agents SET last_seen_at=?1 WHERE id=?2", params![now(), id]);
                    Ok(Identity { actor: format!("agent:{id}"), agent: Some(id), scopes: serde_json::from_str(&sc).unwrap_or_default(), invalid_token: None })
                }
                Some((id, _, Some(_))) => Ok(Identity {
                    actor: format!("agent:{id}"),
                    agent: Some(id.clone()),
                    scopes: vec![],
                    invalid_token: Some(format!("the token for agent {id} was revoked")),
                }),
                None => Ok(Identity { actor: format!("mcp:{client}"), agent: None, scopes: vec![], invalid_token: Some("unknown agent token".into()) }),
            }
        }
        None if e.cfg.mcp.require_token => Ok(Identity {
            actor: format!("mcp:{client}"),
            agent: None,
            scopes: vec![],
            invalid_token: Some("this installation requires an agent token (mcp.require_token)".into()),
        }),
        None => Ok(Identity { actor: format!("mcp:{client}"), agent: None, scopes: e.cfg.mcp.default_scopes.clone(), invalid_token: None }),
    }
}

/// The scope a tool needs (None: a tool that checks scopes itself, per argument).
pub fn tool_scope(tool: &str) -> Result<Option<&'static str>> {
    Ok(match tool {
        "storage_status"
        | "storage_scan"
        | "storage_plan"
        | "find_artifacts"
        | "artifact_info"
        | "transfer_status"
        | "list_transfers"
        | "list_archives"
        | "storage_policy_status"
        | "disk_usage"
        | "space_report"
        | "cold_candidates"
        | "drive_usage"
        | "path_state"
        | "list_proposals"
        | "proposal_status"
        | "my_journal"
        | "project_context"
        | "explain_path"
        | "optimize_project"
        | "list_reproducibles"
        | "storage_history"
        | "recall"
        | "inspect_artifact" => Some("read"),
        "reserve_storage" | "release_storage" => Some("reserve"),
        "acquire_lease" | "release_lease" | "pin_artifact" | "unpin_artifact" => Some("lease"),
        "retrieve_file" | "retrieve_project" | "undo_eviction" => Some("restore"),
        "ensure_local" => Some("restore"),        // and lease, checked in the tool
        "regenerate_artifact" => Some("restore"), // and regenerate when execute=true
        "annotate_path" | "register_reproducible" | "remember" | "forget" => Some("annotate"),
        "propose_action" => Some("propose"),
        "archive_file" | "archive_project" => Some("archive"),
        "evict_file" => Some("evict"),
        "project_preflight" => None,
        other => bail!("no scope mapping for tool {other}"),
    })
}

/// Token from the environment of the MCP server process.
/// The coding agent whose shell this process runs in, if any (Claude Code sets `CLAUDECODE`,
/// Codex sets `CODEX_THREAD_ID` / `CODEX_TOOL_CALL_ID`, Antigravity sets `ANTIGRAVITY_AGENT`).
/// Used to refuse person-only CLI decisions (approve, loosen policy, purge) when an agent runs `tier` itself.
/// A speed bump against a well-meaning agent, not a security boundary: any process running as
/// the user can do what the user can (docs/SECURITY.md).
pub fn agent_shell() -> Option<&'static str> {
    let set = |k: &str| std::env::var_os(k).map(|v| !v.is_empty()).unwrap_or(false);
    if set("CLAUDECODE") {
        Some("Claude Code")
    } else if set("CODEX_THREAD_ID") || set("CODEX_TOOL_CALL_ID") {
        Some("Codex")
    } else if set("ANTIGRAVITY_AGENT") {
        Some("Antigravity")
    } else {
        None
    }
}

pub fn env_token() -> Option<String> {
    std::env::var("TIERSTORE_AGENT_TOKEN").ok().filter(|t| !t.trim().is_empty())
}

pub fn require_valid_name(n: &str) -> Result<()> {
    anyhow::ensure!(valid_name(n), "invalid agent name");
    Ok(())
}

/// Masks a token for display: `tsk_ab12…ef90`.
pub fn mask(token: &str) -> String {
    if token.len() < 12 {
        return "****".into();
    }
    format!("{}…{}", &token[..8], &token[token.len() - 4..])
}

pub fn agent_exists(e: &Engine, name: &str) -> Result<bool> {
    let n: i64 = e.db().query_row("SELECT COUNT(*) FROM agents WHERE id=?1 AND revoked_at IS NULL", [name], |r| r.get(0)).context("agents table")?;
    Ok(n > 0)
}
