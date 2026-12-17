//! Reproducible artifacts registry, safe quarantine cleaning, and verified regeneration.
//!
//! Covers both auto-detected regenerable directories (`target/`, `node_modules/`, `.venv/`,
//! `.cargo-home/`) and agent/user-registered reproducible outputs (compiled binaries, build
//! caches, preprocessed `.npy` caches, synthetic datasets with a recorded recipe and inputs).
//!
//! Security:
//! - Recipes are stored and executed as `argv` vectors (`Command::new(&argv[0]).args(&argv[1..])`),
//!   never passed through a shell (`sh -c`).
//! - All target paths, working directories, and inputs must stay inside managed roots.
//! - Direct execution from MCP requires BOTH `mcp.allow_regenerate = true` and the `regenerate`
//!   scope, and enforces a strict build-tool allowlist without inline-eval flags (`-c`/`-e`).

use crate::archive;
use crate::classify;
use crate::engine::Engine;
use crate::fsutil;
use crate::util::now;
use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MCP_ALLOWED_TOOLS: &[&str] =
    &["cargo", "npm", "pnpm", "yarn", "bun", "pip", "pip3", "uv", "poetry", "python3", "make", "cmake", "swift", "go", "gradle", "huggingface-cli", "hf"];

const FORBIDDEN_BINS: &[&str] =
    &["sh", "bash", "zsh", "dash", "fish", "csh", "tcsh", "ksh", "osascript", "env", "sudo", "su", "doas", "eval", "exec", "xargs", "curl", "wget", "rm"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reproducible {
    pub id: String,
    pub path: String,
    pub kind: String,
    pub category: String,
    pub recipe: String,
    pub recipe_argv: Vec<String>,
    pub workdir: Option<String>,
    pub inputs: Vec<String>,
    pub regen_cost_secs: u64,
    pub size: u64,
    pub state: String,
    pub cleanup_id: Option<String>,
    pub verified_inputs_hash: Option<String>,
    pub source: String,
    pub note: Option<String>,
    pub last_cleaned_at: Option<i64>,
    pub last_regenerated_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

const COLS: &str = "id,path,kind,category,recipe,recipe_argv,workdir,inputs,regen_cost_secs,size,state,cleanup_id,verified_inputs_hash,source,note,last_cleaned_at,last_regenerated_at,created_at,updated_at";

fn from_row(r: &Row) -> rusqlite::Result<Reproducible> {
    let argv_s: String = r.get(5)?;
    let inputs_s: String = r.get(7)?;
    Ok(Reproducible {
        id: r.get(0)?,
        path: r.get(1)?,
        kind: r.get(2)?,
        category: r.get(3)?,
        recipe: r.get(4)?,
        recipe_argv: serde_json::from_str(&argv_s).unwrap_or_default(),
        workdir: r.get(6)?,
        inputs: serde_json::from_str(&inputs_s).unwrap_or_default(),
        regen_cost_secs: r.get::<_, i64>(8)?.max(1) as u64,
        size: r.get::<_, i64>(9)?.max(0) as u64,
        state: r.get(10)?,
        cleanup_id: r.get(11)?,
        verified_inputs_hash: r.get(12)?,
        source: r.get(13)?,
        note: r.get(14)?,
        last_cleaned_at: r.get(15)?,
        last_regenerated_at: r.get(16)?,
        created_at: r.get(17)?,
        updated_at: r.get(18)?,
    })
}

pub struct RegisterOpts {
    pub path: PathBuf,
    pub category: String,
    pub recipe_argv: Vec<String>,
    pub recipe_display: Option<String>,
    pub workdir: Option<PathBuf>,
    pub inputs: Vec<PathBuf>,
    pub regen_cost_secs: u64,
    pub note: Option<String>,
}

/// Validate a recipe argv vector: non-empty, no shell binaries, no NULs, and if `strict_mcp`
/// only allow known build/package tools with strict per-tool subcommand/flag allowlists.
pub fn validate_argv(argv: &[String], strict_mcp: bool) -> Result<()> {
    anyhow::ensure!(!argv.is_empty(), "recipe_argv must not be empty");
    for arg in argv {
        anyhow::ensure!(!arg.contains('\0'), "recipe argument contains NUL byte");
    }
    let raw_bin = &argv[0];
    let bin = raw_bin.trim();
    anyhow::ensure!(!bin.is_empty(), "recipe executable must not be empty");
    anyhow::ensure!(raw_bin == bin, "recipe executable must not have leading or trailing whitespace");
    let base = Path::new(bin).file_name().and_then(|s| s.to_str()).unwrap_or(bin);
    if FORBIDDEN_BINS.contains(&base) {
        bail!("refusing shell/destructive executable {bin:?} in regeneration recipe");
    }
    if strict_mcp {
        anyhow::ensure!(!bin.contains('/'), "MCP recipes must use bare executable names (paths not allowed: {bin:?})");
        anyhow::ensure!(MCP_ALLOWED_TOOLS.contains(&bin), "executable {bin:?} is not in the MCP regeneration allowlist ({})", MCP_ALLOWED_TOOLS.join(", "));
        let rest = &argv[1..];
        let has_url = |args: &[String]| {
            args.iter().any(|a| {
                let l = a.to_ascii_lowercase();
                l.contains("http://")
                    || l.contains("https://")
                    || l.contains("ftp://")
                    || l.starts_with("git+")
                    || l.starts_with("ssh://")
                    || l.starts_with("file:")
            })
        };
        anyhow::ensure!(!has_url(rest), "remote/file URLs are not allowed in MCP regeneration arguments");
        let sub = rest.first().map(|s| s.as_str()).unwrap_or("");
        match bin {
            "cargo" => {
                anyhow::ensure!(matches!(sub, "build" | "check" | "fetch"), "MCP cargo recipes only allow build | check | fetch");
                anyhow::ensure!(
                    !rest.iter().any(|a| a == "--config"
                        || a.starts_with("--config=")
                        || a == "-Z"
                        || a.starts_with("-Z")
                        || a == "--target-dir"
                        || a.starts_with("--target-dir=")),
                    "disallowed cargo flag in MCP recipe"
                );
            }
            "npm" | "pnpm" | "yarn" | "bun" => {
                anyhow::ensure!(matches!(sub, "ci" | "install"), "MCP JS package manager recipes only allow ci | install");
                anyhow::ensure!(
                    !rest.iter().any(|a| a.starts_with("--registry") || a.starts_with("--script-shell") || a.starts_with("--prefix")),
                    "disallowed JS package manager flag in MCP recipe"
                );
            }
            "uv" => {
                anyhow::ensure!(sub == "sync", "MCP uv recipes only allow `uv sync`");
                anyhow::ensure!(
                    !rest.iter().any(|a| a.starts_with("--index-url")
                        || a.starts_with("--extra-index-url")
                        || a.starts_with("--find-links")
                        || a == "-p"
                        || a.starts_with("--python")),
                    "disallowed uv flag in MCP recipe"
                );
            }
            "poetry" => {
                anyhow::ensure!(sub == "install", "MCP poetry recipes only allow `poetry install`");
            }
            "pip" | "pip3" => {
                validate_pip_args(rest)?;
            }
            "python3" => {
                anyhow::ensure!(rest.len() >= 2 && rest[0] == "-m", "MCP python3 recipes must start with `-m <module>`");
                let module = rest[1].as_str();
                match module {
                    "venv" | "build" => {
                        anyhow::ensure!(!rest[2..].iter().any(|a| a == "-c" || a.starts_with("-c") || a == "--command"), "inline execution flags disallowed");
                    }
                    "pip" => {
                        validate_pip_args(&rest[2..])?;
                    }
                    _ => bail!("MCP python3 recipes only allow -m venv | build | pip"),
                }
            }
            "make" => {
                for a in rest {
                    anyhow::ensure!(!a.contains('='), "variable overrides (`=`) are disallowed in MCP make recipes");
                    if a.starts_with('-') {
                        let is_j = a == "-j" || (a.starts_with("-j") && a[2..].chars().all(|c| c.is_ascii_digit()));
                        anyhow::ensure!(is_j, "disallowed make flag {a:?} in MCP recipe");
                    }
                }
            }
            "cmake" => {
                anyhow::ensure!(rest.len() >= 2 && sub == "--build", "MCP cmake recipes only allow `cmake --build <dir>`");
                anyhow::ensure!(!rest.iter().any(|a| a == "-P" || a == "-E" || a.starts_with("-D")), "disallowed cmake flag in MCP recipe");
            }
            "go" => {
                let ok_go = sub == "build" || (sub == "mod" && matches!(rest.get(1).map(|s| s.as_str()), Some("download" | "tidy")));
                anyhow::ensure!(ok_go, "MCP go recipes only allow `go build` or `go mod download|tidy`");
                anyhow::ensure!(
                    !rest.iter().any(|a| a == "-exec"
                        || a.starts_with("-exec=")
                        || a == "-toolexec"
                        || a.starts_with("-toolexec=")
                        || a == "-overlay"
                        || a.starts_with("-overlay=")
                        || a == "-modfile"
                        || a.starts_with("-modfile=")),
                    "disallowed go flag in MCP recipe"
                );
            }
            "swift" => {
                let ok_sw = sub == "build" || (sub == "package" && rest.get(1).map(|s| s.as_str()) == Some("resolve"));
                anyhow::ensure!(ok_sw, "MCP swift recipes only allow `swift build` or `swift package resolve`");
                anyhow::ensure!(!rest.iter().any(|a| a == "-e" || a.starts_with("-e")), "disallowed swift flag in MCP recipe");
            }
            "gradle" => {
                anyhow::ensure!(matches!(sub, "build" | "assemble" | "classes"), "MCP gradle recipes only allow build | assemble | classes");
                anyhow::ensure!(
                    !rest.iter().any(|a| a.starts_with("--init-script") || a == "-I" || a.starts_with("-P") || a.starts_with("-D")),
                    "disallowed gradle flag in MCP recipe"
                );
            }
            "huggingface-cli" | "hf" => {
                anyhow::ensure!(sub == "download", "MCP hf recipes only allow `download`");
                anyhow::ensure!(!rest.iter().any(|a| a.starts_with("--token")), "disallowed hf flag in MCP recipe");
            }
            _ => bail!("unsupported MCP tool {bin:?}"),
        }
    }
    Ok(())
}

fn validate_pip_args(args: &[String]) -> Result<()> {
    anyhow::ensure!(args.first().map(|s| s.as_str()) == Some("install"), "MCP pip recipes only allow `pip install -r <requirements>`");
    let has_req = args.iter().any(|a| a == "-r" || a == "--requirement" || a.starts_with("--requirement="));
    anyhow::ensure!(has_req, "MCP pip install must specify `-r <requirements>`");
    for a in &args[1..] {
        anyhow::ensure!(
            !(a == "-e" || a == "--editable" || a.starts_with("--index-url") || a.starts_with("--extra-index-url") || a.starts_with("--find-links")),
            "disallowed pip flag {a:?} in MCP recipe"
        );
    }
    Ok(())
}

/// Upsert an auto-detected regenerable directory during scan. Preserves user/agent-registered
/// entries and preserves `quarantined` / `cleaned` / `regenerating` states.
pub fn sync_auto(e: &Engine, dir: &Path, category: &str, size: u64, inferred: Option<&classify::InferredRecipe>) -> Result<()> {
    let ps = dir.to_string_lossy().to_string();
    let t = now();
    let (recipe, argv_json, workdir, inputs_json, cost) = match inferred {
        Some(r) => (
            r.recipe.clone(),
            serde_json::to_string(&r.argv)?,
            Some(r.workdir.to_string_lossy().to_string()),
            serde_json::to_string(&r.inputs)?,
            r.regen_cost_secs as i64,
        ),
        None => {
            ("recreated automatically on next run".to_string(), "[]".to_string(), dir.parent().map(|p| p.to_string_lossy().to_string()), "[]".to_string(), 15)
        }
    };
    let db = e.db();
    let existing: Option<(String, String, String)> =
        db.query_row("SELECT id, source, state FROM reproducibles WHERE path=?1", [&ps], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
    match existing {
        Some((id, src, st)) if src == "auto" => {
            // Do not overwrite quarantined/regenerating state; if it's back on disk after being cleaned, mark present.
            let next_state = if st == "cleaned" { "present" } else { st.as_str() };
            db.execute(
                "UPDATE reproducibles SET category=?1, recipe=?2, recipe_argv=?3, workdir=?4, inputs=?5, regen_cost_secs=?6, size=?7, state=?8, updated_at=?9 WHERE id=?10",
                params![category, recipe, argv_json, workdir, inputs_json, cost, size as i64, next_state, t, id],
            )?;
        }
        Some((id, _src, st)) => {
            // Custom entry: update size and mark present if cleaned artifact returned on disk.
            let next_state = if st == "cleaned" { "present" } else { st.as_str() };
            db.execute("UPDATE reproducibles SET size=?1, state=?2, updated_at=?3 WHERE id=?4", params![size as i64, next_state, t, id])?;
        }
        None => {
            let id = crate::util::rand_id();
            db.execute(
                "INSERT INTO reproducibles(id,path,kind,category,recipe,recipe_argv,workdir,inputs,regen_cost_secs,size,state,source,created_at,updated_at)
                 VALUES(?1,?2,'dir',?3,?4,?5,?6,?7,?8,?9,'present','auto',?10,?10)",
                params![id, ps, category, recipe, argv_json, workdir, inputs_json, cost, size as i64, t],
            )?;
        }
    }
    Ok(())
}

/// Register a reproducible output (file or directory) with its inputs and regeneration recipe.
pub fn register(e: &Engine, opts: RegisterOpts) -> Result<Reproducible> {
    let from_agent = e.actor.starts_with("agent:") || e.actor.starts_with("mcp:");
    validate_argv(&opts.recipe_argv, from_agent)?;

    let (full, root) =
        if std::fs::symlink_metadata(&opts.path).is_ok() { e.guard.check_existing(&opts.path)? } else { e.guard.check_destination(&opts.path)? };
    let meta = std::fs::symlink_metadata(&full).ok();
    let kind = match &meta {
        Some(m) if m.file_type().is_symlink() => bail!("symlinks cannot be registered as reproducibles"),
        Some(m) if m.is_dir() => "dir",
        Some(m) if m.is_file() => "file",
        Some(_) => bail!("unsupported file type at {}", full.display()),
        None => "file",
    };
    // Never mark git-tracked files as disposable/regenerable.
    if kind == "file" && inside_git_tracked(&full, &root)? {
        bail!("{} is tracked by git; git-tracked files cannot be registered for cleanup", full.display());
    }

    let workdir = match opts.workdir {
        Some(w) => {
            let cw = std::fs::canonicalize(&w).with_context(|| format!("resolve workdir {}", w.display()))?;
            anyhow::ensure!(cw.is_dir(), "workdir is not a directory: {}", cw.display());
            anyhow::ensure!(e.guard.root_of(&cw).is_some(), "workdir outside managed roots: {}", cw.display());
            anyhow::ensure!(!e.guard.is_protected(&cw) && !e.guard.is_excluded(&cw), "workdir is protected or excluded: {}", cw.display());
            cw
        }
        None => {
            let p = full.parent().context("path has no parent")?;
            if p.exists() {
                let cp = std::fs::canonicalize(p)?;
                anyhow::ensure!(e.guard.root_of(&cp).is_some(), "parent directory outside managed roots");
                anyhow::ensure!(!e.guard.is_protected(&cp) && !e.guard.is_excluded(&cp), "workdir is protected or excluded: {}", cp.display());
                cp
            } else {
                root.clone()
            }
        }
    };

    let mut canonical_inputs = Vec::with_capacity(opts.inputs.len());
    for inp in &opts.inputs {
        let (ci, _) = if std::fs::symlink_metadata(inp).is_ok() { e.guard.check_existing(inp)? } else { e.guard.check_destination(inp)? };
        canonical_inputs.push(ci.to_string_lossy().to_string());
    }
    let inputs_hash = hash_inputs(&canonical_inputs);
    let size = match &meta {
        Some(m) if m.is_dir() => fsutil::dir_usage(&full).0,
        Some(m) => m.len(),
        None => 0,
    };
    let ps = full.to_string_lossy().to_string();
    let recipe_display = opts.recipe_display.unwrap_or_else(|| opts.recipe_argv.join(" "));
    let argv_json = serde_json::to_string(&opts.recipe_argv)?;
    let inputs_json = serde_json::to_string(&canonical_inputs)?;
    let t = now();
    let id = {
        let db = e.db();
        let existing: Option<String> = db.query_row("SELECT id FROM reproducibles WHERE path=?1", [&ps], |r| r.get(0)).optional()?;
        if let Some(id) = existing {
            db.execute(
                "UPDATE reproducibles SET kind=?1, category=?2, recipe=?3, recipe_argv=?4, workdir=?5, inputs=?6, regen_cost_secs=?7, size=?8,
                 verified_inputs_hash=?9, source=?10, note=?11, updated_at=?12 WHERE id=?13",
                params![
                    kind,
                    opts.category,
                    recipe_display,
                    argv_json,
                    workdir.to_string_lossy(),
                    inputs_json,
                    opts.regen_cost_secs.max(1) as i64,
                    size as i64,
                    inputs_hash,
                    e.actor,
                    opts.note,
                    t,
                    id
                ],
            )?;
            id
        } else {
            let id = crate::util::rand_id();
            let state = if meta.is_some() { "present" } else { "cleaned" };
            db.execute(
                "INSERT INTO reproducibles(id,path,kind,category,recipe,recipe_argv,workdir,inputs,regen_cost_secs,size,state,verified_inputs_hash,source,note,created_at,updated_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?15)",
                params![
                    id,
                    ps,
                    kind,
                    opts.category,
                    recipe_display,
                    argv_json,
                    workdir.to_string_lossy(),
                    inputs_json,
                    opts.regen_cost_secs.max(1) as i64,
                    size as i64,
                    state,
                    inputs_hash,
                    e.actor,
                    opts.note,
                    t
                ],
            )?;
            id
        }
    };
    e.log(
        "reproducible_registered",
        Some(&ps),
        None,
        serde_json::json!({"reproducible_id": id, "kind": kind, "category": opts.category, "recipe": recipe_display, "inputs": canonical_inputs.len()}),
    );
    crate::context::refresh_catalog_for(e, &full);
    get(e, &id)
}

pub fn get(e: &Engine, id_or_path: &str) -> Result<Reproducible> {
    let db = e.db();
    if let Some(r) = db.query_row(&format!("SELECT {COLS} FROM reproducibles WHERE id=?1"), [id_or_path], from_row).optional()? {
        return Ok(r);
    }
    let p = crate::paths::absolute_lexical(Path::new(id_or_path))?;
    let canon = p.parent().and_then(|d| std::fs::canonicalize(d).ok()).zip(p.file_name()).map(|(d, n)| d.join(n));
    for cand in std::iter::once(&p).chain(canon.iter()) {
        if let Some(r) = db.query_row(&format!("SELECT {COLS} FROM reproducibles WHERE path=?1"), [cand.to_string_lossy()], from_row).optional()? {
            return Ok(r);
        }
    }
    bail!("no reproducible entry for {id_or_path}")
}

pub fn list(e: &Engine, project_prefix: Option<&str>, state: Option<&str>, limit: i64) -> Result<Vec<Reproducible>> {
    let plike = project_prefix.map(|p| {
        let c = std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
        format!("{}/%", crate::scan::like_escape(&c.to_string_lossy()))
    });
    let db = e.db();
    let mut st = db.prepare(&format!(
        "SELECT {COLS} FROM reproducibles WHERE (?1 IS NULL OR state=?1) AND (?2 IS NULL OR path LIKE ?2 ESCAPE '\\') ORDER BY size DESC, updated_at DESC LIMIT ?3"
    ))?;
    let v = st.query_map(params![state, plike, limit], from_row)?.collect::<Result<Vec<_>, _>>()?;
    Ok(v)
}

/// Move a regenerable directory or registered reproducible file into quarantine.
/// Returns the `cleanups` row id (for `undo_clean` / `reclaim`).
pub fn clean(e: &Engine, id_or_path: &str) -> Result<String> {
    let entry = get(e, id_or_path).ok();
    let target = entry.as_ref().map(|r| PathBuf::from(&r.path)).unwrap_or_else(|| PathBuf::from(id_or_path));
    let (full, root) = e.guard.check_existing(&target)?;
    let m = std::fs::symlink_metadata(&full)?;
    anyhow::ensure!(!m.file_type().is_symlink(), "refusing to clean a symlink");

    // If declared inputs exist on the reproducible record, confirm every input is available on disk
    // (or archived in the cloud so it remains recoverable) before removing the output locally.
    if let Some(r) = &entry {
        ensure_inputs_recoverable(e, &r.inputs)?;
    }

    if m.is_dir() {
        // Use the battle-tested clean_dir path if classified regenerable, or registered dir cleanup.
        let cid = if is_registered_dir(&full, entry.as_ref()) {
            clean_registered_entry(
                e,
                &full,
                &root,
                &m,
                entry.as_ref().map(|r| r.category.as_str()).unwrap_or("build_artifact"),
                "dir",
                entry.as_ref().map(|r| r.id.as_str()),
            )?
        } else {
            let cid = archive::clean_dir(e, &full)?;
            if let Some(r) = &entry {
                e.db().execute(
                    "UPDATE reproducibles SET state='quarantined', cleanup_id=?1, last_cleaned_at=?2, updated_at=?2 WHERE id=?3",
                    params![cid, now(), r.id],
                )?;
                crate::context::refresh_catalog_for(e, &full);
            }
            cid
        };
        return Ok(cid);
    }

    anyhow::ensure!(m.is_file(), "not a regular file or directory: {}", full.display());
    let r = entry.context("individual files must be registered as reproducible before cleaning (`tier repro register`)")?;
    clean_registered_entry(e, &full, &root, &m, &r.category, "file", Some(&r.id))
}

fn is_registered_dir(_full: &Path, entry: Option<&Reproducible>) -> bool {
    let Some(r) = entry else { return false };
    // Auto-detected directories must always go through `archive::clean_dir`, which re-verifies
    // current lockfile/marker classification rather than cleaning stale DB records.
    r.source != "auto"
}

fn clean_registered_entry(e: &Engine, full: &Path, root: &Path, m: &std::fs::Metadata, category: &str, kind: &str, repro_id: Option<&str>) -> Result<String> {
    anyhow::ensure!(!is_git_blocked_for_clean(full, root, kind == "dir")?, "inside git work tree and not git-ignored");
    let ps = full.to_string_lossy().to_string();
    let held = if kind == "dir" { archive::is_dir_held(&e.db(), &ps)? } else { archive::is_held(&e.db(), &ps, None)? };
    anyhow::ensure!(!held, "pinned or leased");
    if kind == "dir" {
        if let Some(p) = first_protected_descendant(&e.guard, full)? {
            bail!("refusing to clean: contains a protected file ({})", p.display());
        }
    } else {
        let fid = fsutil::regular_file_id(full)?;
        anyhow::ensure!(fid.nlink == 1, "file has {} hard links: cleaning would not free space", fid.nlink);
        if fsutil::open_by_other_process(full) == Some(true) {
            bail!("file is open by another process");
        }
    }
    let size = if kind == "dir" { fsutil::dir_usage(full).0 } else { m.len() };
    let qdir = root.join(".tierstore").join("quarantine");
    std::fs::create_dir_all(&qdir)?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.join(".tierstore"), std::fs::Permissions::from_mode(0o700))?;
    }
    let qm = std::fs::symlink_metadata(&qdir)?;
    anyhow::ensure!(qm.is_dir() && !qm.file_type().is_symlink(), "quarantine dir is not a real directory");
    anyhow::ensure!(std::os::unix::fs::MetadataExt::dev(&qm) == std::os::unix::fs::MetadataExt::dev(m), "quarantine on a different volume");
    let id = crate::util::rand_id();
    let q = qdir.join(format!("clean-{id}"));
    let qs = q.to_string_lossy().to_string();
    {
        let db = e.db();
        db.execute(
            "INSERT INTO cleanups(id,path,quarantine_path,size,category,state,actor,created_at) VALUES(?1,?2,?3,?4,?5,'moving',?6,?7)",
            params![id, ps, qs, size as i64, category, e.actor, now()],
        )?;
    }
    crate::failpoint::hit("clean.after_insert")?;
    fsutil::rename_noclobber(full, &q).inspect_err(|_| {
        let _ = e.db().execute("DELETE FROM cleanups WHERE id=?1", [&id]);
    })?;
    crate::failpoint::hit("clean.after_rename")?;
    {
        let db = e.db();
        let t = now();
        db.execute("UPDATE cleanups SET state='quarantined' WHERE id=?1", [&id])?;
        db.execute("DELETE FROM files WHERE path=?1", [&ps])?;
        if let Some(rid) = repro_id {
            db.execute("UPDATE reproducibles SET state='quarantined', cleanup_id=?1, last_cleaned_at=?2, updated_at=?2 WHERE id=?3", params![id, t, rid])?;
        }
    }
    e.log("cleaned", Some(&ps), None, serde_json::json!({"bytes": size, "category": category, "cleanup_id": id, "kind": kind}));
    if e.cfg.archive.quarantine_hours == 0 && archive::is_interactive(&e.actor) {
        archive::purge_due(e, false, false)?;
    }
    crate::context::refresh_catalog_for(e, full);
    Ok(id)
}

/// Sync `reproducibles` row when its `cleanups` row changes state (undo / purge / recovery).
pub fn sync_cleanup_state(conn: &Connection, cleanup_id: &str, state: &str) -> Result<()> {
    let t = now();
    match state {
        "undone" => {
            conn.execute("UPDATE reproducibles SET state='present', cleanup_id=NULL, updated_at=?1 WHERE cleanup_id=?2", params![t, cleanup_id])?;
        }
        "purged" => {
            conn.execute("UPDATE reproducibles SET state='cleaned', cleanup_id=NULL, updated_at=?1 WHERE cleanup_id=?2", params![t, cleanup_id])?;
        }
        "quarantined" => {
            conn.execute("UPDATE reproducibles SET state='quarantined', updated_at=?1 WHERE cleanup_id=?2", params![t, cleanup_id])?;
        }
        _ => {}
    }
    Ok(())
}

/// Inspect or execute regeneration of a cleaned/quarantined reproducible artifact.
///
/// - If still in quarantine, restores instantly via `archive::undo_clean`.
/// - If `restore_inputs == true`, restores any archived/evicted input files before running.
/// - When `execute == false`, returns the verified plan and input readiness without running.
/// - When `execute == true`, enforces `from_mcp` allowlists & `mcp.allow_regenerate`, executes
///   `recipe_argv` directly without a shell, and verifies the target exists afterwards.
pub fn regenerate(e: &Engine, id_or_path: &str, execute: bool, restore_inputs: bool, from_mcp: bool, timeout_secs: u64) -> Result<serde_json::Value> {
    let r = get(e, id_or_path)?;
    // Present on disk already?
    if std::fs::symlink_metadata(&r.path).is_ok() && r.state == "present" {
        return Ok(serde_json::json!({
            "status": "already_present",
            "reproducible_id": r.id,
            "path": r.path,
            "recipe": r.recipe,
        }));
    }

    // Dry-run (`execute == false`) MUST remain strictly read-only: never mutate quarantine or restore inputs.
    if !execute {
        let mut missing_inputs = vec![];
        let mut restorable_inputs = vec![];
        for inp in &r.inputs {
            if std::fs::symlink_metadata(Path::new(inp)).is_ok() {
                continue;
            }
            if archive::resolve(&e.db(), inp, None).is_ok() {
                restorable_inputs.push(inp.clone());
                if !restore_inputs {
                    missing_inputs.push(inp.clone());
                }
            } else {
                missing_inputs.push(inp.clone());
            }
        }
        let can_undo_quarantine = r.state == "quarantined" && r.cleanup_id.is_some();
        return Ok(serde_json::json!({
            "status": "plan",
            "reproducible_id": r.id,
            "path": r.path,
            "kind": r.kind,
            "state": r.state,
            "can_undo_quarantine": can_undo_quarantine,
            "recipe": r.recipe,
            "recipe_argv": r.recipe_argv,
            "workdir": r.workdir,
            "inputs": r.inputs,
            "missing_inputs": missing_inputs,
            "restorable_inputs": restorable_inputs,
            "restored_inputs": serde_json::json!([]),
            "regen_cost_secs": r.regen_cost_secs,
            "executable": can_undo_quarantine || (!r.recipe_argv.is_empty() && missing_inputs.is_empty()),
            "next_action": if !missing_inputs.is_empty() {
                "missing input dependencies; restore them first or pass restore_inputs=true"
            } else if can_undo_quarantine {
                "still in local quarantine; execute=true restores immediately without rebuilding"
            } else if r.recipe_argv.is_empty() {
                "this cache is recreated automatically when the tool runs"
            } else {
                "run `tier repro regenerate <path> --yes` (or call with execute=true if mcp.allow_regenerate=true)"
            }
        }));
    }

    // Fast path: still in quarantine -> undo_clean puts it right back without rebuilding.
    if r.state == "quarantined" {
        if let Some(cid) = &r.cleanup_id {
            if from_mcp && !e.cfg.mcp.allow_restore {
                return Err(crate::agent::denied("restoring quarantined files from MCP is off (mcp.allow_restore = false)"));
            }
            let restored_path = archive::undo_clean(e, cid)?;
            return Ok(serde_json::json!({
                "status": "restored_from_quarantine",
                "reproducible_id": r.id,
                "path": restored_path,
                "cleanup_id": cid,
                "note": "restored directly from local quarantine without running the build recipe"
            }));
        }
    }

    if from_mcp && !e.cfg.mcp.allow_regenerate {
        return Err(crate::agent::denied(
            "direct regeneration execution from MCP is off (mcp.allow_regenerate = false); ask the user to run `tier repro regenerate` or inspect with execute=false",
        ));
    }
    if r.recipe_argv.is_empty() {
        bail!("{} has no executable command ({}); it is recreated automatically on next tool run", r.path, r.recipe);
    }
    validate_argv(&r.recipe_argv, from_mcp)?;
    let wd_str = r.workdir.as_deref().context("reproducible entry has no workdir")?;
    let wd = std::fs::canonicalize(wd_str).with_context(|| format!("resolve workdir {wd_str}"))?;
    anyhow::ensure!(wd.is_dir(), "workdir is not a directory: {}", wd.display());
    anyhow::ensure!(e.guard.root_of(&wd).is_some(), "workdir outside managed roots: {}", wd.display());
    anyhow::ensure!(!e.guard.is_protected(&wd) && !e.guard.is_excluded(&wd), "workdir is protected or excluded: {}", wd.display());
    e.guard.check_destination(Path::new(&r.path))?;

    // Check inputs; optionally restore archived inputs from cloud.
    let mut missing_inputs = vec![];
    let mut restored_inputs = vec![];
    for inp in &r.inputs {
        let p = Path::new(inp);
        if std::fs::symlink_metadata(p).is_ok() {
            continue;
        }
        if restore_inputs {
            let art_res = archive::resolve(&e.db(), inp, None);
            if let Ok(art) = art_res {
                if from_mcp && !e.cfg.mcp.allow_restore {
                    return Err(crate::agent::denied("restoring archived inputs from MCP is off (mcp.allow_restore = false)"));
                }
                let cancel = std::sync::atomic::AtomicBool::new(false);
                let ctl = crate::backend::noop_ctl(&cancel);
                match crate::restore::restore(e, &art.id, &crate::restore::Opts { dest: None, lease_minutes: 60, ctl: &ctl }) {
                    Ok(o) => {
                        restored_inputs.push(serde_json::json!({"path": inp, "method": o.method}));
                        continue;
                    }
                    Err(err) => {
                        missing_inputs.push(format!("{inp} (restore failed: {err:#})"));
                        continue;
                    }
                }
            }
        }
        missing_inputs.push(inp.clone());
    }

    if !missing_inputs.is_empty() {
        bail!("cannot regenerate {}: missing inputs: {}", r.path, missing_inputs.join(", "));
    }

    {
        let db = e.db();
        db.execute("UPDATE reproducibles SET state='regenerating', updated_at=?1 WHERE id=?2", params![now(), r.id])?;
    }
    e.log("reproducible_regen_started", Some(&r.path), None, serde_json::json!({"reproducible_id": r.id, "recipe": r.recipe}));

    let mut cmd = Command::new(&r.recipe_argv[0]);
    cmd.args(&r.recipe_argv[1..]).current_dir(&wd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            let _ = e.db().execute("UPDATE reproducibles SET state='failed', updated_at=?1 WHERE id=?2", params![now(), r.id]);
            return Err(err).with_context(|| format!("launch {}", r.recipe_argv[0]));
        }
    };
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || read_bounded(out_pipe.as_mut()));
    let err_handle = std::thread::spawn(move || read_bounded(err_pipe.as_mut()));

    let limit = Duration::from_secs(timeout_secs.clamp(5, 1800));
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = e.db().execute("UPDATE reproducibles SET state='failed', updated_at=?1 WHERE id=?2", params![now(), r.id]);
            e.log("reproducible_regen_failed", Some(&r.path), None, serde_json::json!({"reproducible_id": r.id, "reason": "timeout"}));
            bail!("regeneration timed out after {} s", limit.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    if !status.success() {
        let _ = e.db().execute("UPDATE reproducibles SET state='failed', updated_at=?1 WHERE id=?2", params![now(), r.id]);
        e.log("reproducible_regen_failed", Some(&r.path), None, serde_json::json!({"reproducible_id": r.id, "code": status.code(), "stderr": stderr}));
        bail!(
            "regeneration command exited with {}: {}",
            status,
            stderr.lines().rev().take(5).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" | ")
        );
    }
    let meta = std::fs::symlink_metadata(&r.path).with_context(|| format!("regeneration succeeded but {} was not created", r.path))?;
    let new_size = if meta.is_dir() { fsutil::dir_usage(Path::new(&r.path)).0 } else { meta.len() };
    let t = now();
    {
        let db = e.db();
        db.execute("UPDATE reproducibles SET state='present', size=?1, last_regenerated_at=?2, updated_at=?2 WHERE id=?3", params![new_size as i64, t, r.id])?;
    }
    e.log(
        "reproducible_regen_done",
        Some(&r.path),
        None,
        serde_json::json!({"reproducible_id": r.id, "size": new_size, "restored_inputs": restored_inputs.len()}),
    );
    crate::context::refresh_catalog_for(e, Path::new(&r.path));
    Ok(serde_json::json!({
        "status": "regenerated",
        "reproducible_id": r.id,
        "path": r.path,
        "size": new_size,
        "restored_inputs": restored_inputs,
        "stdout_tail": tail_lines(&stdout, 20),
        "stderr_tail": tail_lines(&stderr, 20),
    }))
}

