//! rclone-backed provider (Google Drive first; any rclone remote works but only Drive's
//! verification path is documented as supported). rclone owns OAuth and its credential store;
//! tierstore never reads tokens. Every call is an argv vector, never a shell.

use super::*;
use crate::paths::valid_key;
use anyhow::{bail, Context};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

pub struct RcloneBackend {
    bin: String,
    remote: String, // "name:folder" without trailing slash
    config: Option<String>,
    md5_seen: Mutex<Option<bool>>,
    /// Google Drive only: "name,root_folder_id=<ID>:" for the configured folder, so each rclone
    /// call starts at the folder instead of resolving root → folder → … by name (measured ~0.4 s
    /// per level per invocation). Resolved once per process; retried at most every 5 minutes.
    pinned: Mutex<(Option<String>, Option<std::time::Instant>)>,
}

/// "name:folder" — a configured rclone remote name, a colon, and a folder path.
pub fn valid_remote(r: &str) -> bool {
    let Some((name, path)) = r.split_once(':') else {
        return false;
    };
    !name.is_empty()
        && name.len() < 64
        && !name.starts_with('-')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        && !path.starts_with('-')
        && !path.contains("..")
        && path.chars().all(|c| !c.is_control())
}

pub fn find_rclone(configured: Option<&str>) -> Option<String> {
    if let Some(c) = configured {
        return Some(c.to_string());
    }
    for c in ["/opt/homebrew/bin/rclone", "/usr/local/bin/rclone", "/usr/bin/rclone"] {
        if Path::new(c).is_file() {
            return Some(c.into());
        }
    }
    std::env::var("PATH").ok()?.split(':').map(|d| Path::new(d).join("rclone")).find(|p| p.is_file()).map(|p| p.to_string_lossy().to_string())
}

pub(crate) fn classify(code: Option<i32>, stderr: &str) -> ErrKind {
    let s = stderr.to_ascii_lowercase();
    if s.contains("storagequotaexceeded") || s.contains("quota exceeded") || s.contains("insufficient storage") || s.contains("no space left") {
        ErrKind::Quota
    } else if s.contains("invalid_grant")
        || s.contains("token expired")
        || s.contains("couldn't fetch token")
        || s.contains("unauthorized")
        || s.contains("didn't find section in config file")
    {
        ErrKind::Auth
    } else if code == Some(3) || code == Some(4) || s.contains("object not found") || s.contains("directory not found") || s.contains("file not found") {
        ErrKind::NotFound
    } else if code == Some(7) {
        ErrKind::Fatal
    } else {
        ErrKind::Transient
    }
}

pub(crate) fn redact_stderr(s: &str) -> String {
    // Keep the tail of rclone's message; drop anything that looks like a token.
    let t: String = s.lines().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" | ");
    let mut out = String::new();
    for w in t.split_whitespace() {
        if w.len() > 40 && w.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=".contains(c)) {
            out.push_str("<redacted> ");
        } else {
            out.push_str(w);
            out.push(' ');
        }
    }
    out.chars().take(600).collect()
}

impl RcloneBackend {
    pub fn new(c: &crate::config::BackendConfig) -> Result<RcloneBackend> {
        let remote = c.remote.clone().unwrap_or_default();
        anyhow::ensure!(valid_remote(&remote), "invalid rclone remote {remote:?}");
        let bin = find_rclone(c.rclone_bin.as_deref()).context("rclone not found: install it (brew install rclone) or set backend.rclone_bin")?;
        Ok(RcloneBackend {
            bin,
            remote: remote.trim_end_matches('/').to_string(),
            config: c.rclone_config.clone(),
            md5_seen: Mutex::new(None),
            pinned: Mutex::new((None, None)),
        })
    }

    fn target(&self, key: &str) -> Result<String> {
        if !valid_key(key) {
            bail!("invalid remote key");
        }
        if let Some(base) = self.pinned_base() {
            return Ok(format!("{base}{key}"));
        }
        let sep = if self.remote.ends_with(':') { "" } else { "/" };
        Ok(format!("{}{}{}", self.remote, sep, key))
    }

    /// The pinned Drive folder prefix, if this is a Drive remote whose folder exists.
    pub(crate) fn pinned_base(&self) -> Option<String> {
        let mut g = self.pinned.lock().unwrap_or_else(|p| p.into_inner());
        if g.0.is_some() {
            return g.0.clone();
        }
        if g.1.map(|t| t.elapsed() < Duration::from_secs(300)).unwrap_or(false) {
            return None;
        }
        g.1 = Some(std::time::Instant::now());
        g.0 = self.resolve_folder_id();
        g.0.clone()
    }

