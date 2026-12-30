//! Scanner: walks only managed roots, never follows symlinks, records logical and allocated
//! size, aggregates regenerable directories into one row, and classifies every file.

use crate::classify::{self, action, FileCtx};
use crate::engine::Engine;
use crate::project::{self, GitFile, RepoFiles};
use anyhow::Result;
use rusqlite::params;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Default, Clone, Serialize)]
pub struct ScanStats {
    pub root: String,
    pub files: u64,
    pub dirs_aggregated: u64,
    pub logical_bytes: u64,
    pub alloc_bytes: u64,
    pub projects: u64,
    pub skipped_symlinks: u64,
    pub skipped_protected: u64,
    pub skipped_excluded: u64,
    pub skipped_non_utf8: u64,
    pub errors: u64,
    pub duration_ms: u64,
}

struct Row {
    path: String,
    kind: &'static str,
    size: u64,
    alloc: u64,
    nlink: u64,
    dev: u64,
    ino: u64,
    mtime: i64,
    ctime: i64,
    /// Last access time (seconds) where the filesystem records it; feeds the cold score.
    atime: i64,
    count: u64,
    class: classify::Class,
    project_id: Option<i64>,
}

struct Repo {
    files: RepoFiles,
}

pub fn scan_all(e: &Engine) -> Result<Vec<ScanStats>> {
    let roots = e.guard.roots().to_vec();
    let mut out = vec![];
    for r in roots {
        out.push(scan_root(e, &r)?);
    }
    Ok(out)
}

