//! Agent-facing helpers: structured, actionable errors and the project preflight.

use crate::archive::{self, Artifact};
use crate::backend::{self, ErrKind};
use crate::engine::Engine;
use anyhow::Result;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;

/// An operation an agent may not perform under the current policy.
#[derive(Debug)]
pub struct Denied(pub String);
impl std::fmt::Display for Denied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "permission denied: {}", self.0)
    }
}
impl std::error::Error for Denied {}

pub fn denied(msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(Denied(msg.into()))
}

/// Map any engine error to `{code, message, next_action}` so agents can react without parsing prose.
pub fn error_info(err: &anyhow::Error) -> Value {
    let msg = format!("{err:#}");
    let lower = msg.to_ascii_lowercase();
    let (code, next) = if err.chain().any(|c| c.downcast_ref::<Denied>().is_some()) {
        ("permission_denied", "ask the user; only they can change this policy or perform this action in the tierstore CLI/app")
    } else if err.chain().any(|c| c.downcast_ref::<crate::setup::BackendInUse>().is_some()) {
        ("backend_in_use", "ask the user; replacing the backend needs their explicit consent (archives already made stay on the old backend)")
    } else if crate::restore::is_conflict(err) {
        ("conflict", "a different file exists at the destination: pass `destination` (another path inside a managed root) or ask the user")
    } else if err.chain().any(|c| c.downcast_ref::<crate::restore::NoSpace>().is_some()) {
        ("insufficient_space", "tell the user; they can free space with `tier reclaim` or `tier plan`. Do not delete files yourself")
    } else if let Some(k) = backend::kind_of(err) {
        match k {
            ErrKind::Transient => ("offline", "the cloud backend is unreachable (network, VPN, or sandbox); retry later; local files are unaffected"),
            ErrKind::Auth => ("auth", "the cloud sign-in expired; the user must run `rclone config reconnect <remote>:`"),
            ErrKind::Quota => ("quota", "cloud storage or daily upload quota is exhausted; tell the user"),
            ErrKind::NotFound => ("remote_missing", "the cloud copy is missing; tell the user (run `tier verify`)"),
            ErrKind::Corrupt => ("remote_corrupt", "the cloud copy failed verification; tell the user (run `tier verify`)"),
            ErrKind::Cancelled => ("cancelled", "the transfer was cancelled; retry if still needed"),
            ErrKind::Fatal => ("backend_error", "tell the user; see `tier doctor`"),
        }
    } else if lower.contains("protected") || lower.contains("looks like a private key") {
        ("protected_path", "tierstore never touches protected paths (credentials, keys, .env, .git); choose another file")
    } else if lower.contains("outside managed roots") || lower.contains("not a managed root") || lower.contains("managed root itself") {
        ("outside_roots", "only folders the user added are managed; ask the user to run `tier setup --root <dir>` if this should be managed")
    } else if lower.contains("no backend configured") || lower.contains("backend failed to initialise") {
        ("no_backend", "the user must configure a backend: `tier setup --remote <remote>:tierstore`")
    } else if lower.contains("no archived artifact")
        || lower.contains("no such artifact")
        || lower.contains("no such transfer")
        || lower.contains("no such file")
    {
        ("not_found", "search with find_artifacts first")
    } else if lower.contains("pinned or leased") || lower.contains("already") && lower.contains("queued") {
        ("busy", "another operation holds this file; check list_transfers and retry later")
    } else if lower.contains("argument") || lower.contains("must be") || lower.contains("invalid") || lower.contains("required") {
        ("invalid_arguments", "fix the arguments per the tool's input schema")
    } else {
        ("error", "see message")
    };
    json!({"code": code, "message": msg, "next_action": next})
}

/// Where the content of an artifact is right now, from the agent's point of view.
pub fn availability(a: &Artifact) -> &'static str {
    match a.state.as_str() {
        "archived" | "restored" | "queued" | "uploading" | "remote_verified" => "on_disk",
        "quarantined" => "quarantined_local",
        "evicted" => "cloud_only",
        "missing_remote" | "corrupt_remote" => "unavailable",
        _ => "unknown",
    }
}

