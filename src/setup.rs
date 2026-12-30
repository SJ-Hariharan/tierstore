//! First-run / health checklist shared by `tier setup`, `tier doctor` and the UI.
//! Read-only: it inspects the installation and reports the next action for each item.

use crate::engine::Engine;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Classify a backend failure message so users can tell environment problems from product ones.
pub fn diagnose(msg: &str) -> (&'static str, &'static str) {
    let s = msg.to_ascii_lowercase();
    if s.contains("didn't find section in config file") || s.contains("not found in config") {
        ("missing_remote", "rclone has no remote with that name; check `rclone listremotes` and `tier backend set-rclone <remote>:<folder>`")
    } else if s.contains("invalid_grant")
        || s.contains("token expired")
        || s.contains("couldn't fetch token")
        || s.contains("unauthorized")
        || s.contains("401")
    {
        ("auth", "the Google sign-in for this remote expired or was revoked; run `rclone config reconnect <remote>:`")
    } else if s.contains("quota") || s.contains("insufficient storage") {
        ("quota", "Drive storage or the daily upload limit is exhausted; wait or free Drive space")
    } else if [
        "dial tcp",
        "no such host",
        "i/o timeout",
        "connection refused",
        "connection reset",
        "network is unreachable",
        "tls handshake",
        "proxyconnect",
        "operation not permitted",
        "context deadline exceeded",
        "temporary failure in name resolution",
        "nodename nor servname",
        "could not resolve",
        "allowed_domains",
        "network-outbound",
    ]
    .iter()
    .any(|k| s.contains(k))
    {
        ("network", "this machine could not reach Google (offline, VPN/proxy, firewall or a sandboxed shell); this is not a tierstore or Drive-account fault")
    } else if s.contains("rclone not found") || s.contains("spawn rclone") || s.contains("no such file or directory") {
        ("rclone_missing", "install rclone: `brew install rclone`")
    } else {
        ("unknown", "run `tier backend check` for the full message")
    }
}

/// Remove anything that looks like an OAuth secret from a provider message before it is shown or stored.
pub fn redact(msg: &str) -> String {
    let mut out = msg.to_string();
    for key in ["access_token", "refresh_token", "client_secret", "id_token", "token"] {
        let mut from = 0;
        while let Some(rel) = out[from..].find(key) {
            let k_end = from + rel + key.len();
            // skip separators: optional quote, ':' or '=', optional spaces/quote
            let bytes = out.as_bytes();
            let mut v = k_end;
            while v < bytes.len() && matches!(bytes[v], b'"' | b'\'') {
                v += 1;
            }
            if v >= bytes.len() || !matches!(bytes[v], b':' | b'=') {
                from = k_end;
                continue;
            }
            v += 1;
            while v < bytes.len() && matches!(bytes[v], b' ' | b'"' | b'\'' | b'{') {
                v += 1;
            }
            let mut end = v;
            while end < bytes.len() && !matches!(bytes[end], b'"' | b'\'' | b',' | b'}' | b'&' | b' ' | b'\n') {
                end += 1;
            }
            if end > v {
                out.replace_range(v..end, "[redacted]");
                from = v + "[redacted]".len();
            } else {
                from = k_end;
            }
        }
    }
    out
}

/// Last-known backend state from earlier checks (may be stale; never a live call).
pub fn last_known(e: &Engine) -> Value {
    let db = e.db();
    let parse = |k: &str| crate::db::kv_get(&db, k).ok().flatten().and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let now = crate::util::now();
    let age = |v: &Value| v["checked_at"].as_i64().map(|t| now - t);
    let check = parse("backend_check")
        .map(|v| json!({"ok": v["ok"], "category": v["category"], "backend": v["backend"], "checked_at": v["checked_at"], "age_s": age(&v)}));
    let cap = parse("cloud_status")
        .map(|v| json!({"available": v["available"], "backend": v["backend"], "checked_at": v["checked_at"], "age_s": age(&v), "free": v["free"]}));
    json!({"connectivity": check, "capacity": cap})
}

fn item(id: &str, label: &str, ok: Option<bool>, detail: impl Into<String>, action: Option<String>) -> Value {
    json!({"id": id, "label": label, "ok": ok, "detail": detail.into(), "action": action})
}

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let o = Command::new(cmd).args(args).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// `tier` found on PATH (first match), if any.
pub fn tier_on_path() -> Option<PathBuf> {
    std::env::var("PATH").ok()?.split(':').map(|d| Path::new(d).join("tier")).find(|p| p.is_file())
}