    fn resolve_folder_id(&self) -> Option<String> {
        let (name, folder) = self.remote.split_once(':')?;
        if folder.trim_matches('/').is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
            return None;
        }
        // Remote type from `listremotes --long` (names and types only; never reads tokens).
        let mut c = self.cmd();
        c.args(["listremotes", "--long"]);
        let out = self.run(c).ok()?;
        let is_drive = String::from_utf8_lossy(&out).lines().any(|l| {
            let mut it = l.split_whitespace();
            it.next() == Some(&format!("{name}:")) && it.next() == Some("drive")
        });
        if !is_drive {
            return None;
        }
        // `lsjson --stat` on the folder itself returns the fs root without an ID, so list the parent.
        let folder = folder.trim_matches('/');
        let (parent, base) = match folder.rsplit_once('/') {
            Some((p, b)) => (format!("{name}:{p}"), b),
            None => (format!("{name}:"), folder),
        };
        let mut c = self.cmd();
        c.args(["lsjson", "--dirs-only", "--no-mimetype", "--no-modtime", "--"]).arg(&parent);
        let v: serde_json::Value = serde_json::from_slice(&self.run(c).ok()?).ok()?;
        let mut hits =
            v.as_array()?.iter().filter(|d| d.get("Name").and_then(|n| n.as_str()) == Some(base) && d.get("IsDir").and_then(|x| x.as_bool()) == Some(true));
        let hit = hits.next()?;
        if hits.next().is_some() {
            return None; // Drive allows duplicate folder names: ambiguous, keep path addressing
        }
        let id = hit.get("ID")?.as_str()?;
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)) {
            return None;
        }
        Some(format!("{name},root_folder_id={id}:"))
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(&self.bin);
        if let Some(cfg) = &self.config {
            c.arg("--config").arg(cfg);
        }
        c.args(["--retries", "1", "--low-level-retries", "3", "--contimeout", "30s", "--timeout", "90s"]);
        c.stdin(Stdio::null());
        c
    }

    fn run(&self, mut c: Command) -> Result<Vec<u8>> {
        let out = c.stdout(Stdio::piped()).stderr(Stdio::piped()).output().context("spawn rclone")?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        let se = String::from_utf8_lossy(&out.stderr);
        Err(err(classify(out.status.code(), &se), redact_stderr(&se)))
    }

    /// Wait for a child, honouring cancellation; returns stderr text.
    fn wait(&self, mut child: Child, ctl: &Ctl, stderr_thread: std::thread::JoinHandle<String>) -> Result<()> {
        loop {
            if ctl.cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err(ErrKind::Cancelled, "cancelled"));
            }
            if let Some(st) = child.try_wait()? {
                let se = stderr_thread.join().unwrap_or_default();
                if st.success() {
                    return Ok(());
                }
                return Err(err(classify(st.code(), &se), redact_stderr(&se)));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn stream_out(&self, key: &str, mut sink: impl Write, ctl: &Ctl) -> Result<(String, u64)> {
        let mut c = self.cmd();
        c.arg("cat");
        if ctl.bwlimit_bps > 0 {
            c.arg("--bwlimit").arg(format!("{}k", (ctl.bwlimit_bps / 1024).max(1)));
        }
        c.arg("--").arg(self.target(key)?);
        let mut child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("spawn rclone")?;
        let mut out = child.stdout.take().unwrap();
        let mut se = child.stderr.take().unwrap();
        let th = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = se.read_to_string(&mut s);
            s
        });
        let mut h = blake3::Hasher::new();
        let mut buf = vec![0u8; crate::hash::BUF];
        let mut done = 0u64;
        loop {
            if ctl.cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err(ErrKind::Cancelled, "cancelled"));
            }
            let n = out.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            sink.write_all(&buf[..n])?;
            done += n as u64;
            (ctl.progress)(done);
        }
        self.wait(child, ctl, th)?;
        Ok((h.finalize().to_hex().to_string(), done))
    }
}

impl Backend for RcloneBackend {
    fn describe(&self) -> String {
        format!("rclone:{}", self.remote)
    }

