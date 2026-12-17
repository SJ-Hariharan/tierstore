//! Project detection and Git safety inspection. Git is run with an argv vector, optional locks
//! disabled (read-only) and repository-configured helpers (fsmonitor) disabled, so inspecting an
//! untrusted repository cannot execute its configured commands.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const MARKERS: &[(&str, &str)] = &[
    (".git", "git"),
    ("Cargo.toml", "rust"),
    ("package.json", "node"),
    ("pyproject.toml", "python"),
    ("requirements.txt", "python"),
    ("setup.py", "python"),
    ("go.mod", "go"),
    ("pom.xml", "java"),
    ("build.gradle", "java"),
    ("Package.swift", "swift"),
    ("dvc.yaml", "ml"),
    ("MLproject", "ml"),
];

pub fn project_kind(names: &HashSet<String>) -> Option<&'static str> {
    // git wins (most important for safety); otherwise first ecosystem marker.
    if let Some((_, k)) = MARKERS.iter().find(|(m, _)| names.contains(*m)) {
        return Some(*k);
    }
    if names.contains(".mlvenv") || (names.contains("models") && (names.contains("data") || names.contains("torch"))) {
        return Some("ml");
    }
    None
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GitState {
    pub is_repo: bool,
    pub is_worktree: bool,
    pub branch: Option<String>,
    pub dirty: u32,
    pub untracked: u32,
    pub unpushed: u32,
    pub stashes: u32,
    pub worktrees: u32,
    pub local_branches: u32,
    pub error: Option<String>,
}

impl GitState {
    /// Nothing would be lost if every file in the work tree disappeared.
    pub fn fully_published(&self) -> bool {
        self.is_repo && self.error.is_none() && self.dirty == 0 && self.untracked == 0 && self.unpushed == 0 && self.stashes == 0
    }
}

fn git(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir);
    c.args(["-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false", "-c", "core.quotePath=false"]);
    c.env("GIT_OPTIONAL_LOCKS", "0");
    c.env("GIT_TERMINAL_PROMPT", "0");
    c.env_remove("GIT_DIR");
    c.env_remove("GIT_WORK_TREE");
    c.stdin(Stdio::null()).stderr(Stdio::piped());
    c
}

fn out(mut c: Command) -> Result<String> {
    let o = c.output()?;
    if !o.status.success() {
        anyhow::bail!("git: {}", String::from_utf8_lossy(&o.stderr).lines().next().unwrap_or("failed"));
    }
    Ok(String::from_utf8_lossy(&o.stdout).to_string())
}

pub fn inspect_git(dir: &Path) -> GitState {
    let mut s = GitState { is_repo: true, ..Default::default() };
    s.is_worktree = dir.join(".git").is_file();
    let res = (|| -> Result<()> {
        let mut c = git(dir);
        c.args(["status", "--porcelain=v2", "--branch", "--untracked-files=normal"]);
        for line in out(c)?.lines() {
            if let Some(b) = line.strip_prefix("# branch.head ") {
                s.branch = Some(b.to_string());
            } else if let Some(ab) = line.strip_prefix("# branch.ab ") {
                // "+A -B": A commits ahead of upstream
                if let Some(a) = ab.split_whitespace().next().and_then(|x| x.trim_start_matches('+').parse::<u32>().ok()) {
                    s.unpushed = s.unpushed.max(a);
                }
            } else if line.starts_with("? ") {
                s.untracked += 1;
            } else if line.starts_with("1 ") || line.starts_with("2 ") || line.starts_with("u ") {
                s.dirty += 1;
            }
        }
        // Commits on any local branch not on any remote (covers branches without upstream).
        let mut c = git(dir);
        c.args(["rev-list", "--count", "--branches", "--not", "--remotes"]);
        if let Ok(n) = out(c)?.trim().parse::<u32>() {
            s.unpushed = s.unpushed.max(n);
        }
        let mut c = git(dir);
        c.args(["stash", "list"]);
        s.stashes = out(c)?.lines().count() as u32;
        let mut c = git(dir);
        c.args(["worktree", "list", "--porcelain"]);
        s.worktrees = out(c)?.lines().filter(|l| l.starts_with("worktree ")).count() as u32;
        let mut c = git(dir);
        c.args(["for-each-ref", "--format=%(refname)", "refs/heads"]);
        s.local_branches = out(c)?.lines().count() as u32;
        Ok(())
    })();
    if let Err(e) = res {
        s.error = Some(format!("{e:#}"));
    }
    s
}

/// Tracked files and untracked-but-not-ignored files of a repository (absolute paths).
/// Everything else inside the work tree is git-ignored.
pub struct RepoFiles {
    pub tracked: HashSet<PathBuf>,
    pub untracked: HashSet<PathBuf>,
    pub ok: bool,
}

pub fn repo_files(dir: &Path) -> RepoFiles {
    let list = |extra: &[&str]| -> Option<HashSet<PathBuf>> {
        let mut c = git(dir);
        c.args(["ls-files", "-z"]).args(extra);
        let o = c.output().ok()?;
        if !o.status.success() {
            return None;
        }
        Some(o.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()).filter_map(|s| std::str::from_utf8(s).ok()).map(|s| dir.join(s)).collect())
    };
    match (list(&[]), list(&["--others", "--exclude-standard"])) {
        (Some(t), Some(u)) => RepoFiles { tracked: t, untracked: u, ok: true },
        _ => RepoFiles { tracked: HashSet::new(), untracked: HashSet::new(), ok: false },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitFile {
    NotInRepo,
    Tracked,
    Untracked,
    Ignored,
    /// Inside a repo whose file lists could not be read: treat as unpublished.
    Unknown,
}