pub fn scan_root(e: &Engine, root: &Path) -> Result<ScanStats> {
    let t0 = Instant::now();
    let root_id = e.root_id(root)?;
    let gen: i64 = {
        let db = e.db();
        db.execute("UPDATE roots SET scan_gen = scan_gen + 1 WHERE id=?1", [root_id])?;
        db.query_row("SELECT scan_gen FROM roots WHERE id=?1", [root_id], |r| r.get(0))?
    };
    let mut st = ScanStats { root: root.to_string_lossy().into(), ..Default::default() };
    let now = crate::util::now();
    let rules = classify::compile_rules(&e.cfg);
    let mut repos: Vec<Repo> = vec![];
    let mut batch: Vec<Row> = Vec::with_capacity(2048);
    let mut project_ids: Vec<i64> = vec![];
    // stack: (dir, innermost repo index, innermost project id)
    let mut stack: Vec<(PathBuf, Option<usize>, Option<i64>)> = vec![(root.to_path_buf(), None, None)];

    while let Some((dir, mut repo_idx, mut proj)) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => {
                st.errors += 1;
                continue;
            }
        };
        let entries: Vec<_> = rd.flatten().collect();
        let names: HashSet<String> = entries.iter().filter_map(|en| en.file_name().to_str().map(String::from)).collect();
        if let Some(kind) = project::project_kind(&names) {
            let pid = upsert_project(e, &dir, kind)?;
            crate::inspect::inspect_best_effort(e, &dir);
            project_ids.push(pid);
            proj = Some(pid);
            st.projects += 1;
            if names.contains(".git") {
                repos.push(Repo { files: project::repo_files(&dir) });
                repo_idx = Some(repos.len() - 1);
            }
        }
        for en in entries {
            let Some(name) = en.file_name().to_str().map(String::from) else {
                st.skipped_non_utf8 += 1;
                continue;
            };
            let path = en.path();
            let Ok(m) = en.metadata() else {
                st.errors += 1;
                continue;
            }; // lstat semantics: does not follow symlinks
            let ft = m.file_type();
            if ft.is_symlink() {
                st.skipped_symlinks += 1;
                continue;
            }
            if e.guard.is_excluded(&path) {
                st.skipped_excluded += 1;
                continue;
            }
            if ft.is_dir() {
                if name == ".git" || name == ".tierstore" {
                    continue;
                }
                if e.guard.is_protected(&path.join("x")) || e.guard.is_protected(&path) {
                    st.skipped_protected += 1;
                    continue;
                }
                if classify::is_browser_profile(&path) {
                    let (l, a, n) = crate::fsutil::dir_usage(&path);
                    batch.push(dir_row(
                        &path,
                        &m,
                        l,
                        a,
                        n,
                        classify::Class {
                            category: "browser_profile".into(),
                            action: action::PROTECTED.into(),
                            reason: "browser profile (may hold cookies and sign-ins)".into(),
                        },
                        proj,
                    ));
                    st.dirs_aggregated += 1;
                    st.logical_bytes += l;
                    st.alloc_bytes += a;
                    continue;
                }
                if let Some(mut class) = classify::regenerable_dir(&name, &path, &names) {
                    // A regenerable dir tracked by git is not disposable.
                    let mut tracked = false;
                    if let Some(ri) = repo_idx {
                        let r = &repos[ri].files;
                        if !r.ok || r.tracked.iter().any(|t| t.starts_with(&path)) {
                            class.action = action::KEEP.into();
                            class.reason = "contains git-tracked files".into();
                            tracked = true;
                        }
                    }
                    let (l, a, n) = crate::fsutil::dir_usage(&path);
                    if !tracked && class.action == action::REGENERATE {
                        let inferred = classify::infer_recipe(&name, &path, &names);
                        let _ = crate::repro::sync_auto(e, &path, &class.category, l, inferred.as_ref());
                    }
                    batch.push(dir_row(&path, &m, l, a, n, class, proj));
                    st.dirs_aggregated += 1;
                    st.logical_bytes += l;
                    st.alloc_bytes += a;
                    continue;
                }
                stack.push((path, repo_idx, proj));
                continue;
            }
            if !ft.is_file() {
                continue; // sockets, fifos, devices
            }
            if name.starts_with(".tierstore-partial-") || name.starts_with(".tierstore-clone-") {
                continue;
            }
            let git = match repo_idx {
                None => GitFile::NotInRepo,
                Some(ri) => {
                    let r = &repos[ri].files;
                    if !r.ok {
                        GitFile::Unknown
                    } else if r.tracked.contains(&path) {
                        GitFile::Tracked
                    } else if r.untracked.contains(&path) {
                        GitFile::Untracked
                    } else {
                        GitFile::Ignored
                    }
                }
            };
            let ctx = FileCtx { cfg: &e.cfg, rules: &rules, now, protected: e.guard.is_protected(&path), git, in_project: proj.is_some() };
            let class = classify::classify_file(&path, m.size(), m.mtime(), m.ctime(), m.nlink(), &ctx);
            if matches!(
                path.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase().as_str(),
                "gguf" | "safetensors" | "npy" | "npz" | "csv" | "tsv" | "jsonl" | "ndjson" | "parquet" | "md"
            ) {
                crate::inspect::inspect_best_effort(e, &path);
            }
            st.files += 1;
            st.logical_bytes += m.size();
            st.alloc_bytes += m.blocks() * 512;
            batch.push(Row {
                path: path.to_string_lossy().into(),
                kind: "file",
                size: m.size(),
                alloc: m.blocks() * 512,
                nlink: m.nlink(),
                dev: m.dev(),
                ino: m.ino(),
                mtime: m.mtime(),
                ctime: m.ctime(),
                atime: m.atime(),
                count: 1,
                class,
                project_id: proj,
            });
            if batch.len() >= 2000 {
                flush(e, root_id, gen, &mut batch, now)?;
            }
        }
    }
    flush(e, root_id, gen, &mut batch, now)?;
    {
        let db = e.db();
        db.execute("DELETE FROM files WHERE root_id=?1 AND scan_gen < ?2", params![root_id, gen])?;
        db.execute("UPDATE roots SET last_scan_at=?1 WHERE id=?2", params![now, root_id])?;
    }
    finalize_projects(e, &project_ids)?;
    {
        let mut projs: Vec<String> = {
            let db = e.db();
            let like = format!("{}/%", like_escape(&root.to_string_lossy()));
            let mut st = db.prepare("SELECT path FROM projects WHERE path=?1 OR path LIKE ?2 ESCAPE '\\'")?;
            let v = st.query_map(params![root.to_string_lossy(), like], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
            v
        };
        projs.sort_by_key(|p| std::cmp::Reverse(p.len()));
        let db = e.db();
        for pp in projs {
            let like = format!("{}/%", like_escape(&pp));
            let _ = db.execute("UPDATE artifacts SET project=?1 WHERE project IS NULL AND path LIKE ?2 ESCAPE '\\'", params![pp, like]);
        }
    }
    let _ = crate::context::write_root_catalog(e, root);
    let _ = crate::memory::write_root_memory_md(e, root);
    st.duration_ms = t0.elapsed().as_millis() as u64;
    e.log("scan", Some(&st.root), None, serde_json::to_value(&st)?);
    Ok(st)
}

fn dir_row(path: &Path, m: &std::fs::Metadata, l: u64, a: u64, n: u64, class: classify::Class, proj: Option<i64>) -> Row {
    Row {
        path: path.to_string_lossy().into(),
        kind: "dir",
        size: l,
        alloc: a,
        nlink: 1,
        dev: m.dev(),
        ino: m.ino(),
        mtime: m.mtime(),
        ctime: m.ctime(),
        atime: m.atime(),
        count: n,
        class,
        project_id: proj,
    }
}