fn read_bounded(pipe: Option<&mut impl Read>) -> String {
    let Some(p) = pipe else { return String::new() };
    let mut buf = Vec::new();
    let _ = p.take(64 * 1024).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).to_string()
}

fn tail_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

fn hash_inputs(inputs: &[String]) -> Option<String> {
    if inputs.is_empty() {
        return None;
    }
    let mut h = blake3::Hasher::new();
    for p in inputs {
        let Ok((fh, _)) = crate::hash::hash_file(Path::new(p)) else {
            return None;
        };
        h.update(p.as_bytes());
        h.update(fh.b3.as_bytes());
    }
    Some(h.finalize().to_hex().to_string())
}

fn ensure_inputs_recoverable(e: &Engine, inputs: &[String]) -> Result<()> {
    for inp in inputs {
        let p = Path::new(inp);
        if std::fs::symlink_metadata(p).is_ok() {
            continue;
        }
        // Check if input is archived in the cloud and verified.
        let art_res = archive::resolve(&e.db(), inp, None);
        if let Ok(a) = art_res {
            if matches!(a.state.as_str(), "quarantined" | "evicted" | "archived" | "restored") {
                continue;
            }
        }
        bail!("cannot clean: required input dependency {} is missing locally and not archived", inp);
    }
    Ok(())
}