#[derive(Debug, Serialize)]
pub struct Preflight {
    pub path: String,
    pub disk_avail: u64,
    pub min_free_target: u64,
    pub reserved_by_others: u64,
    /// Files under `path` whose bytes are not on disk now (evicted or only in local quarantine).
    pub needs_restore: Vec<Value>,
    pub needs_restore_bytes: u64,
    /// Bytes that would actually be downloaded (quarantined files come back by a local rename).
    pub download_bytes: u64,
    pub fits: bool,
    pub cloud_reachable: Option<bool>,
    pub restored: Vec<Value>,
    pub problems: Vec<Value>,
    pub reservation: Option<crate::policy::Reservation>,
    pub next_steps: Vec<String>,
}

/// Before working in a project: what is archived there, does it fit, and (optionally) restore
/// it with a lease and reserve build space. Never evicts or deletes.
pub fn preflight(e: &Engine, dir: &Path, restore: bool, lease_minutes: u64, reserve_bytes: u64, check_cloud: bool) -> Result<Preflight> {
    let (full, _) = e.guard.check_destination(&dir.join(".tierstore-preflight"))?;
    let dir = full.parent().unwrap_or(dir).to_path_buf();
    let arts = crate::restore::artifacts_under(e, &dir)?;
    let vol = crate::fsutil::volume_space(&dir)?;
    let reserved = crate::policy::reserved_bytes(e)?;
    // A different file now at an archived file's path: restoring there would be a conflict.
    let occupied = |a: &archive::Artifact| std::fs::symlink_metadata(&a.path).is_ok();
    let needs: Vec<Value> = arts
        .iter()
        .map(|a| json!({"artifact_id": a.id, "path": a.path, "size": a.size, "availability": availability(a), "state": a.state, "path_occupied": occupied(a)}))
        .collect();
    let conflicts = arts.iter().filter(|a| occupied(a)).count();
    let needs_bytes: u64 = arts.iter().map(|a| a.size).sum();
    let download: u64 = arts.iter().filter(|a| a.state != archive::state::QUARANTINED).map(|a| a.size).sum();
    let need_total = download.saturating_add(reserve_bytes).saturating_add(crate::restore::RESTORE_MARGIN);
    let fits = vol.avail >= need_total.saturating_add(reserved);
    let cloud = (check_cloud && download > 0).then(|| e.backend.as_ref().map(|b| b.check().is_ok()).unwrap_or(false));
    let mut p = Preflight {
        path: dir.to_string_lossy().to_string(),
        disk_avail: vol.avail,
        min_free_target: e.cfg.budgets.min_free_bytes,
        reserved_by_others: reserved,
        needs_restore: needs,
        needs_restore_bytes: needs_bytes,
        download_bytes: download,
        fits,
        cloud_reachable: cloud,
        restored: vec![],
        problems: vec![],
        reservation: None,
        next_steps: vec![],
    };
    if reserve_bytes > 0 {
        p.reservation = Some(crate::policy::reserve(e, reserve_bytes, Some(&p.path), 120)?);
    }
    if restore && !arts.is_empty() {
        if !e.cfg.mcp.allow_restore && crate::access::is_agent_actor(&e.actor) {
            return Err(denied("restore through MCP is disabled (mcp.allow_restore = false)"));
        }
        let rep = crate::restore::restore_many(e, &arts, lease_minutes);
        p.restored = rep.restored.iter().map(|o| json!({"path": o.path, "method": o.method, "bytes": o.bytes})).collect();
        for c in rep.conflicts.iter().chain(rep.failed.iter()) {
            p.problems.push(json!({"message": c}));
        }
    }
    if conflicts > 0 && !restore {
        p.next_steps.push(format!(
            "{conflicts} archived file(s) have a different file at their original path; restoring them there is a conflict (ask the user, or retrieve_file with another destination)"
        ));
    }
    if !p.needs_restore.is_empty() && !restore {
        p.next_steps.push(format!("restore the {} archived file(s) first (project_preflight with restore=true, or retrieve_file)", p.needs_restore.len()));
    }
    if !fits {
        p.next_steps.push("not enough free space for this work: tell the user (they can run `tier reclaim` / `tier plan`)".into());
    }
    if cloud == Some(false) {
        p.next_steps.push("the cloud backend is unreachable right now; archived files cannot be downloaded until it is".into());
    }
    if lease_minutes > 0 && !p.restored.is_empty() {
        p.next_steps.push("restored files are leased; call release_lease when done (or let the lease expire)".into());
    }
    if p.reservation.is_some() {
        p.next_steps.push("release the reservation with release_storage when the build finishes".into());
    }
    if p.next_steps.is_empty() {
        p.next_steps.push("ready: everything under this path is on disk".into());
    }
    Ok(p)
}