fn flush(e: &Engine, root_id: i64, gen: i64, batch: &mut Vec<Row>, now: i64) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let mut db = e.db();
    let tx = db.transaction()?;
    {
        let mut st = tx.prepare_cached(
            "INSERT INTO files(root_id,path,kind,size,alloc_size,nlink,dev,ino,mtime,ctime,file_count,category,action,reason,project_id,scan_gen,seen_at,atime)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)
             ON CONFLICT(path) DO UPDATE SET root_id=excluded.root_id, kind=excluded.kind, size=excluded.size, alloc_size=excluded.alloc_size,
               nlink=excluded.nlink, dev=excluded.dev, ino=excluded.ino,
               content_id=CASE WHEN files.mtime=excluded.mtime AND files.size=excluded.size AND files.ino=excluded.ino THEN files.content_id ELSE NULL END,
               mtime=excluded.mtime, ctime=excluded.ctime, file_count=excluded.file_count, category=excluded.category, action=excluded.action,
               reason=excluded.reason, project_id=excluded.project_id, scan_gen=excluded.scan_gen, seen_at=excluded.seen_at, atime=excluded.atime",
        )?;
        for r in batch.drain(..) {
            st.execute(params![
                root_id,
                r.path,
                r.kind,
                r.size as i64,
                r.alloc as i64,
                r.nlink as i64,
                r.dev as i64,
                r.ino as i64,
                r.mtime,
                r.ctime,
                r.count as i64,
                r.class.category,
                r.class.action,
                r.class.reason,
                r.project_id,
                gen,
                now,
                r.atime
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn upsert_project(e: &Engine, dir: &Path, kind: &str) -> Result<i64> {
    let db = e.db();
    db.execute(
        "INSERT INTO projects(path, kind, updated_at) VALUES(?1, ?2, ?3) ON CONFLICT(path) DO UPDATE SET kind=excluded.kind, updated_at=excluded.updated_at",
        params![dir.to_string_lossy(), kind, crate::util::now()],
    )?;
    Ok(db.query_row("SELECT id FROM projects WHERE path=?1", [dir.to_string_lossy()], |r| r.get(0))?)
}

fn finalize_projects(e: &Engine, ids: &[i64]) -> Result<()> {
    for id in ids {
        let (path, kind): (String, String) = e.db().query_row("SELECT path, kind FROM projects WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let git = if kind == "git" { Some(serde_json::to_string(&project::inspect_git(Path::new(&path)))?) } else { None };
        let db = e.db();
        let like = format!("{}/%", like_escape(&path));
        db.execute(
            "UPDATE projects SET
               size = (SELECT COALESCE(SUM(size),0) FROM files WHERE path LIKE ?2 ESCAPE '\\'),
               regenerable_bytes = (SELECT COALESCE(SUM(size),0) FROM files WHERE path LIKE ?2 ESCAPE '\\' AND action='regenerate'),
               last_activity = (SELECT COALESCE(MAX(mtime),0) FROM files WHERE path LIKE ?2 ESCAPE '\\' AND kind='file'),
               git = ?3, updated_at = ?4
             WHERE id = ?1",
            params![id, like, git, crate::util::now()],
        )?;
    }
    Ok(())
}

pub fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// Incremental update for one path (used by the watcher). Directories are rescanned shallowly
/// by enqueuing their files; deletions remove the row.
pub fn refresh_path(e: &Engine, path: &Path) -> Result<()> {
    let Some(root) = e.guard.root_of(path).cloned() else {
        return Ok(());
    };
    let p = path.to_string_lossy().to_string();
    let m = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => {
            e.db().execute("DELETE FROM files WHERE path=?1 AND kind='file'", [&p])?;
            return Ok(());
        }
    };
    if !m.file_type().is_file() || e.guard.is_excluded(path) {
        return Ok(());
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.starts_with(".tierstore-") || path.components().any(|c| c.as_os_str() == ".git" || c.as_os_str() == ".tierstore") {
        return Ok(());
    }
    // Inside a regenerable directory row already tracked as a unit? Then the dir row covers it.
    let covered: bool = {
        let db = e.db();
        let mut covered = false;
        let mut a = path.parent();
        while let Some(d) = a {
            if !d.starts_with(&root) {
                break;
            }
            let n: i64 = db.query_row("SELECT COUNT(*) FROM files WHERE path=?1 AND kind='dir'", [d.to_string_lossy()], |r| r.get(0))?;
            if n > 0 {
                covered = true;
                break;
            }
            a = d.parent();
        }
        covered
    };
    if covered {
        return Ok(());
    }
    // Find enclosing project / git repo.
    let mut proj_id: Option<i64> = None;
    let mut git = GitFile::NotInRepo;
    let mut a = path.parent();
    while let Some(d) = a {
        if !d.starts_with(&root) {
            break;
        }
        if proj_id.is_none() {
            proj_id = e.db().query_row("SELECT id FROM projects WHERE path=?1", [d.to_string_lossy()], |r| r.get(0)).ok();
        }
        if d.join(".git").exists() {
            git = git_file_status(d, path);
            break;
        }
        a = d.parent();
    }
    let rules = classify::compile_rules(&e.cfg);
    let now = crate::util::now();
    let ctx = FileCtx { cfg: &e.cfg, rules: &rules, now, protected: e.guard.is_protected(path), git, in_project: proj_id.is_some() };
    let class = classify::classify_file(path, m.size(), m.mtime(), m.ctime(), m.nlink(), &ctx);
    let root_id = e.root_id(&root)?;
    let gen: i64 = e.db().query_row("SELECT scan_gen FROM roots WHERE id=?1", [root_id], |r| r.get(0))?;
    let mut batch = vec![Row {
        path: p,
        kind: "file",
        size: m.size(),
        alloc: m.blocks() * 512,
        nlink: m.nlink(),
        dev: m.dev(),
        ino: m.ino(),
        mtime: m.mtime(),
        ctime: m.ctime(),
        atime: m.atime(),
        count: 1,
        class,
        project_id: proj_id,
    }];
    flush(e, root_id, gen, &mut batch, now)
}

pub fn git_file_status(repo: &Path, file: &Path) -> GitFile {
    let run = |args: &[&str]| -> Option<bool> {
        let o = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["-c", "core.fsmonitor=false"])
            .args(args)
            .arg("--")
            .arg(file)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?;
        Some(o.success())
    };
    match run(&["ls-files", "--error-unmatch"]) {
        Some(true) => GitFile::Tracked,
        Some(false) => match run(&["check-ignore", "-q"]) {
            Some(true) => GitFile::Ignored,
            Some(false) => GitFile::Untracked,
            None => GitFile::Unknown,
        },
        None => GitFile::Unknown,
    }
}

/// Duplicate detection: group by size, pre-filter by head/tail signature, then full BLAKE3.
/// Hashes are cached in `files.content_id` and invalidated when size/mtime/inode change.
pub fn find_duplicates(e: &Engine) -> Result<Vec<DupGroup>> {
    let min = e.cfg.archive.dedupe_min_bytes as i64;
    let cands: Vec<(String, i64, Option<String>)> = {
        let db = e.db();
        let mut st = db.prepare(
            "SELECT path, size, content_id FROM files WHERE kind='file' AND size >= ?1 AND action NOT IN ('protected')
             AND size IN (SELECT size FROM files WHERE kind='file' AND size >= ?1 GROUP BY size HAVING COUNT(*) > 1) ORDER BY size DESC",
        )?;
        let v = st.query_map([min], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    let mut by_size: HashMap<i64, Vec<(String, Option<String>)>> = HashMap::new();
    for (p, s, c) in cands {
        by_size.entry(s).or_default().push((p, c));
    }
    let mut groups: HashMap<String, (u64, Vec<String>)> = HashMap::new();
    for (size, items) in by_size {
        // If any member already has a cached hash, fully hash the rest (cheap path is unsafe to
        // mix). Otherwise use the head/tail signature to skip members that cannot match.
        let all: Vec<(String, Option<String>)> = if items.iter().any(|(_, c)| c.is_some()) {
            items
        } else {
            let mut by_sig: HashMap<String, Vec<(String, Option<String>)>> = HashMap::new();
            for (p, c) in items {
                if let Ok(sig) = crate::hash::quick_sig(Path::new(&p)) {
                    by_sig.entry(sig).or_default().push((p, c));
                }
            }
            by_sig.into_values().filter(|v| v.len() > 1).flatten().collect()
        };
        for (p, c) in all {
            let cid = match c {
                Some(c) => c,
                None => match crate::hash::hash_file(Path::new(&p)) {
                    Ok((h, id)) => {
                        e.db().execute("UPDATE files SET content_id=?1, hashed_mtime=?2 WHERE path=?3", params![h.b3, id.mtime_ns / 1_000_000_000, p])?;
                        h.b3
                    }
                    Err(_) => continue,
                },
            };
            groups.entry(cid).or_insert((size as u64, vec![])).1.push(p);
        }
    }
    let mut out: Vec<DupGroup> = groups
        .into_iter()
        .filter(|(_, (_, v))| v.len() > 1)
        .map(|(cid, (size, mut paths))| {
            paths.sort();
            DupGroup { wasted_bytes: size * (paths.len() as u64 - 1), content_id: cid, size, paths }
        })
        .collect();
    out.sort_by(|a, b| b.wasted_bytes.cmp(&a.wasted_bytes).then(a.content_id.cmp(&b.content_id)));
    Ok(out)
}

#[derive(Debug, Clone, Serialize)]
pub struct DupGroup {
    pub content_id: String,
    pub size: u64,
    pub wasted_bytes: u64,
    pub paths: Vec<String>,
}
