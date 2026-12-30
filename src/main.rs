use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use tierstore::util::human_bytes as hb;
use tierstore::{archive, backend, plan, policy, recovery, restore, scan, transfer, Engine};

#[derive(Parser)]
#[command(name = "tier", version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("TIER_GIT"), ")"), about = "Local-first storage manager: verified cloud archival, safe eviction, on-demand restore.")]
struct Cli {
    /// Machine-readable JSON output
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Configure the storage backend
    Backend {
        #[command(subcommand)]
        op: BackendOp,
    },
    /// Authenticate directly with cloud providers (no rclone)
    Auth {
        #[command(subcommand)]
        op: AuthOp,
    },
    /// Manage the directories tierstore is allowed to touch
    Roots {
        #[command(subcommand)]
        op: RootsOp,
    },
    /// Scan managed roots and classify files (read-only)
    Scan {
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Overview: disk, archive, transfers, cloud
    Status,
    /// List scanned files (largest first)
    Ls {
        #[arg(long)]
        category: Option<String>,
        #[arg(long)]
        action: Option<String>,
        #[arg(short, long)]
        query: Option<String>,
        #[arg(long, default_value_t = 30)]
        limit: i64,
    },
    /// Categories with logical and allocated sizes
    Categories,
    /// Duplicate content (hashes size-colliding files)
    Dupes,
    /// Detected projects with git safety state
    Projects,
    /// Dry-run optimisation plan; `plan execute` runs approved items
    Plan {
        #[command(subcommand)]
        op: Option<PlanOp>,
        #[arg(long)]
        no_dedupe: bool,
        #[arg(long, default_value_t = 40)]
        limit: usize,
    },
    /// Queue files for verified archival (local copies kept unless --evict)
    Archive {
        paths: Vec<PathBuf>,
        /// Evict (quarantine, then purge) after the cloud copy is verified
        #[arg(long)]
        evict: bool,
        /// Process the queue now and wait for completion
        #[arg(long)]
        wait: bool,
    },
    /// Evict an archived file now (moves to quarantine after all safety checks)
    Evict {
        target: String,
        #[arg(long)]
        yes: bool,
    },
    /// Remove quarantined data whose grace period has passed
    Purge {
        /// Ignore the grace period
        #[arg(long)]
        now: bool,
        #[arg(long)]
        yes: bool,
    },
    /// Clean a regenerable directory (node_modules, target, venv…) into quarantine
    Clean {
        #[command(subcommand)]
        op: CleanOp,
    },
    /// Search archived files
    Find {
        query: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: i64,
    },
    /// Show an archived file and its versions
    Info {
        target: String,
    },
    /// Restore an archived file (verified, never overwrites)
    Restore {
        target: String,
        #[arg(long)]
        to: Option<PathBuf>,
        #[arg(long)]
        version: Option<i64>,
        /// Protect the restored file from eviction for N minutes
        #[arg(long, default_value_t = 0)]
        lease: u64,
        /// If a different file is at the destination, restore next to it as "name (restored).ext"
        #[arg(long)]
        keep_both: bool,
    },
    /// Restore every evicted file under a directory/project
    RestoreDir {
        /// A directory inside a managed root, or a project name as shown by `tier projects`
        dir: PathBuf,
        #[arg(long, default_value_t = 0)]
        lease: u64,
    },
    Pin {
        target: String,
    },
    Unpin {
        target: String,
    },
    Lease {
        #[command(subcommand)]
        op: LeaseOp,
    },
    /// Show and control transfers
    Transfers {
        #[command(subcommand)]
        op: Option<TransferOp>,
    },
    /// Re-verify archived objects by full read-back
    Verify {
        target: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Recover interrupted operations; optionally rebuild the registry from cloud manifests
    Recover {
        #[arg(long)]
        rebuild: bool,
        /// Move a corrupt database aside and rebuild from manifests
        #[arg(long)]
        fresh_db: bool,
    },
    /// Show or change configuration
    Policy {
        #[command(subcommand)]
        op: PolicyOp,
    },
    /// Audit log
    Journal {
        #[arg(long, default_value_t = 50)]
        limit: i64,
        /// Only this actor (e.g. agent:claude-code, mcp:codex, daemon, cli)
        #[arg(long)]
        actor: Option<String>,
    },
    /// Agent tokens and scopes (read, reserve, lease, propose, archive, evict, restore)
    Agents {
        #[command(subcommand)]
        op: AgentOp,
    },
    /// Proposals waiting for you (agents propose; you approve or reject)
    Approvals {
        /// Show every state, not only pending
        #[arg(long)]
        all: bool,
    },
    /// Approve a pending proposal: it runs as the proposing agent (quarantine + grace apply)
    Approve {
        id: String,
        /// Wait for queued archival to finish (uploads, verification, eviction)
        #[arg(long)]
        wait: bool,
    },
    /// Reject a pending proposal
    Reject {
        id: String,
    },
    /// Undo an eviction: put the file back at its original path (verified, never overwrites)
    Undo {
        target: String,
    },
    /// Where a path's bytes are now (on disk, quarantine, cloud) and what to do next
    Where {
        paths: Vec<PathBuf>,
    },
    /// Run the background daemon (watcher, transfers, policies, UI)
    Daemon {
        #[arg(long)]
        no_ui: bool,
        #[arg(long, default_value_t = 47821)]
        port: u16,
    },
    /// Print the desktop UI link (the daemon serves it). `--start` starts the daemon if needed.
    Ui {
        /// Start a background daemon for this login session if none is running
        #[arg(long)]
        start: bool,
        /// Open the link in the default browser
        #[arg(long)]
        open: bool,
    },
    /// Guided setup: checks every prerequisite and applies only the changes you pass as flags
    Setup {
        /// Add a folder to manage (repeatable). Your home directory itself is refused.
        #[arg(long = "root")]
        roots: Vec<PathBuf>,
        /// Use this rclone remote and folder, e.g. tierstore-gdrive:tierstore
        #[arg(long)]
        remote: Option<String>,
        /// Allow --remote to replace a different, already configured backend
        #[arg(long)]
        replace_backend: bool,
        /// Install (or refresh) the launchd service
        #[arg(long)]
        service: bool,
        /// Skip the live connectivity check
        #[arg(long)]
        offline: bool,
    },
    /// MCP server on stdio (for Claude Code, Codex, Antigravity…)
    Mcp,
    /// Agent hooks
    Hook {
        #[command(subcommand)]
        op: HookOp,
    },
    /// Print agent configuration snippets (does not modify any agent config)
    Integrations,
    /// Connect an agent: MCP entry (with its own token) + instruction block. Shows the diff;
    /// writes only with --apply (backups first). Clients: claude-code | codex | antigravity
    Integrate {
        client: Option<String>,
        #[arg(long)]
        apply: bool,
        /// Remove the entry and instruction block (and revoke the client's token)
        #[arg(long)]
        remove: bool,
        /// No agent token in the entry (the session gets mcp.default_scopes)
        #[arg(long)]
        no_token: bool,
        /// Scopes for a newly issued token, comma-separated
        #[arg(long)]
        scopes: Option<String>,
        /// Use this directory as HOME (testing, or a sandbox account)
        #[arg(long)]
        home: Option<PathBuf>,
        /// Do not write the instruction block
        #[arg(long)]
        no_instructions: bool,
        /// Print the instruction block and exit
        #[arg(long)]
        instructions: bool,
        /// Also merge the SessionStart hook into ~/.claude/settings.json (claude-code only)
        #[arg(long)]
        hook: bool,
        /// Check the integration end to end (MCP handshake, tools, identity)
        #[arg(long)]
        check: bool,
    },
    /// Project storage continuity summary (local vs cloud vs reproducible vs recent decisions)
    Context {
        dir: PathBuf,
    },
    /// Explain classification, scoring, annotations, reproducibility, and history for a path
    Explain {
        path: PathBuf,
    },
    /// Annotate importance, sensitivity, provenance, dependencies, or tags for a path or project
    Annotate {
        path: PathBuf,
        #[arg(long = "type", default_value = "file")]
        target_type: String,
        #[arg(long)]
        importance: Option<String>,
        #[arg(long)]
        sensitivity: Option<String>,
        #[arg(long)]
        provenance: Option<String>,
        #[arg(long)]
        summary: Option<String>,
        #[arg(long = "depends-on")]
        depends_on: Vec<PathBuf>,
        #[arg(long)]
        tag: Vec<String>,
    },
    /// Manage reproducible artifacts and safe regeneration recipes
    Repro {
        #[command(subcommand)]
        op: ReproOp,
    },
    /// Operational alerts (expired cloud auth, exhausted quota, pressure warnings)
    Alerts {
        #[arg(long)]
        all: bool,
    },
    /// Before working in a project: what is archived there, does it fit, optionally restore + reserve
    Preflight {
        dir: PathBuf,
        /// Restore files that are not on disk
        #[arg(long)]
        restore: bool,
        /// Lease restored files for N minutes
        #[arg(long, default_value_t = 0)]
        lease: u64,
        /// Reserve local space for a build, e.g. 20G
        #[arg(long)]
        reserve: Option<String>,
    },
    /// launchd service (macOS)
    Service {
        #[command(subcommand)]
        op: ServiceOp,
    },
    /// Diagnose the installation, including each agent integration (MCP handshake)
    Doctor {
        /// Use this directory as HOME for the integration checks
        #[arg(long)]
        home: Option<PathBuf>,
    },
    /// Stop every automatic action (archive, eviction, purge) and all transfers
    Pause {
        #[arg(long)]
        reason: Option<String>,
    },
    /// Resume automatic actions and transfers
    Resume,
    /// Coldest files (size × idle time): what automation would move first
    Cold {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Regenerable caches outside the managed roots, with their own cleanup commands (never touched)
    Caches,
    /// Free space now: review quarantined items, then delete them locally with --yes
    Reclaim {
        /// Only these artifact/cleanup ids (default: everything in quarantine)
        #[arg(long = "id")]
        ids: Vec<String>,
        #[arg(long)]
        yes: bool,
    },
    /// Enable, disable, or inspect autonomous 3-zone storage policies
    Auto {
        #[command(subcommand)]
        op: AutoOp,
    },
    /// Store a persistent cross-agent memory indexed with SQLite FTS5 BM25
    Remember {
        #[arg(long, default_value = "note")]
        kind: String,
        #[arg(long)]
        project: Option<PathBuf>,
        #[arg(long = "tag")]
        tags: Vec<String>,
        #[arg(long = "path")]
        paths: Vec<PathBuf>,
        #[arg(long)]
        pinned: bool,
        #[arg(long)]
        supersedes: Option<String>,
        #[arg(long = "relates-to")]
        related_ids: Vec<String>,
        title: String,
        content: String,
    },
    /// Search memories, content digests, cloud artifacts, and reproducibles (hybrid FTS5 BM25 + trigram RRF)
    Recall {
        query: String,
        #[arg(long)]
        project: Option<PathBuf>,
        #[arg(long = "type")]
        entity_type: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        include_superseded: bool,
    },
    /// Delete an episodic memory by id
    Forget {
        id: String,
    },
    /// Extract or view a zero-LLM content digest (GGUF, Safetensors, CSV/JSONL/Parquet, Markdown, project)
    Inspect {
        path: PathBuf,
        #[arg(long)]
        refresh: bool,
    },
}

#[derive(Subcommand)]
enum AutoOp {
    /// Enable autonomous storage management with a preset (balanced | aggressive | conservative)
    On {
        #[arg(default_value = "balanced")]
        mode: String,
    },
    /// Disable autonomous storage management
    Off,
    /// Show current automation status and active auto-approval rules
    Status,
}

#[derive(Subcommand)]
enum ReproOp {
    /// List auto-detected and registered reproducible outputs
    List {
        #[arg(long)]
        project: Option<PathBuf>,
        #[arg(long)]
        state: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: i64,
    },
    /// Register a reproducible file or directory and its rebuild argv recipe (`-- cmd arg...`)
    Register {
        path: PathBuf,
        #[arg(long, default_value = "build_artifact")]
        category: String,
        #[arg(long)]
        workdir: Option<PathBuf>,
        #[arg(long = "input")]
        inputs: Vec<PathBuf>,
        #[arg(long = "cost-secs", default_value_t = 60)]
        regen_cost_secs: u64,
        #[arg(long)]
        note: Option<String>,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Move a reproducible artifact/dir into quarantine (dry run without --yes)
    Clean {
        target: String,
        #[arg(long)]
        yes: bool,
    },
    /// Show plan or execute regeneration of a cleaned/quarantined reproducible output
    Regenerate {
        target: String,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        no_restore_inputs: bool,
        #[arg(long, default_value_t = 300)]
        timeout: u64,
    },
}

#[derive(Subcommand)]
enum AgentOp {
    /// Create (or rotate) an agent's token; it is printed once and never stored
    Add {
        name: String,
        /// Comma-separated; default: read,reserve,lease,propose,restore
        #[arg(long, default_value = "read,reserve,lease,propose,restore")]
        scopes: String,
        #[arg(long)]
        note: Option<String>,
    },
    List,
    /// Replace an agent's scopes
    Scopes {
        name: String,
        scopes: String,
    },
    Revoke {
        name: String,
    },
}

fn agents_cmd(e: &Engine, op: AgentOp, j: bool) -> Result<()> {
    use tierstore::access;
    match op {
        AgentOp::Add { name, scopes, note } => {
            let sc = access::parse_scopes(&scopes)?;
            let tok = access::add(e, &name, &sc, note.as_deref())?;
            out(j, &json!({"agent": name, "scopes": sc, "token": tok}), || {
                println!("agent {name}: scopes {}", sc.join(","));
                println!("token (shown once; give it to the agent as TIERSTORE_AGENT_TOKEN in its MCP config):");
                println!("{tok}");
            });
        }
        AgentOp::List => {
            let v = access::list(e)?;
            out(j, &serde_json::to_value(&v)?, || {
                for a in &v {
                    println!("{:<16} {:<44} {}", a.id, a.scopes.join(","), if a.revoked_at.is_some() { "revoked" } else { "active" });
                }
                println!("(sessions without a token get: {})", e.cfg.mcp.default_scopes.join(","));
            });
        }
        AgentOp::Scopes { name, scopes } => {
            let sc = access::parse_scopes(&scopes)?;
            access::set_scopes(e, &name, &sc)?;
            out(j, &json!({"agent": name, "scopes": sc}), || println!("{name}: {}", sc.join(",")));
        }
        AgentOp::Revoke { name } => {
            access::revoke(e, &name)?;
            out(j, &json!({"agent": name, "revoked": true}), || println!("{name}: token revoked"));
        }
    }
    Ok(())
}

#[derive(Subcommand)]
enum AuthOp {
    /// Interactive OAuth2 login for native Google Drive (`drive.file` scope)
    Gdrive {
        #[arg(long)]
        client_id: String,
        #[arg(long)]
        client_secret: String,
        #[arg(long, default_value = "tierstore")]
        folder: String,
    },
}

#[derive(Subcommand)]
enum BackendOp {
    Show,
    /// Use a directory (external disk / NAS / test dir) as the backend
    SetLocal {
        path: PathBuf,
    },
    /// Use an rclone remote, e.g. tierstore-gdrive:tierstore
    SetRclone {
        remote: String,
        #[arg(long)]
        rclone_bin: Option<String>,
        #[arg(long)]
        rclone_config: Option<String>,
    },
    /// Switch to the native Rust Google Drive API v3 backend (zero rclone overhead)
    UseGdrive {
        /// Import OAuth credentials from an existing rclone remote section
        #[arg(long, default_value = "tierstore-gdrive")]
        from_rclone: String,
        /// Remote folder name under Google Drive root
        #[arg(long, default_value = "tierstore")]
        folder: String,
        /// Optional path to rclone.conf (defaults to ~/.config/rclone/rclone.conf)
        #[arg(long)]
        rclone_config: Option<PathBuf>,
    },
    /// Check reachability, authentication and capacity
    Check,
    /// Step-by-step Google Drive setup instructions
    GdriveSetup,
}

#[derive(Subcommand)]
enum RootsOp {
    Add {
        path: PathBuf,
        #[arg(long)]
        allow_home: bool,
    },
    Remove {
        path: PathBuf,
    },
    List,
}

#[derive(Subcommand)]
enum PlanOp {
    Show {
        id: Option<String>,
        #[arg(long)]
        all: bool,
    },
    Execute {
        id: String,
        #[arg(long)]
        all: bool,
        /// Comma-separated item ids
        #[arg(long, value_delimiter = ',')]
        items: Vec<u32>,
        #[arg(long)]
        exclude: Vec<String>,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum CleanOp {
    Run {
        dir: PathBuf,
        #[arg(long)]
        yes: bool,
    },
    Undo {
        id: String,
    },
    List,
}

#[derive(Subcommand)]
enum LeaseOp {
    Acquire {
        path: PathBuf,
        #[arg(long, default_value_t = 60)]
        minutes: u64,
    },
    Release {
        id: String,
    },
}

#[derive(Subcommand)]
enum TransferOp {
    List {
        #[arg(long)]
        state: Option<String>,
    },
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    Cancel {
        id: String,
    },
    Retry {
        id: String,
    },
    PauseAll,
    ResumeAll,
    /// Process queued uploads in the foreground
    Run,
}

#[derive(Subcommand)]
enum PolicyOp {
    Show,
    /// Set a config key (dotted path) to a JSON value, e.g. `budgets.min_free_bytes 21474836480`
    Set {
        key: String,
        value: String,
    },
    Path,
}

#[derive(Subcommand)]
enum HookOp {
    SessionStart,
    PreToolUse,
    PostToolUse,
    PreCompact,
}

#[derive(Subcommand)]
enum ServiceOp {
    /// Install or refresh the login service (runs ~/.local/bin/tier unless --exe is given)
    Install {
        #[arg(long)]
        exe: Option<PathBuf>,
    },
    /// Restart the service so it runs the currently installed binary
    Restart,
    Uninstall,
    Status,
}

fn out(json_mode: bool, v: &serde_json::Value, human: impl FnOnce()) {
    if json_mode {
        println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
    } else {
        human();
    }
}

fn ago(ts: i64) -> String {
    let d = tierstore::util::now() - ts;
    if d < 120 {
        format!("{d}s ago")
    } else if d < 7200 {
        format!("{}m ago", d / 60)
    } else if d < 172800 {
        format!("{}h ago", d / 3600)
    } else {
        format!("{}d ago", d / 86400)
    }
}

fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(cli) {
        eprintln!("error: {e:#}");
        std::process::exit(if tierstore::restore::is_conflict(&e) { 3 } else { 1 });
    }
}

/// CLI commands that only a person may run (refused inside a coding agent's shell).
fn person_only(c: &Cmd) -> Option<&'static str> {
    Some(match c {
        Cmd::Approve { .. } => "approve",
        Cmd::Resume => "resume",
        Cmd::Reclaim { yes: true, .. } => "reclaim --yes",
        Cmd::Purge { yes: true, .. } => "purge --yes",
        Cmd::Evict { yes: true, .. } => "evict --yes",
        Cmd::Clean { .. } => "clean",
        Cmd::Repro { op: ReproOp::Clean { yes: true, .. } | ReproOp::Regenerate { yes: true, .. } } => "repro",
        Cmd::Policy { op: PolicyOp::Set { .. } } => "policy set",
        Cmd::Auto { op: AutoOp::On { .. } | AutoOp::Off } => "auto on/off",
        Cmd::Agents { op: AgentOp::Add { .. } | AgentOp::Scopes { .. } } => "agents add/scopes",
        Cmd::Roots { op: RootsOp::Add { .. } } => "roots add",
        Cmd::Backend { op: BackendOp::SetLocal { .. } | BackendOp::SetRclone { .. } | BackendOp::UseGdrive { .. } } => "backend set",
        Cmd::Auth { .. } => "auth",
        Cmd::Integrate { apply: true, .. } => "integrate --apply",
        _ => return None,
    })
}

fn run(cli: Cli) -> Result<()> {
    let j = cli.json;
    match cli.cmd {
        Cmd::Mcp => return tierstore::mcp::serve(),
        Cmd::Daemon { no_ui, port } => return tierstore::daemon::run(tierstore::daemon::Options { ui: !no_ui, ui_port: port }),
        Cmd::Hook { op: HookOp::SessionStart } => return tierstore::integrations::session_start_hook(),
        Cmd::Hook { op: HookOp::PreToolUse } => return tierstore::integrations::pre_tool_use_hook(),
        Cmd::Hook { op: HookOp::PostToolUse } => return tierstore::integrations::post_tool_use_hook(),
        Cmd::Hook { op: HookOp::PreCompact } => return tierstore::integrations::pre_compact_hook(),
        _ => {}
    }
    if let (Some(what), Some(agent)) = (person_only(&cli.cmd), tierstore::access::agent_shell()) {
        anyhow::bail!(
            "`tier {what}` is a decision for a person, and this shell belongs to {agent}. Agents use the MCP tools \
             (propose_action, ensure_local, undo_eviction…), which are scoped and journaled under the agent's name. \
             Ask the user to run it in their own terminal or approve it in the Tierstore app."
        );
    }
    let mut e = Engine::open("cli")?;
    match cli.cmd {
        Cmd::Backend { op } => match op {
            BackendOp::Show => {
                let v = serde_json::to_value(&e.cfg.backend)?;
                out(j, &v, || println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default()));
            }
            BackendOp::SetLocal { path } => {
                std::fs::create_dir_all(&path)?;
                let p = std::fs::canonicalize(&path)?;
                anyhow::ensure!(e.guard.root_of(&p).is_none(), "backend directory must not be inside a managed root");
                let mut c = e.cfg.clone();
                c.backend = tierstore::config::BackendConfig { kind: "local".into(), path: Some(p.to_string_lossy().into()), ..Default::default() };
                e.set_config(c)?;
                println!("backend: local directory {}", p.display());
            }
            BackendOp::SetRclone { remote, rclone_bin, rclone_config } => {
                let mut c = e.cfg.clone();
                c.backend =
                    tierstore::config::BackendConfig { kind: "rclone".into(), remote: Some(remote.clone()), rclone_bin, rclone_config, ..Default::default() };
                e.set_config(c)?;
                println!("backend: rclone remote {remote}. Run `tier backend check`.");
            }
            BackendOp::UseGdrive { from_rclone, folder, rclone_config } => {
                let auth_path = e.data_dir.join("gdrive_auth.json");
                let rconf = rclone_config.unwrap_or_else(|| tierstore::service::home().unwrap_or_default().join(".config/rclone/rclone.conf"));
                let _auth = backend::gdrive::GDriveAuth::import_from_rclone_conf(&rconf, &from_rclone, &auth_path)?;
                let mut c = e.cfg.clone();
                c.backend = tierstore::config::BackendConfig {
                    kind: "gdrive".into(),
                    gdrive_folder: Some(folder.clone()),
                    gdrive_auth_path: Some(auth_path.to_string_lossy().into()),
                    ..Default::default()
                };
                e.set_config(c)?;
                let b = e.backend()?;
                b.check().context("native Google Drive connectivity check failed")?;
                let _ = tierstore::status::refresh_cloud_status(&e);
                let v = json!({
                    "backend": b.describe(),
                    "auth_path": auth_path.to_string_lossy(),
                    "imported_from": from_rclone,
                    "ok": true,
                });
                out(j, &v, || {
                    println!("backend: {} (native Rust Drive API v3, zero rclone)", b.describe());
                    println!("credentials imported from rclone [{from_rclone}] → {} (0600)", auth_path.display());
                    println!("live connectivity check: OK");
                });
            }
            BackendOp::Check => {
                let b = e.backend()?;
                let r = b.check();
                let cap = b.capacity();
                let v = json!({"backend": b.describe(), "caps": b.caps(), "reachable": r.is_ok(), "error": r.as_ref().err().map(|x| format!("{x:#}")),
                               "capacity": cap.as_ref().ok(), "capacity_error": cap.as_ref().err().map(|x| format!("{x:#}"))});
                out(j, &v, || {
                    println!("backend:   {}", b.describe());
                    println!(
                        "reachable: {}",
                        match &r {
                            Ok(()) => "yes".into(),
                            Err(x) => format!("NO ({x:#})"),
                        }
                    );
                    match &cap {
                        Ok(c) => println!(
                            "capacity:  total {}  used {}  free {}",
                            c.total.map(hb).unwrap_or("?".into()),
                            c.used.map(hb).unwrap_or("?".into()),
                            c.free.map(hb).unwrap_or("?".into())
                        ),
                        Err(x) => println!("capacity:  unavailable ({x:#})"),
                    }
                    println!("verification: {}", if b.caps().server_md5 { "provider MD5 (server-computed)" } else { "full read-back (BLAKE3)" });
                });
                r?;
            }
            BackendOp::GdriveSetup => print_gdrive_setup(),
        },
        Cmd::Auth { op } => match op {
            AuthOp::Gdrive { client_id, client_secret, folder } => {
                let auth_path = e.data_dir.join("gdrive_auth.json");
                let _auth = backend::gdrive::GDriveAuth::interactive_oauth_login(&client_id, &client_secret, &auth_path)?;
                let mut c = e.cfg.clone();
                c.backend = tierstore::config::BackendConfig {
                    kind: "gdrive".into(),
                    gdrive_folder: Some(folder),
                    gdrive_auth_path: Some(auth_path.to_string_lossy().into()),
                    ..Default::default()
                };
                e.set_config(c)?;
                let b = e.backend()?;
                b.check()?;
                let _ = tierstore::status::refresh_cloud_status(&e);
                println!("authenticated and switched to native backend: {}", b.describe());
            }
        },
        Cmd::Roots { op } => match op {
            RootsOp::Add { path, allow_home } => {
                let c = e.add_root(&path, allow_home)?;
                println!("managed root added: {}\nnext: tier scan", c.display());
            }
            RootsOp::Remove { path } => {
                e.remove_root(&path)?;
                println!("removed (files and archives are untouched)");
            }
            RootsOp::List => {
                let v = json!(e.guard.roots());
                out(j, &v, || {
                    if e.guard.roots().is_empty() {
                        println!("no managed roots; add one with `tier roots add <dir>`");
                    }
                    for r in e.guard.roots() {
                        println!("{}", r.display());
                    }
                });
            }
        },
        Cmd::Scan { root } => {
            anyhow::ensure!(!e.guard.roots().is_empty(), "no managed roots; add one with `tier roots add <dir>`");
            let st = match root {
                Some(r) => {
                    let c = std::fs::canonicalize(&r)?;
                    anyhow::ensure!(e.guard.roots().contains(&c), "not a managed root: {}", c.display());
                    vec![scan::scan_root(&e, &c)?]
                }
                None => scan::scan_all(&e)?,
            };
            out(j, &serde_json::to_value(&st)?, || {
                for s in &st {
                    println!(
                        "{}: {} files, {} logical / {} allocated, {} regenerable dirs, {} projects, skipped {} symlinks {} protected {} excluded {} non-UTF-8, {} errors, {} ms",
                        s.root,
                        s.files,
                        hb(s.logical_bytes),
                        hb(s.alloc_bytes),
                        s.dirs_aggregated,
                        s.projects,
                        s.skipped_symlinks,
                        s.skipped_protected,
                        s.skipped_excluded,
                        s.skipped_non_utf8,
                        s.errors,
                        s.duration_ms
                    );
                }
            });
        }
        Cmd::Status => {
            let v = tierstore::status::status_json(&e)?;
            out(j, &v, || print_status(&v));
        }
        Cmd::Ls { category, action, query, limit } => {
            let db = e.db();
            let like = format!("%{}%", scan::like_escape(query.as_deref().unwrap_or("")));
            let mut st = db.prepare("SELECT path, size, alloc_size, category, action, reason, kind FROM files WHERE path LIKE ?1 ESCAPE '\\' AND (?2 IS NULL OR category=?2) AND (?3 IS NULL OR action=?3) ORDER BY size DESC LIMIT ?4")?;
            let rows: Vec<(String, i64, i64, String, String, String, String)> = st
                .query_map(rusqlite::params![like, category, action, limit], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
                })?
                .collect::<Result<_, _>>()?;
            let v = json!(rows
                .iter()
                .map(|r| json!({"path": r.0, "size": r.1, "alloc_size": r.2, "category": r.3, "action": r.4, "reason": r.5, "kind": r.6}))
                .collect::<Vec<_>>());
            out(j, &v, || {
                for r in &rows {
                    println!(
                        "{:>10} {:>10}  {:<17} {:<10} {}{}  — {}",
                        hb(r.1 as u64),
                        hb(r.2 as u64),
                        r.3,
                        r.4,
                        r.0,
                        if r.6 == "dir" { "/" } else { "" },
                        r.5
                    );
                }
            });
        }
        Cmd::Categories => {
            let db = e.db();
            let mut st = db.prepare("SELECT category, COUNT(*), SUM(size), SUM(alloc_size) FROM files GROUP BY category ORDER BY 3 DESC")?;
            let rows: Vec<(String, i64, i64, i64)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_, _>>()?;
            let v = json!(rows.iter().map(|r| json!({"category": r.0, "files": r.1, "logical_bytes": r.2, "alloc_bytes": r.3})).collect::<Vec<_>>());
            out(j, &v, || {
                println!("{:<18} {:>8} {:>12} {:>12}", "category", "files", "logical", "allocated");
                for r in &rows {
                    println!("{:<18} {:>8} {:>12} {:>12}", r.0, r.1, hb(r.2 as u64), hb(r.3 as u64));
                }
            });
        }
        Cmd::Dupes => {
            let d = scan::find_duplicates(&e)?;
            out(j, &serde_json::to_value(&d)?, || {
                let total: u64 = d.iter().map(|g| g.wasted_bytes).sum();
                println!("{} duplicate groups, {} redundant", d.len(), hb(total));
                for g in d.iter().take(50) {
                    println!("{} x{} ({} each) {}", hb(g.wasted_bytes), g.paths.len(), hb(g.size), &g.content_id[..12]);
                    for p in &g.paths {
                        println!("    {p}");
                    }
                }
            });
        }
        Cmd::Projects => {
            let db = e.db();
            let mut st = db.prepare("SELECT path, kind, size, regenerable_bytes, last_activity, git FROM projects ORDER BY size DESC")?;
            let rows: Vec<(String, String, i64, i64, i64, Option<String>)> =
                st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<Result<_, _>>()?;
            let v = json!(rows.iter().map(|r| json!({"path": r.0, "kind": r.1, "size": r.2, "regenerable_bytes": r.3, "last_activity": r.4, "git": r.5.as_deref().and_then(|g| serde_json::from_str::<serde_json::Value>(g).ok())})).collect::<Vec<_>>());
            out(j, &v, || {
                for r in &rows {
                    let g = r.5.as_deref().and_then(|g| serde_json::from_str::<tierstore::project::GitState>(g).ok());
                    let gs = g
                        .map(|g| {
                            if g.fully_published() {
                                "git: clean & pushed".to_string()
                            } else {
                                format!(
                                    "git: {} dirty, {} untracked, {} unpushed, {} stashes{}",
                                    g.dirty,
                                    g.untracked,
                                    g.unpushed,
                                    g.stashes,
                                    g.error.map(|e| format!(" ({e})")).unwrap_or_default()
                                )
                            }
                        })
                        .unwrap_or_default();
                    println!("{:>10} (regen {:>9}) {:<7} {}  {}  active {}", hb(r.2 as u64), hb(r.3 as u64), r.1, r.0, gs, ago(r.4));
                }
            });
        }
        Cmd::Plan { op, no_dedupe, limit } => match op {
            None => {
                let p = plan::build(&e, !no_dedupe)?;
                out(j, &serde_json::to_value(&p)?, || print_plan(&p, limit));
            }
            Some(PlanOp::Show { id, all }) => {
                let p = plan::load(&e, id.as_deref())?;
                out(j, &serde_json::to_value(&p)?, || print_plan(&p, if all { usize::MAX } else { limit }));
            }
            Some(PlanOp::Execute { id, all, items, exclude, yes }) => {
                anyhow::ensure!(all || !items.is_empty(), "choose --all or --items 1,2,3");
                let p = plan::load(&e, Some(&id))?;
                let sel: Vec<&plan::Item> =
                    p.items.iter().filter(|i| all || items.contains(&i.id)).filter(|i| !exclude.iter().any(|x| i.path.starts_with(x.as_str()))).collect();
                if !yes {
                    println!("would execute {} items (re-run with --yes):", sel.len());
                    for i in sel.iter().take(100) {
                        println!("  #{:<4} {:<13} {:>10}  {}", i.id, i.action, hb(i.alloc_size), i.path);
                    }
                    return Ok(());
                }
                let r = plan::execute(&e, &id, if all { None } else { Some(&items) }, &exclude)?;
                out(j, &serde_json::to_value(&r)?, || {
                    println!(
                        "queued for archival: {}  evicted: {}  cleaned: {}  deduplicated: {} ({} reclaimed now)",
                        r.queued,
                        r.evicted,
                        r.cleaned,
                        r.deduped,
                        hb(r.reclaimed_now_bytes)
                    );
                    for s in &r.skipped {
                        println!("  skipped {}: {}", s.path, s.reason);
                    }
                    if r.queued > 0 {
                        println!("uploads run in the daemon, or now with `tier transfers run`.");
                    }
                });
            }
        },
        Cmd::Archive { paths, evict, wait } => {
            anyhow::ensure!(!paths.is_empty(), "no paths given");
            let mut res = vec![];
            for p in &paths {
                match archive::queue_archive(&e, p, evict) {
                    Ok(o) => {
                        res.push(json!({"path": p, "ok": true, "artifact_id": o.artifact_id, "state": o.state, "version": o.version, "already": o.already}))
                    }
                    Err(err) => res.push(json!({"path": p, "ok": false, "error": format!("{err:#}")})),
                }
            }
            if wait {
                let stop = AtomicBool::new(false);
                transfer::drain_parallel(&e, e.cfg.transfers.concurrency, &stop)?;
                for r in res.iter_mut() {
                    if let Some(id) = r["artifact_id"].as_str() {
                        let a = archive::load(&e.db(), id)?;
                        r["state"] = json!(a.state);
                        r["error"] = json!(a.error);
                    }
                }
            }
            out(j, &json!(res), || {
                for r in &res {
                    if r["ok"] == true {
                        println!(
                            "{} {}  v{} {}{}",
                            r["state"].as_str().unwrap_or(""),
                            r["path"].as_str().unwrap_or(""),
                            r["version"],
                            r["artifact_id"].as_str().unwrap_or(""),
                            r["error"].as_str().map(|x| format!("  ({x})")).unwrap_or_default()
                        );
                    } else {
                        println!("FAILED {}: {}", r["path"].as_str().unwrap_or(""), r["error"].as_str().unwrap_or(""));
                    }
                }
            });
            if res.iter().any(|r| r["ok"] == false) {
                bail!("some files could not be queued");
            }
        }
        Cmd::Evict { target, yes } => {
            let a = archive::resolve(&e.db(), &target, None)?;
            if a.state == "quarantined" || a.state == "evicted" {
                println!("{} is already {} (nothing to evict). Free quarantined space with `tier reclaim`.", a.path, a.state);
                return Ok(());
            }
            if !yes {
                println!("would evict {} ({}, state {}). Safety checks run at execution. Re-run with --yes.", a.path, hb(a.size), a.state);
                return Ok(());
            }
            let o = archive::evict(&e, &a.id)?;
            out(j, &serde_json::to_value(&o)?, || {
                if o.purged {
                    println!("{} evicted and purged (only the verified cloud copy remains)", a.path);
                } else {
                    println!("{} moved to local quarantine: {} is still on disk, NOT freed yet.", a.path, hb(a.size));
                    println!(
                        "  purgeable after {} (grace period {} h). Free it sooner with `tier reclaim`; undo with `tier restore {}`.",
                        local_time(now_ts() + e.cfg.archive.quarantine_hours as i64 * 3600),
                        e.cfg.archive.quarantine_hours,
                        a.path
                    );
                }
            });
        }
        Cmd::Reclaim { ids, yes } => reclaim_cmd(&e, ids, yes, j)?,
        Cmd::Auto { op } => {
            match op {
                AutoOp::On { mode } => {
                    let v = policy::apply_auto_preset(&mut e, &mode)?;
                    out(j, &v, || {
                        println!("autonomous storage management: ON ({mode})");
                        println!(
                            "  auto-clean reproducibles: {} | pressure eviction: {} | min grace: {}h",
                            v["auto_clean_reproducible"], v["pressure_eviction"], v["min_grace_hours"]
                        );
                        println!("  auto-approval rules installed: {}", v["auto_rules"].as_array().map(|a| a.len()).unwrap_or(0));
                    });
                }
                AutoOp::Off => {
                    let v = policy::apply_auto_preset(&mut e, "off")?;
                    out(j, &v, || println!("autonomous storage management: OFF"));
                }
                AutoOp::Status => {
                    let rules: Vec<serde_json::Value> = e
                    .cfg
                    .approvals
                    .rules
                    .iter()
                    .map(|r| json!({"name": r.name, "action": r.action, "min_idle_days": r.min_idle_days, "categories": r.categories, "max_bytes": r.max_bytes}))
                    .collect();
                    let v = json!({
                        "enabled": e.cfg.automation.enabled,
                        "pressure_eviction": e.cfg.automation.pressure_eviction,
                        "archive_cold_when_over_budget": e.cfg.automation.archive_cold_when_over_budget,
                        "auto_clean_reproducible": e.cfg.automation.auto_clean_reproducible,
                        "min_grace_hours": e.cfg.automation.min_grace_hours,
                        "quarantine_hours": e.cfg.archive.quarantine_hours,
                        "rules": rules,
                    });
                    out(j, &v, || {
                        println!(
                            "automation: {} | pressure_eviction: {} | auto_clean_reproducible: {} | min_grace: {}h",
                            if e.cfg.automation.enabled { "ON" } else { "OFF" },
                            e.cfg.automation.pressure_eviction,
                            e.cfg.automation.auto_clean_reproducible,
                            e.cfg.automation.min_grace_hours
                        );
                        for r in &e.cfg.approvals.rules {
                            println!("  rule {:<30} action={:<14} idle>={}d max_bytes={}", r.name, r.action, r.min_idle_days, hb(r.max_bytes));
                        }
                    });
                }
            }
        }
        Cmd::Remember { kind, project, tags, paths, pinned, supersedes, related_ids, title, content } => {
            let proj_s = project.as_ref().map(|p| p.to_string_lossy().to_string());
            let path_ss: Vec<String> = paths.iter().map(|p| p.to_string_lossy().to_string()).collect();
            let entry = tierstore::memory::remember(
                &e,
                tierstore::memory::RememberInput {
                    kind: &kind,
                    title: &title,
                    content: &content,
                    project: proj_s.as_deref(),
                    tags: &tags,
                    paths: &path_ss,
                    pinned,
                    supersedes: supersedes.as_deref(),
                    related_ids: &related_ids,
                },
            )?;
            let v = serde_json::to_value(&entry)?;
            out(j, &v, || println!("remembered [{}] {} ({})", entry.kind, entry.title, entry.id));
        }
        Cmd::Recall { query, project, entity_type, limit, include_superseded } => {
            let proj_s = project.as_ref().map(|p| p.to_string_lossy().to_string());
            let hits = tierstore::memory::recall_opts(&e, &query, proj_s.as_deref(), entity_type.as_deref(), limit, include_superseded)?;
            let v = json!({"query": query, "hits": hits});
            out(j, &v, || {
                if hits.is_empty() {
                    println!("no matches for {query:?}");
                }
                for h in &hits {
                    println!("[{:<12}] {:<28}  {}  ({:.2})", h.entity_type, h.title, h.snippet, h.score);
                    if !h.path.is_empty() {
                        println!("               {}", h.path);
                    }
                }
            });
        }
        Cmd::Forget { id } => {
            let removed = tierstore::memory::forget(&e, &id)?;
            out(j, &json!({"id": id, "removed": removed}), || println!("{}", if removed { format!("forgot {id}") } else { format!("no memory with id {id}") }));
        }
        Cmd::Inspect { path, refresh } => {
            let abs = std::fs::canonicalize(&path).unwrap_or(path);
            let rec = if !refresh { tierstore::inspect::get_digest(&e, &abs)? } else { None };
            let rec = match rec {
                Some(r) => Some(r),
                None => tierstore::inspect::inspect_and_store(&e, &abs)?,
            };
            match rec {
                Some(r) => {
                    let v = serde_json::to_value(&r)?;
                    out(j, &v, || println!("[{}] {} — {}", r.kind, r.path, r.summary));
                }
                None => out(j, &json!({"path": abs.to_string_lossy(), "digest": null}), || println!("no supported digest for {}", abs.display())),
            }
        }
        Cmd::Pause { reason } => {
            archive::set_paused(&e, true, reason.as_deref())?;
            out(j, &json!({"paused": true}), || println!("paused: no automatic archive, eviction or purge, and no transfers, until `tier resume`"));
        }
        Cmd::Resume => {
            archive::set_paused(&e, false, None)?;
            out(j, &json!({"paused": false}), || println!("resumed"));
        }
        Cmd::Cold { limit } => {
            let v = tierstore::policy::cold_candidates(&e, limit)?;
            out(j, &serde_json::to_value(&v)?, || {
                for c in &v {
                    println!("{:>10}  idle {:>4} d  {:<18} {}", hb(c.size), c.idle_days, c.next_step, c.path);
                }
            });
        }
        Cmd::Caches => {
            let home = std::env::var_os("HOME").map(PathBuf::from).context("HOME is not set")?;
            let v = tierstore::policy::cache_suggestions(&home);
            out(j, &serde_json::to_value(&v)?, || {
                for c in &v {
                    println!("{:>10}  {:<24} {}\n            run yourself: {}  ({})", hb(c.alloc_bytes), c.name, c.path, c.command, c.note);
                }
                println!("tierstore never deletes these; they are suggestions only.");
            });
        }
        Cmd::Purge { now, yes } => {
            if !yes {
                let n: i64 = e.db().query_row("SELECT COUNT(*) FROM artifacts WHERE state='quarantined'", [], |r| r.get(0))?;
                let c: i64 = e.db().query_row("SELECT COUNT(*) FROM cleanups WHERE state='quarantined'", [], |r| r.get(0))?;
                println!(
                    "{n} quarantined archived files and {c} cleaned directories; re-run with --yes{}",
                    if now { "" } else { " (only those past the grace period)" }
                );
                return Ok(());
            }
            let r = archive::purge_due(&e, now, false)?;
            out(j, &serde_json::to_value(&r)?, || {
                println!("purged {} files and {} directories, {} freed", r.artifacts, r.cleanups, hb(r.bytes));
                for x in &r.errors {
                    println!("  kept: {x}");
                }
            });
        }
        Cmd::Clean { op } => match op {
            CleanOp::Run { dir, yes } => {
                if !yes {
                    let (l, a, n) = tierstore::fsutil::dir_usage(&dir);
                    println!("would move {} ({} files, {} logical / {} allocated) into quarantine. Re-run with --yes.", dir.display(), n, hb(l), hb(a));
                    return Ok(());
                }
                let id = archive::clean_dir(&e, &dir)?;
                println!("cleaned into quarantine (undo: tier clean undo {id})");
            }
            CleanOp::Undo { id } => println!("restored {}", archive::undo_clean(&e, &id)?),
            CleanOp::List => {
                let db = e.db();
                let mut st = db.prepare("SELECT id, path, size, state, created_at FROM cleanups ORDER BY created_at DESC LIMIT 200")?;
                let rows: Vec<(String, String, i64, String, i64)> =
                    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<_, _>>()?;
                for r in rows {
                    println!("{} {:<11} {:>10} {}  {}", r.0, r.3, hb(r.2 as u64), r.1, ago(r.4));
                }
            }
        },
        Cmd::Find { query, project, limit } => {
            let v = archive::find(&e.db(), &query, project.as_deref(), limit)?;
            out(j, &serde_json::to_value(&v)?, || {
                for a in &v {
                    println!("{} {:<14} v{:<3} {:>10} {}", a.id, a.state, a.version, hb(a.size), a.path);
                }
            });
        }
        Cmd::Info { target } => {
            let a = archive::resolve(&e.db(), &target, None)?;
            let rref = archive::remote_ref(&e.db(), &a).ok();
            let obj: Option<(String, String, i64)> = rref.as_ref().and_then(|r| {
                e.db()
                    .query_row("SELECT remote_key, verify_method, verified_at FROM objects WHERE content_id=?1", [&r.object_cid], |x| {
                        Ok((x.get(0)?, x.get(1)?, x.get(2)?))
                    })
                    .ok()
            });
            let bundle = rref.as_ref().and_then(|r| r.bundle_id.as_ref().map(|b| json!({"id": b, "offset": r.offset, "object_size": r.object_size})));
            let v = json!({"artifact": a, "object": obj.as_ref().map(|o| json!({"key": o.0, "verify_method": o.1, "verified_at": o.2, "bundle": bundle}))});
            out(j, &v, || println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default()));
        }
        Cmd::Restore { target, to, version, lease, keep_both } => {
            let a = archive::resolve(&e.db(), &target, version)?;
            let cancel = AtomicBool::new(false);
            let ctl = backend::noop_ctl(&cancel);
            let o = match restore::restore(&e, &a.id, &restore::Opts { dest: to.as_deref(), lease_minutes: lease, ctl: &ctl }) {
                Err(x) if keep_both && restore::is_conflict(&x) => {
                    let alt = restore::keep_both_path(to.as_deref().unwrap_or(Path::new(&a.path)));
                    eprintln!("a different file is at the destination; restoring as {}", alt.display());
                    restore::restore(&e, &a.id, &restore::Opts { dest: Some(&alt), lease_minutes: lease, ctl: &ctl })?
                }
                Err(x) if restore::is_conflict(&x) => {
                    bail!("{x:#}\n  options: --keep-both (restore beside it), or --to <other path>")
                }
                r => r?,
            };
            out(j, &serde_json::to_value(&o)?, || println!("restored {} ({}, {})", o.path, o.method, hb(o.bytes)));
        }
        Cmd::RestoreDir { dir, lease } => {
            let dir = resolve_project_dir(&e, &dir)?;
            let arts = restore::artifacts_under(&e, &dir)?;
            let r = restore::restore_many(&e, &arts, lease);
            out(j, &serde_json::to_value(&r)?, || {
                println!("restored {}, conflicts {}, failed {}", r.restored.len(), r.conflicts.len(), r.failed.len());
                for c in r.conflicts.iter().chain(r.failed.iter()) {
                    println!("  {c}");
                }
            });
        }
        Cmd::Pin { target } => {
            let a = archive::resolve(&e.db(), &target, None)?;
            restore::set_pin(&e, &a, true)?;
            println!("pinned {}", a.path);
        }
        Cmd::Unpin { target } => {
            let a = archive::resolve(&e.db(), &target, None)?;
            restore::set_pin(&e, &a, false)?;
            println!("unpinned {}", a.path);
        }
        Cmd::Lease { op } => match op {
            LeaseOp::Acquire { path, minutes } => {
                let (full, _) = e.guard.check_destination(&path)?;
                println!("{}", restore::acquire_lease(&e, &full.to_string_lossy(), None, minutes)?);
            }
            LeaseOp::Release { id } => println!("{}", if restore::release_lease(&e, &id)? { "released" } else { "no such lease" }),
        },
        Cmd::Transfers { op } => match op.unwrap_or(TransferOp::List { state: None }) {
            TransferOp::List { state } => {
                let v = transfer::list(&e, state.as_deref(), 100)?;
                out(j, &serde_json::to_value(&v)?, || {
                    if transfer::global_paused(&e) {
                        println!("(all transfers paused; `tier transfers resume-all`)");
                    }
                    for t in &v {
                        let pct = (t.bytes_done * 100).checked_div(t.bytes_total).unwrap_or(100);
                        println!(
                            "{} {:<8} {:<9} {:>3}% {:>10} try {} {}{}{}",
                            &t.id[..8],
                            t.kind,
                            t.state,
                            pct,
                            hb(t.bytes_total),
                            t.attempts,
                            t.path,
                            if t.dedup { "  (deduplicated)" } else { "" },
                            t.error.as_ref().map(|x| format!("  [{x}]")).unwrap_or_default()
                        );
                    }
                });
            }
            TransferOp::Pause { id } => {
                println!("{}", transfer::control(&e, &full_id(&e, &id)?, "pause")?)
            }
            TransferOp::Resume { id } => {
                println!("{}", transfer::control(&e, &full_id(&e, &id)?, "resume")?)
            }
            TransferOp::Cancel { id } => {
                println!("{}", transfer::control(&e, &full_id(&e, &id)?, "cancel")?)
            }
            TransferOp::Retry { id } => {
                println!("{}", transfer::control(&e, &full_id(&e, &id)?, "retry")?)
            }
            TransferOp::PauseAll => transfer::set_global_pause(&e, true)?,
            TransferOp::ResumeAll => transfer::set_global_pause(&e, false)?,
            TransferOp::Run => {
                e.backend()?;
                recovery::recover(&e)?;
                let _ = recovery::clean_staging(&e);
                let stop = AtomicBool::new(false);
                let n = transfer::drain_parallel(&e, e.cfg.transfers.concurrency, &stop)?;
                println!("processed {n} transfers");
                if let Some(s) = transfer::next_due_in(&e)? {
                    println!("next retry due in {s}s");
                }
            }
        },
        Cmd::Verify { target, all } => {
            let ids: Vec<String> = if all {
                let db = e.db();
                // One artifact per standalone object; every member of an archived bundle (each
                // member's range is read back, which together reads the whole bundle once).
                let mut st = db.prepare(
                    "SELECT MIN(id) FROM artifacts WHERE bundle_id IS NULL AND content_id IN (SELECT content_id FROM objects) GROUP BY content_id
                     UNION ALL SELECT id FROM artifacts WHERE bundle_id IN (SELECT id FROM bundles WHERE state='archived' AND content_id IN (SELECT content_id FROM objects))",
                )?;
                let v = st.query_map([], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
                v
            } else {
                vec![archive::resolve(&e.db(), target.as_deref().context("give a target or --all")?, None)?.id]
            };
            let mut bad = 0;
            for id in &ids {
                match archive::verify_artifact(&e, id) {
                    Ok(m) => println!("ok   {id} ({m})"),
                    Err(err) => {
                        bad += 1;
                        println!("FAIL {id}: {err:#}");
                    }
                }
            }
            if bad > 0 {
                bail!("{bad} of {} objects failed verification", ids.len());
            }
        }
        Cmd::Recover { rebuild, fresh_db } => {
            if fresh_db {
                anyhow::ensure!(rebuild, "--fresh-db requires --rebuild");
                let data = e.data_dir.clone();
                drop(e);
                let db = data.join("state.db");
                let aside = data.join(format!("state.db.corrupt-{}", tierstore::util::now()));
                for ext in ["", "-wal", "-shm"] {
                    let p = PathBuf::from(format!("{}{ext}", db.display()));
                    if p.exists() {
                        std::fs::rename(&p, PathBuf::from(format!("{}{ext}", aside.display())))?;
                    }
                }
                if !j {
                    println!("moved database aside to {}", aside.display());
                }
                e = Engine::open("cli")?;
            }
            let r = recovery::recover(&e)?;
            let staging = recovery::clean_staging(&e);
            if rebuild {
                let rb = recovery::rebuild_from_remote(&e)?;
                if j {
                    let mut v = serde_json::to_value(&r)?;
                    v["staging_removed"] = serde_json::json!(staging.as_ref().ok());
                    v["rebuild"] = serde_json::to_value(&rb)?;
                    println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                } else {
                    println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
                    match &staging {
                        Ok(n) => println!("removed {n} orphaned staging uploads"),
                        Err(err) => println!("staging cleanup skipped: {err:#}"),
                    }
                    println!("rebuild: {}", serde_json::to_string_pretty(&rb).unwrap_or_default());
                    if e.guard.roots().is_empty() {
                        println!("no managed roots: they come from the local roots.json backup or `tier roots add <dir>`, never from cloud data.");
                    }
                }
            } else {
                out(j, &serde_json::to_value(&r)?, || println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default()));
                if !j {
                    match staging {
                        Ok(n) => println!("removed {n} orphaned staging uploads"),
                        Err(err) => println!("staging cleanup skipped: {err:#}"),
                    }
                }
            }
        }
        Cmd::Policy { op } => match op {
            PolicyOp::Show => {
                let mut v = serde_json::to_value(&e.cfg)?;
                v["status"] = serde_json::to_value(policy::status(&e)?)?;
                out(j, &v, || {
                    println!("{}", toml::to_string_pretty(&e.cfg).unwrap_or_default());
                    if let Ok(s) = policy::status(&e) {
                        for vol in &s.volumes {
                            println!(
                                "# volume {}: {} available (target ≥ {}){}",
                                vol.roots.join(", "),
                                hb(vol.avail),
                                hb(vol.min_free),
                                if vol.under_pressure { "  UNDER PRESSURE" } else { "" }
                            );
                        }
                        println!("# {}", s.note);
                    }
                });
            }
            PolicyOp::Set { key, value } => {
                let val: serde_json::Value = match tierstore::util::parse_size(&value).filter(|_| key.ends_with("_bytes")) {
                    Some(n) => json!(n),
                    None => serde_json::from_str(&value).unwrap_or(serde_json::Value::String(value.clone())),
                };
                let mut patch = val;
                for k in key.split('.').rev() {
                    patch = json!({ k: patch });
                }
                let c = e.cfg.merge_json(&patch)?;
                e.set_config(c)?;
                println!("set {key} (daemon reloads within 30 s)");
            }
            PolicyOp::Path => println!("{}", e.config_path().display()),
        },
        Cmd::Journal { limit, actor } => {
            let mut v = tierstore::journal::recent(&e.db(), limit, actor.as_deref())?;
            if let Some(a) = &actor {
                v.retain(|x| &x.actor == a);
            }
            out(j, &serde_json::to_value(&v)?, || {
                for x in v.iter().rev() {
                    println!(
                        "{} {:<12} {:<20} {} {}",
                        ago(x.ts),
                        x.actor,
                        x.op,
                        x.path.as_deref().unwrap_or(""),
                        if x.detail.is_null() { String::new() } else { x.detail.to_string() }
                    );
                }
            });
        }
        Cmd::Agents { op } => agents_cmd(&e, op, j)?,
        Cmd::Approvals { all } => {
            let v = tierstore::proposals::list(&e, if all { None } else { Some("pending") }, None, 100)?;
            let js: Vec<serde_json::Value> = v.iter().map(|p| tierstore::agent_tools::proposal_json(p, 200)).collect();
            out(j, &json!(js), || {
                if v.is_empty() {
                    println!("no {}proposals", if all { "" } else { "pending " });
                }
                for p in &v {
                    println!(
                        "{}  {:<9} {:<13} by {}  {} file(s) ({} eligible), reclaims {}, uploads {}",
                        p.id,
                        p.state,
                        p.action,
                        p.agent,
                        p.files,
                        p.eligible_files,
                        hb(p.bytes_reclaimed),
                        hb(p.bytes_uploaded)
                    );
                    if let Some(r) = &p.reason {
                        println!("    reason (from the agent): {r}");
                    }
                    println!("    risk: {}", p.risk);
                    for i in p.items.iter().take(20) {
                        println!(
                            "    {} {:>10}  {}{}",
                            if i.eligible { "+" } else { "-" },
                            hb(i.size),
                            i.path,
                            i.note.as_deref().map(|n| format!("  ({n})")).unwrap_or_default()
                        );
                    }
                    if p.items.len() > 20 {
                        println!("    … {} more", p.items.len() - 20);
                    }
                }
                if !all && !v.is_empty() {
                    println!("approve: tier approve <id>    reject: tier reject <id>");
                }
            });
        }
        Cmd::Approve { id, wait } => {
            let p = tierstore::proposals::decide(&e, &id, true)?;
            if wait {
                let stop = AtomicBool::new(false);
                transfer::drain_parallel(&e, e.cfg.transfers.concurrency, &stop)?;
            }
            let p = tierstore::proposals::get(&e, &id).unwrap_or(p);
            let v = tierstore::agent_tools::proposal_json(&p, 200);
            out(j, &v, || {
                println!(
                    "{} {} ({} of {} files ran)",
                    p.id,
                    p.state,
                    p.result.as_ref().and_then(|r| r.as_array()).map(|a| a.iter().filter(|x| x["ok"] == true).count()).unwrap_or(0),
                    p.eligible_files
                )
            });
        }
        Cmd::Reject { id } => {
            let p = tierstore::proposals::decide(&e, &id, false)?;
            out(j, &tierstore::agent_tools::proposal_json(&p, 0), || println!("{} rejected", p.id));
        }
        Cmd::Undo { target } => {
            let a = archive::resolve(&e.db(), &target, None)?;
            anyhow::ensure!(matches!(a.state.as_str(), "quarantined" | "evicted"), "{} is {}: nothing to undo", a.path, a.state);
            let cancel = AtomicBool::new(false);
            let ctl = backend::noop_ctl(&cancel);
            let o = restore::restore(&e, &a.id, &restore::Opts { dest: None, lease_minutes: 0, ctl: &ctl })?;
            tierstore::journal::log(&e.db(), &e.actor, "undo_eviction", Some(&a.path), Some(&a.id), json!({"method": o.method}))?;
            out(j, &serde_json::to_value(&o)?, || println!("restored {} ({})", o.path, o.method));
        }
        Cmd::Where { paths } => {
            let v: Vec<serde_json::Value> = paths
                .iter()
                .map(|p| {
                    let abs = tierstore::paths::absolute_lexical(p).unwrap_or_else(|_| p.clone());
                    tierstore::agent_tools::path_state(&e, &abs)
                })
                .collect();
            out(j, &json!(v), || {
                for x in &v {
                    println!(
                        "{}  {}{}",
                        x["state"].as_str().or(x["kind"].as_str()).unwrap_or("?"),
                        x["path"].as_str().unwrap_or(""),
                        x["next_action"].as_str().map(|n| format!("\n    {n}")).unwrap_or_default()
                    );
                }
            });
        }
        Cmd::Ui { start, open } => {
            let url = ui_url(&e, start)?;
            println!("{url}");
            if open {
                let _ = std::process::Command::new("/usr/bin/open").arg(&url).status();
            }
        }
        Cmd::Setup { roots, remote, replace_backend, service, offline } => {
            setup_cmd(&mut e, roots, remote, replace_backend, service, offline, j)?;
        }
        Cmd::Integrate { client, apply, remove, no_token, scopes, home, no_instructions, instructions, hook, check } => {
            if instructions {
                print!("{}", tierstore::integrations::agent_instructions());
                return Ok(());
            }
            let clients: Vec<String> = match client {
                Some(c) => vec![c],
                None => tierstore::onboard::CLIENTS.iter().map(|s| s.to_string()).collect(),
            };
            if check {
                let v: Vec<serde_json::Value> = clients.iter().map(|c| tierstore::onboard::check(c, home.as_deref())).collect::<Result<_>>()?;
                out(j, &json!(v), || v.iter().for_each(print_integration_check));
                return Ok(());
            }
            let opts = tierstore::onboard::IntegrateOpts {
                apply,
                remove,
                no_token,
                scopes: scopes.as_deref().map(tierstore::access::parse_scopes).transpose()?,
                skip_instructions: no_instructions,
                hook,
                home,
            };
            let mut res = vec![];
            for c in &clients {
                res.push(tierstore::onboard::integrate(&e, c, &opts)?);
            }
            out(j, &serde_json::to_value(&res)?, || {
                for p in &res {
                    println!(
                        "== {}: {}  (token: {}{})",
                        p.client,
                        p.command,
                        p.token,
                        if p.token == "none" {
                            String::new()
                        } else {
                            format!(", agent {}, scopes {}", p.agent_id.as_deref().unwrap_or(""), p.scopes.join(","))
                        }
                    );
                    for c in &p.changes {
                        println!("-- {} {} ({})", c.action, c.path, c.what);
                        if !c.diff.is_empty() {
                            println!("{}", c.diff);
                        }
                        if let Some(b) = &c.backup {
                            println!("   backup: {b}");
                        }
                    }
                    for n in &p.notes {
                        println!("   note: {n}");
                    }
                    println!(
                        "{}\n",
                        if p.applied {
                            "applied."
                        } else if p.changes.iter().all(|c| c.action == "unchanged") {
                            "already up to date."
                        } else {
                            "nothing written (dry run). Re-run with --apply to make these changes."
                        }
                    );
                }
            });
        }
        Cmd::Preflight { dir, restore, lease, reserve } => {
            let bytes = reserve.as_deref().map(tierstore::util::parse_bytes).transpose()?.unwrap_or(0);
            let dir = resolve_project_dir(&e, &dir)?;
            let p = tierstore::agent::preflight(&e, &dir, restore, lease, bytes, true)?;
            out(j, &serde_json::to_value(&p)?, || {
                println!(
                    "{}: {} free; {} file(s) not on disk ({}; {} to download){}",
                    p.path,
                    hb(p.disk_avail),
                    p.needs_restore.len(),
                    hb(p.needs_restore_bytes),
                    hb(p.download_bytes),
                    if p.fits { "" } else { " — DOES NOT FIT" }
                );
                for x in p.needs_restore.iter().take(20) {
                    println!(
                        "  {:>10}  {}  [{}]",
                        hb(x["size"].as_u64().unwrap_or(0)),
                        x["path"].as_str().unwrap_or(""),
                        x["availability"].as_str().unwrap_or("")
                    );
                }
                for r in &p.restored {
                    println!("  restored {} ({})", r["path"].as_str().unwrap_or(""), r["method"].as_str().unwrap_or(""));
                }
                for x in &p.problems {
                    println!("  problem: {}", x["message"].as_str().unwrap_or(""));
                }
                if let Some(r) = &p.reservation {
                    println!("  reserved {} until {} (id {})", hb(r.bytes), local_time(r.expires_at), r.reservation_id);
                }
                for s in &p.next_steps {
                    println!("→ {s}");
                }
            });
        }
        Cmd::Integrations => {
            let exe = tierstore::integrations::agent_exe();
            let s = tierstore::integrations::snippets(&exe);
            out(j, &s, || {
                println!("Claude Code (user scope):\n  {}\n", s["claude"].as_str().unwrap_or(""));
                println!(
                    "Claude Code optional SessionStart hook (add to ~/.claude/settings.json yourself):\n{}\n",
                    s["claude_hook_settings_json"].as_str().unwrap_or("")
                );
                println!("Codex (~/.codex/config.toml), or `{}`:\n{}", s["codex_cli"].as_str().unwrap_or(""), s["codex"].as_str().unwrap_or(""));
                println!("Antigravity (~/.gemini/config/mcp_config.json):\n{}\n", s["antigravity"].as_str().unwrap_or(""));
                println!("Other MCP clients:\n{}", s["generic"].as_str().unwrap_or(""));
                println!("\nNothing was modified. Archival from agents is off unless you run: tier policy set mcp.allow_archive true");
            });
        }
        Cmd::Context { dir } => {
            let dir = resolve_project_dir(&e, &dir)?;
            let v = tierstore::context::project_context(&e, &dir)?;
            out(j, &v, || {
                println!(
                    "{} ({}, {})",
                    v["path"].as_str().unwrap_or(""),
                    v["project"]["kind"].as_str().unwrap_or(""),
                    if v["project"]["active"] == true { "active" } else { "idle" }
                );
                println!(
                    "  local {}  cloud_only {}  quarantined {}  repro_present {}",
                    hb(v["tiers"]["local_bytes"].as_u64().unwrap_or(0)),
                    hb(v["tiers"]["cloud_only_bytes"].as_u64().unwrap_or(0)),
                    hb(v["tiers"]["quarantined_bytes"].as_u64().unwrap_or(0)),
                    hb(v["tiers"]["reproducible_present_bytes"].as_u64().unwrap_or(0))
                );
                if let Some(arr) = v["cloud_only_files"].as_array() {
                    if !arr.is_empty() {
                        println!("  cloud-only files ({}):", arr.len());
                        for f in arr.iter().take(10) {
                            println!("    {:>10}  {}", hb(f["size"].as_u64().unwrap_or(0)), f["path"].as_str().unwrap_or(""));
                        }
                    }
                }
                if let Some(arr) = v["reproducibles"].as_array() {
                    if !arr.is_empty() {
                        println!("  reproducibles ({}):", arr.len());
                        for r in arr.iter().take(10) {
                            println!(
                                "    [{:<11}] {:>10}  {}  ← {}",
                                r["state"].as_str().unwrap_or(""),
                                hb(r["size"].as_u64().unwrap_or(0)),
                                r["path"].as_str().unwrap_or(""),
                                r["recipe"].as_str().unwrap_or("")
                            );
                        }
                    }
                }
            });
        }
        Cmd::Explain { path } => {
            let abs = tierstore::paths::absolute_lexical(&path).unwrap_or(path);
            let v = tierstore::context::explain_path(&e, &abs)?;
            out(j, &v, || println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default()));
        }
        Cmd::Annotate { path, target_type, importance, sensitivity, provenance, summary, depends_on, tag } => {
            let abs = tierstore::paths::absolute_lexical(&path).unwrap_or(path);
            let ann = tierstore::context::annotate(
                &e,
                tierstore::context::AnnotateOpts {
                    target_type,
                    target_path: abs,
                    importance,
                    sensitivity,
                    provenance,
                    summary,
                    dependencies: depends_on,
                    tags: tag,
                },
            )?;
            out(j, &serde_json::to_value(&ann)?, || println!("annotated {} ({})", ann.target_path, ann.id));
        }
        Cmd::Repro { op } => match op {
            ReproOp::List { project, state, limit } => {
                let v = tierstore::repro::list(&e, project.as_ref().and_then(|p| p.to_str()), state.as_deref(), limit)?;
                out(j, &serde_json::to_value(&v)?, || {
                    for r in &v {
                        println!("[{:<11}] {:>10}  {:<14} {}  ({})", r.state, hb(r.size), r.category, r.path, r.recipe);
                    }
                });
            }
            ReproOp::Register { path, category, workdir, inputs, regen_cost_secs, note, command } => {
                let r = tierstore::repro::register(
                    &e,
                    tierstore::repro::RegisterOpts { path, category, recipe_argv: command, recipe_display: None, workdir, inputs, regen_cost_secs, note },
                )?;
                out(j, &serde_json::to_value(&r)?, || println!("registered {} ({}, {})", r.path, r.id, r.recipe));
            }
            ReproOp::Clean { target, yes } => {
                if !yes {
                    let r = tierstore::repro::get(&e, &target);
                    let v = json!({"dry_run": true, "target": target, "registered": r.ok()});
                    out(j, &v, || println!("dry run: pass --yes to quarantine {target} (24 h grace period)"));
                } else {
                    let cid = tierstore::repro::clean(&e, &target)?;
                    out(j, &json!({"cleaned": target, "cleanup_id": cid}), || println!("quarantined {target} (cleanup {cid})"));
                }
            }
            ReproOp::Regenerate { target, yes, no_restore_inputs, timeout } => {
                let v = tierstore::repro::regenerate(&e, &target, yes, !no_restore_inputs, false, timeout)?;
                out(j, &v, || println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default()));
            }
        },
        Cmd::Alerts { all } => {
            let v = tierstore::alerts::list(&e, all, 100)?;
            out(j, &serde_json::to_value(&v)?, || {
                if v.is_empty() {
                    println!("no active alerts");
                }
                for a in &v {
                    println!("[{:<8}] {} — {}\n   next: {}", a.severity, a.kind, a.message, a.next_action);
                }
            });
        }
        Cmd::Service { op } => service(&e, op, j)?,
        Cmd::Doctor { home } => doctor(&e, home.as_deref(), j)?,
        Cmd::Mcp | Cmd::Daemon { .. } | Cmd::Hook { .. } => unreachable!(),
    }
    Ok(())
}