/// Remote names rclone knows (names only; never reads tokens).
pub fn rclone_remotes(rclone: &str, config: Option<&str>) -> Option<Vec<String>> {
    let mut c = Command::new(rclone);
    if let Some(cfg) = config {
        c.arg("--config").arg(cfg);
    }
    let o = c.arg("listremotes").output().ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).lines().map(|l| l.trim().trim_end_matches(':').to_string()).filter(|l| !l.is_empty()).collect())
}

/// Is a `tierstore` MCP server registered with Claude Code (user scope) / Codex?
pub fn agent_registrations(home: &Path) -> Value {
    let claude = std::fs::read(home.join(".claude.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v["mcpServers"][crate::brand::ID]["command"].as_str().map(String::from));
    let codex = std::fs::read_to_string(home.join(".codex/config.toml"))
        .ok()
        .and_then(|s| s.parse::<toml::Table>().ok())
        .and_then(|t| t.get("mcp_servers")?.get(crate::brand::ID)?.get("command")?.as_str().map(String::from));
    let antigravity = std::fs::read(home.join(".gemini/config/mcp_config.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v["mcpServers"][crate::brand::ID]["command"].as_str().map(String::from));
    json!({"claude": claude, "codex": codex, "antigravity": antigravity})
}

/// Full checklist. `check_backend` performs a live provider call (slow, needs network).
pub fn report(e: &Engine, check_backend: bool) -> Value {
    let home = crate::service::home().unwrap_or_default();
    let mut items = vec![];

    // tier on PATH
    let stable = crate::service::stable_install_path(&home);
    // launchd and GUI apps run with a minimal PATH that lacks ~/.local/bin, so the stable
    // install location counts as installed even when this process cannot see it on PATH.
    let found = tier_on_path().map(|p| (p, true)).or_else(|| stable.is_file().then(|| (stable.clone(), false)));
    match found {
        Some((p, on_path)) => {
            let v = crate::service::binary_version(&p).unwrap_or_else(|| "?".into());
            let same = v == crate::VERSION;
            items.push(item(
                "install",
                "tier installed on PATH",
                Some(same),
                format!("{} ({v}){}", p.display(), if on_path { "" } else { "; not on this process's PATH (normal for launchd/apps)" }),
                (!same).then(|| "update it: scripts/install.sh".to_string()),
            ));
        }
        None => items.push(item(
            "install",
            "tier installed on PATH",
            Some(false),
            "not found on PATH",
            Some(format!("run scripts/install.sh (installs {})", stable.display())),
        )),
    }

    // rclone + remotes (only relevant when not using native gdrive backend)
    let kind = e.cfg.backend.kind.as_str();
    let rclone = if kind == "gdrive" { None } else { crate::backend::rclone::find_rclone(e.cfg.backend.rclone_bin.as_deref()) };
    let remotes = rclone.as_deref().and_then(|r| rclone_remotes(r, e.cfg.backend.rclone_config.as_deref())).unwrap_or_default();
    if kind == "gdrive" {
        let auth_path = e.cfg.backend.gdrive_auth_path.as_deref().map(PathBuf::from).unwrap_or_else(|| e.data_dir.join("gdrive_auth.json"));
        let has_auth = auth_path.is_file();
        items.push(item(
            "gdrive_auth",
            "native Google Drive auth",
            Some(has_auth),
            if has_auth { format!("configured ({}, zero rclone needed)", auth_path.display()) } else { format!("missing {}", auth_path.display()) },
            (!has_auth).then(|| "tier backend use-gdrive --from-rclone tierstore-gdrive  (or `tier auth gdrive --client-id ... --client-secret ...`)".into()),
        ));
    } else {
        match &rclone {
            Some(r) => {
                let v = run(r, &["version"]).and_then(|s| s.lines().next().map(String::from)).unwrap_or_default();
                items.push(item(
                    "rclone",
                    "rclone available",
                    Some(true),
                    format!("{r} {v}; remotes: {}", if remotes.is_empty() { "none".into() } else { remotes.join(", ") }),
                    None,
                ));
            }
            None => items.push(item(
                "rclone",
                "rclone available",
                Some(false),
                "not found (optional; native `gdrive` backend needs no rclone)",
                Some("tier backend use-gdrive --from-rclone <name>  or  brew install rclone".into()),
            )),
        }
    }

    // backend configuration + connectivity
    let configured = match kind {
        "gdrive" => Some(format!("gdrive:{}", e.cfg.backend.gdrive_folder.as_deref().unwrap_or("tierstore"))),
        "rclone" => e.cfg.backend.remote.clone(),
        "local" => e.cfg.backend.path.clone(),
        _ => None,
    };
    let mut backend = json!({
        "kind": kind,
        "target": configured,
        "configured": configured.is_some() && kind != "none",
        "last_known": last_known(e),
        "verification": if check_backend { "requested" } else { "skipped" },
        "verified": null,
    });
    match (kind, &configured) {
        ("none", _) | (_, None) => {
            let act = match remotes.first() {
                Some(r) => format!("tier setup --remote {r}:tierstore"),
                None => "create an rclone remote (see `tier backend gdrive-setup`) or `tier backend set-local <dir>`".into(),
            };
            items.push(item("backend", "archive backend configured", Some(false), "no backend configured", Some(act)));
        }
        (_, Some(t)) => {
            let remote_name = t.split(':').next().unwrap_or("");
            if kind == "rclone" && !remotes.is_empty() && !remotes.iter().any(|r| r == remote_name) {
                items.push(item(
                    "backend",
                    "archive backend configured",
                    Some(false),
                    format!("{t}: rclone has no remote named `{remote_name}` (has: {})", remotes.join(", ")),
                    Some("tier setup --remote <name>:tierstore --replace-backend".into()),
                ));
            } else {
                items.push(item("backend", "archive backend configured", Some(true), format!("{kind} {t}"), None));
            }
            if check_backend {
                let t0 = std::time::Instant::now();
                let res = match &e.backend {
                    Some(b) => b.check().map_err(|x| format!("{x:#}")),
                    None => Err("backend failed to initialise".into()),
                };
                let ms = t0.elapsed().as_millis() as u64;
                let now = crate::util::now();
                let describe = e.backend.as_ref().map(|b| b.describe());
                match res {
                    Ok(()) => {
                        let _ = crate::transfer::probe_and_clear_cloud_block(e);
                        backend["verified"] = json!({"ok": true, "checked_at": now, "elapsed_ms": ms});
                        items.push(item("connectivity", "backend reachable (checked now)", Some(true), format!("reachable and authorised ({ms} ms)"), None));
                    }
                    Err(msg) => {
                        let msg = redact(&msg);
                        let (cat, hint) = diagnose(&msg);
                        backend["verified"] = json!({"ok": false, "category": cat, "message": msg, "checked_at": now, "elapsed_ms": ms});
                        items.push(item(
                            "connectivity",
                            "backend reachable (checked now)",
                            Some(false),
                            format!("{cat}: {}", msg.lines().last().unwrap_or("").chars().take(300).collect::<String>()),
                            Some(hint.to_string()),
                        ));
                    }
                }
                let rec = json!({"ok": backend["verified"]["ok"], "category": backend["verified"]["category"], "checked_at": now, "backend": describe});
                let _ = crate::db::kv_set(&e.db(), "backend_check", &rec.to_string());
            }
        }
    }
    backend["connectivity"] = backend["verified"].clone(); // compatibility with older UI/clients

    // roots
    let roots = e.guard.roots();
    items.push(item(
        "roots",
        "folders selected for management",
        Some(!roots.is_empty()),
        if roots.is_empty() {
            "none — tierstore touches nothing until you add a folder".to_string()
        } else {
            roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(", ")
        },
        roots.is_empty().then(|| "tier setup --root ~/Downloads   (repeatable; whole home directory is refused)".to_string()),
    ));

    // service
    let svc = crate::service::status(e).unwrap_or(json!({}));
    let problems: Vec<String> = svc["problems"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    let running = svc["daemon"]["running"].as_bool().unwrap_or(false);
    let installed = svc["installed"].as_bool().unwrap_or(false);
    let (ok, detail, act) = if !problems.is_empty() {
        (Some(false), problems.join("; "), Some("scripts/install.sh  (rebuilds, installs and restarts the service)".to_string()))
    } else if installed && running {
        (Some(true), format!("running, pid {}", svc["daemon"]["pid"]), None)
    } else if installed {
        (Some(false), "installed but not running".into(), Some("tier service restart; see daemon.log in the data dir".into()))
    } else if running {
        (Some(true), "daemon running in the foreground (not a login service)".into(), Some("optional: tier service install".into()))
    } else {
        (
            Some(false),
            "not installed (watcher, transfers and the UI only run while the daemon runs)".into(),
            Some("tier service install   (or `tier ui --start` for this session)".into()),
        )
    };
    items.push(item("service", "background service", ok, detail, act));

    // agents (optional)
    let agents = agent_registrations(&home);
    for (id, label, cmd) in [
        ("claude", "Claude Code MCP entry", "tier integrate claude-code"),
        ("codex", "Codex MCP entry", "tier integrate codex"),
        ("antigravity", "Antigravity MCP entry", "tier integrate antigravity"),
    ] {
        let cur = agents[id].as_str();
        items.push(item(
            &format!("agent_{id}"),
            label,
            cur.map(|_| true),
            cur.map(|c| format!("registered: {c}")).unwrap_or_else(|| "not registered (optional)".into()),
            cur.is_none().then(|| cmd.to_string()),
        ));
    }

    // disk
    let vols = crate::policy::volumes(e);
    for v in &vols {
        items.push(item(
            "disk",
            "free space on managed volume",
            Some(!v.under_pressure),
            format!("{} available (target ≥ {})", crate::util::human_bytes(v.avail), crate::util::human_bytes(v.min_free)),
            v.under_pressure.then(|| "tier plan   (review candidates; nothing moves until you approve)".to_string()),
        ));
    }

    // A live check that was asked for and failed blocks readiness; a skipped check does not
    // count as success either — `readiness` says which one the caller got.
    let mut required = vec!["install", "backend", "roots", "service"];
    if check_backend {
        required.push("connectivity");
    }
    let blocking: Vec<&str> = required
        .iter()
        .copied()
        .filter(|id| items.iter().find(|i| i["id"] == *id).map(|i| i["ok"] != json!(true)).unwrap_or(*id == "connectivity" && backend["configured"] == true))
        .collect();
    let ready = blocking.is_empty();
    let readiness = match (ready, check_backend) {
        (false, _) => "not_ready",
        (true, true) => "ready_verified",
        (true, false) => "ready_unverified",
    };
    let next = items.iter().find(|i| i["ok"] == json!(false) && i["action"].is_string()).map(|i| i["action"].clone());
    json!({"version": crate::VERSION, "data_dir": e.data_dir, "ready": ready, "readiness": readiness, "blocking": blocking,
           "next_action": next, "backend": backend, "items": items})
}

/// Refusal to replace a configured backend without explicit consent.
#[derive(Debug)]
pub struct BackendInUse(pub String);
impl std::fmt::Display for BackendInUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for BackendInUse {}

/// Point tierstore at an rclone remote. Refuses unknown remote names, and refuses to replace a
/// *different* configured backend unless `replace` is set (archives already made there stay there).
pub fn set_rclone_backend(e: &mut Engine, remote: &str, replace: bool) -> anyhow::Result<String> {
    anyhow::ensure!(crate::backend::rclone::valid_remote(remote), "remote must look like name:folder, e.g. tierstore-gdrive:tierstore");
    let rclone = crate::backend::rclone::find_rclone(e.cfg.backend.rclone_bin.as_deref())
        .ok_or_else(|| anyhow::anyhow!("rclone not found; run `brew install rclone`"))?;
    let name = remote.split(':').next().unwrap_or("");
    let known = rclone_remotes(&rclone, e.cfg.backend.rclone_config.as_deref()).unwrap_or_default();
    anyhow::ensure!(
        known.iter().any(|k| k == name),
        "rclone has no remote named `{name}` (has: {}). Create it first (`tier backend gdrive-setup`).",
        if known.is_empty() { "none".into() } else { known.join(", ") }
    );
    if e.cfg.backend.kind == "rclone" && e.cfg.backend.remote.as_deref() == Some(remote) {
        return Ok(format!("backend already {remote} (unchanged)"));
    }
    if e.cfg.backend.kind != "none" && !replace {
        let archived: i64 = e.db().query_row("SELECT COUNT(*) FROM objects", [], |r| r.get(0)).unwrap_or(0);
        return Err(anyhow::Error::new(BackendInUse(format!(
            "a different backend is already configured ({} {}; {archived} archived object(s) there). Pass replace to switch; existing archives stay where they are.",
            e.cfg.backend.kind,
            e.cfg.backend.remote.clone().or(e.cfg.backend.path.clone()).unwrap_or_default()
        ))));
    }
    let mut c = e.cfg.clone();
    c.backend = crate::config::BackendConfig {
        kind: "rclone".into(),
        remote: Some(remote.to_string()),
        rclone_bin: e.cfg.backend.rclone_bin.clone(),
        rclone_config: e.cfg.backend.rclone_config.clone(),
        ..Default::default()
    };
    e.set_config(c)?;
    Ok(format!("backend set to {remote}"))
}