fn inside_git_tracked(full: &Path, root: &Path) -> Result<bool> {
    let mut d = full.parent();
    while let Some(dir) = d {
        if !dir.starts_with(root) {
            break;
        }
        if dir.join(".git").exists() {
            let gs = crate::scan::git_file_status(dir, full);
            return Ok(matches!(gs, crate::project::GitFile::Tracked | crate::project::GitFile::Unknown));
        }
        d = dir.parent();
    }
    Ok(false)
}

pub(crate) fn is_git_blocked_for_clean(full: &Path, root: &Path, is_dir: bool) -> Result<bool> {
    let mut d = full.parent();
    while let Some(dir) = d {
        if !dir.starts_with(root) {
            break;
        }
        if dir.join(".git").exists() {
            if !is_dir {
                let gs = crate::scan::git_file_status(dir, full);
                return Ok(gs != crate::project::GitFile::Ignored);
            }
            let o = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "core.fsmonitor=false", "ls-files", "-z", "--"])
                .arg(full)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .stdin(Stdio::null())
                .output()?;
            anyhow::ensure!(o.status.success(), "git ls-files failed");
            return Ok(!o.stdout.is_empty());
        }
        d = dir.parent();
    }
    Ok(false)
}

pub(crate) fn first_protected_descendant(g: &crate::paths::Guard, dir: &Path) -> Result<Option<PathBuf>> {
    if g.is_protected(dir) {
        return Ok(Some(dir.to_path_buf()));
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for ent in std::fs::read_dir(&d).with_context(|| format!("reading {}", d.display()))? {
            let ent = ent?;
            let p = ent.path();
            if g.is_protected(&p) {
                return Ok(Some(p));
            }
            if ent.file_type()?.is_dir() {
                stack.push(p);
            }
        }
    }
    Ok(None)
}