    fn caps(&self) -> Caps {
        let md5 = self.md5_seen.lock().map(|g| g.unwrap_or(true)).unwrap_or(true);
        // rclone uses chunked resumable uploads within one invocation (Drive), but a killed
        // invocation restarts from zero: byte_resume is false.
        Caps { server_md5: md5, server_move: true, byte_resume: false, capacity: true }
    }

    fn check(&self) -> Result<()> {
        let mut c = self.cmd();
        c.args(["lsjson", "--max-depth", "1", "--no-mimetype", "--no-modtime", "--"]).arg(format!("{}/", self.remote.trim_end_matches('/')));
        match self.run(c) {
            Ok(_) => Ok(()),
            Err(e) if kind_of(&e) == Some(ErrKind::NotFound) => Ok(()), // folder created on first upload
            Err(e) => Err(e),
        }
    }

    fn put_file(&self, src: &Path, key: &str, ctl: &Ctl) -> Result<()> {
        anyhow::ensure!(src.is_absolute(), "source must be absolute"); // never parsed as remote:path
        let mut c = self.cmd();
        c.args(["copyto", "--use-json-log", "--stats", "1s", "--stats-log-level", "NOTICE", "--no-traverse"]);
        if ctl.bwlimit_bps > 0 {
            c.arg("--bwlimit").arg(format!("{}k", (ctl.bwlimit_bps / 1024).max(1)));
        }
        c.arg("--").arg(src).arg(self.target(key)?);
        let mut child = c.stdout(Stdio::null()).stderr(Stdio::piped()).spawn().context("spawn rclone")?;
        let se = child.stderr.take().unwrap();
        let progress: &(dyn Fn(u64) + Sync) = ctl.progress;
        // Parse JSON-log stats lines for progress; collect text for error reporting.
        let (tx, rx) = std::sync::mpsc::channel::<u64>();
        let th = std::thread::spawn(move || {
            let mut all = String::new();
            for line in BufReader::new(se).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                    if let Some(b) = v.get("stats").and_then(|s| s.get("bytes")).and_then(|b| b.as_u64()) {
                        let _ = tx.send(b);
                        continue;
                    }
                    if let Some(m) = v.get("msg").and_then(|m| m.as_str()) {
                        all.push_str(m);
                        all.push('\n');
                    }
                } else {
                    all.push_str(&line);
                    all.push('\n');
                }
            }
            all
        });
        loop {
            while let Ok(b) = rx.try_recv() {
                progress(b);
            }
            if ctl.cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err(ErrKind::Cancelled, "cancelled"));
            }
            if let Some(st) = child.try_wait()? {
                let text = th.join().unwrap_or_default();
                if st.success() {
                    return Ok(());
                }
                return Err(err(classify(st.code(), &text), redact_stderr(&text)));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn get_file(&self, key: &str, dst: &mut File, ctl: &Ctl) -> Result<(String, u64)> {
        let r = self.stream_out(key, &mut *dst, ctl)?;
        dst.sync_all()?;
        Ok(r)
    }

    fn get_range(&self, key: &str, offset: u64, len: u64, dst: &mut dyn Write, ctl: &Ctl) -> Result<(String, u64)> {
        let mut c = self.cmd();
        c.arg("cat").arg("--offset").arg(offset.to_string()).arg("--count").arg(len.to_string());
        if ctl.bwlimit_bps > 0 {
            c.arg("--bwlimit").arg(format!("{}k", (ctl.bwlimit_bps / 1024).max(1)));
        }
        c.arg("--").arg(self.target(key)?);
        let mut child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("spawn rclone")?;
        let mut out = child.stdout.take().unwrap();
        let mut se = child.stderr.take().unwrap();
        let th = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = se.read_to_string(&mut s);
            s
        });
        let mut h = blake3::Hasher::new();
        let mut buf = vec![0u8; crate::hash::BUF];
        let mut done = 0;
        while done < len {
            if ctl.cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err(ErrKind::Cancelled, "cancelled"));
            }
            let cap = (len - done).min(buf.len() as u64) as usize;
            let n = out.read(&mut buf[..cap])?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            dst.write_all(&buf[..n])?;
            done += n as u64;
            (ctl.progress)(done);
        }
        self.wait(child, ctl, th)?;
        Ok((h.finalize().to_hex().to_string(), done))
    }

    fn stat(&self, key: &str) -> Result<Option<RemoteStat>> {
        let mut c = self.cmd();
        c.args(["lsjson", "--stat", "--hash", "--hash-type", "md5", "--no-mimetype", "--"]).arg(self.target(key)?);
        match self.run(c) {
            Ok(out) => {
                let v: serde_json::Value = serde_json::from_slice(&out).context("parse rclone lsjson")?;
                if v.is_null() {
                    return Ok(None);
                }
                let md5 = v.get("Hashes").and_then(|h| h.get("md5")).and_then(|m| m.as_str()).map(|s| s.to_ascii_lowercase()).filter(|s| s.len() == 32);
                if let Ok(mut g) = self.md5_seen.lock() {
                    *g = Some(md5.is_some());
                }
                Ok(Some(RemoteStat {
                    size: v.get("Size").and_then(|s| s.as_u64()).unwrap_or(0),
                    md5,
                    id: v.get("ID").and_then(|s| s.as_str()).map(String::from),
                }))
            }
            Err(e) if kind_of(&e) == Some(ErrKind::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn read_b3(&self, key: &str, ctl: &Ctl) -> Result<(String, u64)> {
        self.stream_out(key, std::io::sink(), ctl)
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        let mut c = self.cmd();
        c.args(["moveto", "--"]).arg(self.target(from)?).arg(self.target(to)?);
        self.run(c).map(|_| ())
    }

    fn delete(&self, key: &str) -> Result<()> {
        anyhow::ensure!(key.starts_with("staging/"), "refusing to delete non-staging remote object");
        let mut c = self.cmd();
        c.args(["deletefile", "--"]).arg(self.target(key)?);
        match self.run(c) {
            Ok(_) => Ok(()),
            Err(e) if kind_of(&e) == Some(ErrKind::NotFound) => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let p = prefix.trim_end_matches('/');
        let mut c = self.cmd();
        c.args(["lsf", "-R", "--files-only", "--"]).arg(self.target(p)?);
        match self.run(c) {
            Ok(out) => Ok(String::from_utf8_lossy(&out).lines().filter(|l| !l.is_empty()).map(|l| format!("{p}/{l}")).collect()),
            Err(e) if kind_of(&e) == Some(ErrKind::NotFound) => Ok(vec![]),
            Err(e) => Err(e),
        }
    }

    fn put_bytes(&self, key: &str, data: &[u8]) -> Result<()> {
        let mut c = self.cmd();
        c.args(["rcat", "--"]).arg(self.target(key)?);
        c.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
        let mut child = c.spawn().context("spawn rclone")?;
        child.stdin.take().unwrap().write_all(data)?;
        let out = child.wait_with_output()?;
        if out.status.success() {
            return Ok(());
        }
        let se = String::from_utf8_lossy(&out.stderr);
        Err(err(classify(out.status.code(), &se), redact_stderr(&se)))
    }

    fn get_bytes(&self, key: &str) -> Result<Vec<u8>> {
        let mut c = self.cmd();
        c.args(["cat", "--"]).arg(self.target(key)?);
        self.run(c)
    }

    fn capacity(&self) -> Result<Capacity> {
        let mut c = self.cmd();
        let name = self.remote.split_once(':').map(|(n, _)| format!("{n}:")).unwrap_or_default();
        c.args(["about", "--json", "--"]).arg(name);
        let out = self.run(c)?;
        let v: serde_json::Value = serde_json::from_slice(&out).context("parse rclone about")?;
        Ok(Capacity {
            total: v.get("total").and_then(|x| x.as_u64()),
            used: v.get("used").and_then(|x| x.as_u64()),
            free: v.get("free").and_then(|x| x.as_u64()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remotes() {
        assert!(valid_remote("tierstore-gdrive:tierstore"));
        assert!(valid_remote("gd:"));
        assert!(!valid_remote("-x:y"));
        assert!(!valid_remote("noremote"));
        assert!(!valid_remote("a:../b"));
        assert!(!valid_remote("a b:c"));
    }
    #[test]
    fn classify_errors() {
        assert_eq!(classify(Some(1), "googleapi: Error 403: The user's Drive storage quota has been exceeded., storageQuotaExceeded"), ErrKind::Quota);
        assert_eq!(classify(Some(1), "oauth2: cannot fetch token: invalid_grant"), ErrKind::Auth);
        assert_eq!(classify(Some(3), "directory not found"), ErrKind::NotFound);
        assert_eq!(classify(Some(5), "connection reset"), ErrKind::Transient);
    }
}