fn full_id(e: &Engine, prefix: &str) -> Result<String> {
    anyhow::ensure!(prefix.len() >= 4 && prefix.chars().all(|c| c.is_ascii_hexdigit()), "transfer id must be hex (at least 4 chars)");
    let v: Vec<String> = {
        let db = e.db();
        let mut st = db.prepare("SELECT id FROM transfers WHERE id LIKE ?1")?;
        let x = st.query_map([format!("{prefix}%")], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
        x
    };
    match v.len() {
        1 => Ok(v[0].clone()),
        0 => bail!("no transfer {prefix}"),
        _ => bail!("ambiguous transfer id {prefix}"),
    }
}

fn print_status(v: &serde_json::Value) {
    let b = |x: &serde_json::Value| x.as_u64().map(hb).unwrap_or_else(|| "—".into());
    println!("disk         {} available of {}", b(&v["disk"]["avail"]), b(&v["disk"]["total"]));
    println!(
        "managed      {} files, {} logical / {} allocated in {} roots",
        v["managed"]["files"],
        b(&v["managed"]["logical_bytes"]),
        b(&v["managed"]["alloc_bytes"]),
        v["managed"]["roots"].as_array().map(|a| a.len()).unwrap_or(0)
    );
    println!("archive      {} files, {} verified in cloud", v["archive"]["artifacts"], b(&v["archive"]["verified_bytes"]));
    let sp = &v["space"];
    let q = &sp["quarantine"];
    println!("  uploaded, still on disk:   {}  (no space freed yet)", b(&sp["uploaded_still_local_bytes"]));
    println!(
        "  in local quarantine:       {} in {} items  (still on disk; {} purgeable now{})",
        b(&q["alloc_bytes"]),
        q["items"],
        b(&q["purgeable_now_bytes"]),
        q["next_purgeable_at"].as_i64().map(|t| format!(", next at {}", local_time(t))).unwrap_or_default()
    );
    println!("  reclaimed (deleted):       {}  (estimate; snapshots/clones may hold some)", b(&sp["reclaimed_bytes"]));
    let c = &v["cloud"];
    if c["available"] == true {
        println!("cloud        {}: {} free", c["backend"].as_str().unwrap_or(""), b(&c["free"]));
    } else {
        println!("cloud        {} unavailable: {}", c["backend"].as_str().unwrap_or(""), c["error"].as_str().unwrap_or(""));
    }
    let t = &v["transfers"];
    println!(
        "transfers    {} running, {} queued, {} failed, {} paused{}",
        t["active"],
        t["queued"],
        t["failed"],
        t["paused"],
        if t["globally_paused"] == true { " (ALL PAUSED)" } else { "" }
    );
    let bu = &v["budgets"];
    for vol in bu["local"]["volumes"].as_array().into_iter().flatten() {
        println!(
            "budget       keep {} free (target {}); {} pending purge{}",
            b(&vol["min_free"]),
            b(&vol["target_free"]),
            b(&vol["pending_purge"]),
            if vol["under_pressure"] == true { "  UNDER PRESSURE" } else { "" }
        );
    }
    let m = &bu["local"]["managed_roots"];
    if m["max_bytes"].as_u64().unwrap_or(0) > 0 {
        println!(
            "             managed roots use {} of {}{}",
            b(&m["used_bytes"]),
            b(&m["max_bytes"]),
            if m["over_budget"] == true { "  OVER BUDGET" } else { "" }
        );
    }
    let cb = &bu["cloud"];
    println!(
        "             cloud: tierstore holds {}; budget {}; keep {} free; headroom {}",
        b(&cb["tierstore_bytes"]),
        if cb["budget_bytes"].as_u64().unwrap_or(0) > 0 { b(&cb["budget_bytes"]) } else { "none".into() },
        b(&cb["keep_free_bytes"]),
        b(&cb["headroom_bytes"])
    );
    let au = &bu["automation"];
    println!(
        "automation   {}{}",
        if au["enabled"] == true || au["pressure_eviction"] == true { "on" } else { "off" },
        if au["paused"] == true { " (PAUSED)" } else { "" }
    );
    let d = &v["daemon"];
    println!("daemon       {}", if d["running"] == true { format!("running (pid {})", d["pid"]) } else { "not running".into() });
    if let Some(alerts) = v["alerts"].as_array() {
        for a in alerts {
            println!(
                "ALERT [{}] {}: {}\n             next: {}",
                a["severity"].as_str().unwrap_or("info"),
                a["kind"].as_str().unwrap_or(""),
                a["message"].as_str().unwrap_or(""),
                a["next_action"].as_str().unwrap_or("")
            );
        }
    }
}

/// Local wall-clock time for a unix timestamp (uses /bin/date so no tz database is bundled).
fn local_time(t: i64) -> String {
    std::process::Command::new("/bin/date")
        .args(["-r", &t.to_string(), "+%Y-%m-%d %H:%M"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| format!("@{t}"))
}

fn print_plan(p: &plan::Plan, limit: usize) {
    let s = &p.summary;
    println!("plan {}  (dry run — nothing has been changed)", p.id);
    println!("  estimated reclaimable:     {}  (allocated blocks; freed only after quarantine is purged)", hb(s.reclaimable_bytes));
    println!("    archive + evict:         {} logical", hb(s.archive_bytes));
    println!("    clean regenerable dirs:  {}", hb(s.clean_bytes));
    println!("    deduplicate (APFS clone):{}", hb(s.dedupe_bytes));
    println!("  upload volume:             {} ({} avoided as duplicates)", hb(s.transfer_bytes), hb(s.duplicate_upload_bytes_avoided));
    println!("  estimated upload time:     {} at {}/s ({})", tierstore::util::fmt_duration(s.est_transfer_seconds), hb(s.throughput_bps), s.throughput_source);
    println!("  cloud required / free:     {} / {}", hb(s.cloud_required_bytes), s.cloud_free_bytes.map(hb).unwrap_or_else(|| "unknown".into()));
    println!("  protected: {}   needs review: {}", s.protected_count, s.review_count);
    println!("items:");
    for i in p.items.iter().take(limit) {
        println!(
            "  #{:<4} {:<13} {:>10}  {}\n         {}{}",
            i.id,
            i.action,
            hb(i.alloc_size),
            i.path,
            i.reason,
            i.risk.as_ref().map(|r| format!("  [risk: {r}]")).unwrap_or_default()
        );
    }
    if p.items.len() > limit {
        println!("  … {} more (tier plan show --all)", p.items.len() - limit);
    }
    if !p.excluded.is_empty() {
        println!("excluded (sample):");
        for x in p.excluded.iter().take(15) {
            println!("  {}  — {}", x.path, x.reason);
        }
    }
    println!("risks:");
    for r in &p.risks {
        println!("  - {r}");
    }
    println!("execute: tier plan execute {} --items 0,1,… --yes   (or --all --yes)", p.id);
}

fn print_gdrive_setup() {
    println!(
        r#"Google Drive via rclone — least-privilege setup

1. Install rclone:            brew install rclone
2. Create your own Google OAuth client (rclone's shared client is being retired and is
   heavily rate-limited): https://rclone.org/drive/#making-your-own-client-id
   Use an OAuth "Desktop app" client; you only need the Drive API enabled.
3. Create a dedicated remote with the drive.file scope (rclone can only see files it creates):
     rclone config create tierstore-gdrive drive scope=drive.file client_id=<ID> client_secret=<SECRET>
   This opens your browser for Google sign-in. Tokens stay in rclone's config file
   (~/.config/rclone/rclone.conf, mode 0600); tierstore never reads them. Optionally encrypt
   that file with `rclone config` → "Set configuration password" and export RCLONE_CONFIG_PASS
   for the daemon.
4. Point tierstore at a dedicated folder:
     tier backend set-rclone tierstore-gdrive:tierstore
     tier backend check
Optional client-side encryption: create an rclone `crypt` remote wrapping the drive remote and
use it instead (e.g. tierstore-crypt:). Losing the crypt password makes archives unrecoverable.
With crypt, Drive's MD5 covers the encrypted bytes, so tierstore verifies by full read-back."#
    );
}

fn service(e: &Engine, op: ServiceOp, j: bool) -> Result<()> {
    use tierstore::service as svc;
    match op {
        ServiceOp::Install { exe } => {
            let prog = svc::choose_program(&svc::home()?, exe.as_deref())?;
            println!("{}", svc::install(e, &prog)?);
        }
        ServiceOp::Restart => println!("{}", svc::restart()?),
        ServiceOp::Uninstall => println!("{}", svc::uninstall()?),
        ServiceOp::Status => {
            let v = svc::status(e)?;
            out(j, &v, || {
                println!("plist:    {} ({})", v["plist"].as_str().unwrap_or(""), if v["installed"] == true { "installed" } else { "not installed" });
                if let Some(p) = v["program"].as_str() {
                    println!("program:  {p} ({})", v["program_version"].as_str().unwrap_or("not runnable"));
                }
                println!("loaded:   {}", v["loaded"]);
                let d = &v["daemon"];
                println!(
                    "daemon:   {}",
                    if d["running"] == true {
                        format!("running, pid {}, {}", d["pid"], d["version"].as_str().unwrap_or("unknown build"))
                    } else {
                        "not running".into()
                    }
                );
                for p in v["problems"].as_array().into_iter().flatten() {
                    println!("PROBLEM:  {}", p.as_str().unwrap_or(""));
                }
            });
        }
    }
    Ok(())
}

fn doctor(e: &Engine, home: Option<&std::path::Path>, j: bool) -> Result<()> {
    let ok = tierstore::db::healthy(&e.db())?;
    let mut r = tierstore::setup::report(e, home.is_none());
    r["database"] = json!(if ok { "ok" } else { "corrupt" });
    let mut ints = vec![];
    for c in tierstore::onboard::CLIENTS {
        match tierstore::onboard::check(c, home) {
            Ok(v) => ints.push(v),
            Err(err) => ints.push(json!({"client": c, "ok": false, "error": format!("{err:#}")})),
        }
    }
    r["integrations"] = json!(ints);
    out(j, &r, || {
        if !ok {
            println!("DATABASE CORRUPT — run `tier recover --rebuild --fresh-db`");
        }
        print_checklist(&r);
        println!("\nAgent integrations:");
        for i in &ints {
            print_integration_check(i);
        }
    });
    Ok(())
}

fn print_integration_check(i: &serde_json::Value) {
    let c = i["client"].as_str().unwrap_or("?");
    if i["entry"] == false {
        println!("  [ -  ] {c:<12} not connected (optional) → {}", i["next_action"].as_str().unwrap_or(""));
        return;
    }
    let h = &i["handshake"];
    let mark = if i["ok"] == true { "ok  " } else { "FAIL" };
    if let Some(err) = h["error"].as_str().or(i["error"].as_str()) {
        println!("  [{mark}] {c:<12} {err}");
        return;
    }
    println!(
        "  [{mark}] {c:<12} MCP {} · {} tools · {} · instructions {} ({} ms)",
        h["protocol_version"].as_str().unwrap_or("?"),
        h["tools"],
        if h["identity_ok"] == true {
            format!("as {}", h["actor"].as_str().unwrap_or("?"))
        } else {
            format!("identity FAILED: {}", h["identity_error"].as_str().unwrap_or(""))
        },
        if i["instructions"] == true { "installed" } else { "MISSING" },
        h["elapsed_ms"]
    );
    if let Some(w) = i["warning"].as_str() {
        println!("         ! {w}");
    }
}

fn human_age(s: i64) -> String {
    match s {
        s if s < 90 => format!("{s} s"),
        s if s < 5400 => format!("{} min", s / 60),
        s if s < 172800 => format!("{} h", s / 3600),
        s => format!("{} d", s / 86400),
    }
}

fn print_checklist(r: &serde_json::Value) {
    println!("tier {}   data: {}", r["version"].as_str().unwrap_or(""), r["data_dir"].as_str().unwrap_or(""));
    for i in r["items"].as_array().into_iter().flatten() {
        let mark = match i["ok"].as_bool() {
            Some(true) => "ok  ",
            Some(false) => "TODO",
            None => " -  ",
        };
        println!("[{mark}] {:<34} {}", i["label"].as_str().unwrap_or(""), i["detail"].as_str().unwrap_or(""));
        if let Some(a) = i["action"].as_str() {
            println!("       → {a}");
        }
    }
    println!();
    let b = &r["backend"];
    if b["configured"] == true {
        let lk = &b["last_known"]["connectivity"];
        let last = match (lk["ok"].as_bool(), lk["age_s"].as_i64()) {
            (Some(ok), Some(age)) => format!("{} {} ago", if ok { "reachable" } else { "UNREACHABLE" }, human_age(age)),
            _ => "never checked".into(),
        };
        let fresh = match b["verified"]["ok"].as_bool() {
            Some(true) => format!("reachable ({} ms)", b["verified"]["elapsed_ms"]),
            Some(false) => format!("FAILED ({})", b["verified"]["category"].as_str().unwrap_or("?")),
            None => "not checked (--offline)".into(),
        };
        println!("Backend: configured {}; last known before this run: {last}; checked now: {fresh}", b["target"].as_str().unwrap_or(""));
    }
    if r["ready"] == true && r["readiness"] == "ready_unverified" {
        println!("Ready (backend reachability NOT verified this run). Next: `tier doctor` to check it live.");
    } else if r["ready"] == true {
        println!("Ready. Next: `tier scan`, then `tier plan` to review what could move (nothing moves without your approval).");
    } else if let Some(a) = r["next_action"].as_str() {
        println!("Next step: {a}");
    }
}

fn setup_cmd(e: &mut Engine, roots: Vec<PathBuf>, remote: Option<String>, replace_backend: bool, install_service: bool, offline: bool, j: bool) -> Result<()> {
    let mut changes: Vec<String> = vec![];
    if let Some(r) = remote {
        changes.push(tierstore::setup::set_rclone_backend(e, &r, replace_backend)?);
    }
    for r in roots {
        match e.add_root(&r, false) {
            Ok(p) => changes.push(format!("managing {}", p.display())),
            Err(x) => bail!("cannot add {}: {x:#}", r.display()),
        }
    }
    if install_service {
        let prog = tierstore::service::choose_program(&tierstore::service::home()?, None)?;
        changes.push(tierstore::service::install(e, &prog)?);
    }
    let mut r = tierstore::setup::report(e, !offline);
    r["changes"] = json!(changes);
    out(j, &r, || {
        for c in &changes {
            println!("• {c}");
        }
        if !changes.is_empty() {
            println!();
        }
        print_checklist(&r);
    });
    Ok(())
}

/// URL of the running UI; with `start`, launch a detached daemon first if none is running.
fn ui_url(e: &Engine, start: bool) -> Result<String> {
    let read = || -> Option<u64> {
        let info: serde_json::Value = std::fs::read(e.data_dir.join("daemon.json")).ok().and_then(|d| serde_json::from_slice(&d).ok())?;
        info["pid"].as_i64().filter(|p| tierstore::fsutil::pid_alive(*p))?;
        info["ui_port"].as_u64()
    };
    if read().is_none() {
        if !start {
            let svc = tierstore::service::plist_path(&tierstore::service::home()?).exists();
            bail!(
                "the tierstore daemon is not running, so there is no UI to open.\n  {}\n  or for this login session only: tier ui --start",
                if svc { "the service is installed but stopped: tier service restart" } else { "start it at login: tier service install" }
            );
        }
        use std::os::unix::process::CommandExt;
        let log = std::fs::OpenOptions::new().create(true).append(true).open(e.data_dir.join("daemon.log"))?;
        let mut c = std::process::Command::new(std::env::current_exe()?);
        c.arg("daemon").stdin(std::process::Stdio::null()).stdout(log.try_clone()?).stderr(log);
        unsafe {
            c.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        c.spawn().context("start daemon")?;
        let t0 = std::time::Instant::now();
        while read().is_none() {
            anyhow::ensure!(t0.elapsed().as_secs() < 15, "the daemon did not start within 15 s; see {}", e.data_dir.join("daemon.log").display());
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        eprintln!("started a background daemon for this session (it stops at logout; `tier service install` makes it permanent)");
    }
    let port = read().context("daemon vanished")?;
    Ok(format!("http://127.0.0.1:{port}/#token={}", tierstore::server::token(&e.data_dir)?))
}

fn now_ts() -> i64 {
    tierstore::util::now()
}

fn reclaim_cmd(e: &Engine, ids: Vec<String>, yes: bool, j: bool) -> Result<()> {
    let items = archive::reclaim_candidates(e)?;
    let sel: Vec<&archive::ReclaimItem> = items.iter().filter(|i| ids.is_empty() || ids.contains(&i.id)).collect();
    if !yes {
        let snaps = e.guard.roots().first().and_then(|r| archive::local_snapshot_count(r));
        let v = json!({"items": sel, "estimated_bytes": sel.iter().map(|i| i.alloc_bytes).sum::<u64>(), "local_snapshots": snaps});
        out(j, &v, || {
            if sel.is_empty() {
                println!("nothing in quarantine: no local space is waiting to be freed");
                return;
            }
            println!("These quarantined items still occupy disk space and would be deleted locally:");
            for i in &sel {
                let what = if i.kind == "archived_file" { "verified cloud copy" } else { "regenerable — rebuild with its package manager" };
                println!(
                    "  {:>10}  {}  [{}; {}]",
                    hb(i.alloc_bytes),
                    i.path,
                    what,
                    if i.purgeable_now { "grace period over".to_string() } else { format!("grace ends {}", local_time(i.purgeable_at)) }
                );
            }
            println!("estimated space returned: {} (blocks currently allocated)", hb(sel.iter().map(|i| i.alloc_bytes).sum()));
            println!("Each archived file is re-hashed and its cloud copy re-verified first; anything that fails stays in quarantine.");
            println!("After this, an archived file exists ONLY in the cloud. This is not a backup.");
            if let Some(n) = snaps.filter(|n| *n > 0) {
                println!("note: {n} APFS local snapshot(s) exist; their blocks are released only when the snapshots expire.");
            }
            println!("Re-run with --yes to free this space now{}.", if ids.is_empty() { "" } else { " (selected ids only)" });
        });
        return Ok(());
    }
    let r = archive::reclaim_now(e, if ids.is_empty() { None } else { Some(&ids) })?;
    out(j, &serde_json::to_value(&r)?, || {
        println!("deleted {} item(s) locally; estimated {} returned", r.purged.len(), hb(r.estimated_freed_bytes));
        if let (Some(a), Some(b)) = (r.avail_before, r.avail_after) {
            println!("measured free space: {} → {} ({}{}; other activity also changes this)", hb(a), hb(b), if b >= a { "+" } else { "-" }, hb(b.abs_diff(a)));
        }
        for k in &r.kept {
            println!("  kept: {k}");
        }
    });
    Ok(())
}

/// Accept either a directory or a bare project name (basename of a known project).
fn resolve_project_dir(e: &Engine, d: &Path) -> Result<PathBuf> {
    if d.components().count() > 1 || d.exists() {
        return Ok(d.to_path_buf());
    }
    let name = d.to_string_lossy();
    let paths: Vec<String> = {
        let db = e.db();
        let mut st = db.prepare("SELECT path FROM projects")?;
        let v = st.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    let hits: Vec<&String> = paths.iter().filter(|p| Path::new(p).file_name().map(|n| n.to_string_lossy() == name).unwrap_or(false)).collect();
    match hits.as_slice() {
        [one] => Ok(PathBuf::from(one)),
        [] => bail!("no directory or known project named `{name}` (see `tier projects`)"),
        many => bail!("project name `{name}` is ambiguous: {}", many.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")),
    }
}
