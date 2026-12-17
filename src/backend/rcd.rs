//! rclone backend over ONE long-lived `rclone rcd` per tierstore process (remote-control API on
//! a private Unix socket), instead of a fresh `rclone` process for every call.
//!
//! Why: each CLI invocation pays process start, config parsing, OAuth token load and Drive path
//! resolution again (about 9 calls and ~32 s of metadata per archived file on Drive). The rc
//! server keeps the Fs (and its directory cache) warm between calls.
//!
//! Safety:
//! - The socket lives in a 0700 directory and the server requires HTTP Basic auth with a random
//!   user/password passed to the child through the environment only (never argv, never logged).
//! - The child is killed on drop; a crashed tierstore leaves a pidfile that the next start uses
//!   to kill the orphan (only if `ps` shows it is that rcd on that socket).
//! - Remote deletes keep the `staging/` guard. Errors are classified exactly like the CLI backend.

use super::rclone::{classify, redact_stderr, RcloneBackend};
use super::*;
use crate::backend::httpc::{self, Request};
use crate::paths::valid_key;
use anyhow::{bail, Context};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicU64;
use std::sync::Mutex;
use std::time::Duration;

const CALL_TIMEOUT: Duration = Duration::from_secs(600);
const STREAM_TIMEOUT: Duration = Duration::from_secs(360);
const JSON_LIMIT: usize = 64 << 20;

struct Proc {
    child: Child,
    sock: PathBuf,
    pidfile: PathBuf,
}

pub struct RcdBackend {
    /// CLI backend with the same config: Drive folder-ID pinning and range-read fallback.
    cli: RcloneBackend,
    bin: String,
    config: Option<String>,
    remote: String,
    run_dir: PathBuf,
    user: String,
    pass: String,
    bwlimit: Option<String>,
    proc_: Mutex<Option<Proc>>,
    /// Random per-instance tag in socket/pidfile names: several backends may share a run dir.
    tag: String,
    generation: AtomicU64,
    orphans_checked: std::sync::Once,
    md5_seen: Mutex<Option<bool>>,
}

/// Where the socket and pidfiles go. Unix socket paths are limited to ~104 bytes on macOS, so a
/// long data dir falls back to a per-user directory under the system temp dir.
fn usable_run_dir(want: &Path) -> PathBuf {
    // "/rcd-<pid>-<tag8>-<gen>.sock" is at most ~32 bytes; sun_path holds 103 plus NUL.
    if want.as_os_str().len() + 34 <= 103 {
        return want.to_path_buf();
    }
    std::env::temp_dir().join(format!("tierstore-run-{}", unsafe { libc::getuid() }))
}

fn mkdir_private(d: &Path) -> Result<()> {
    std::fs::create_dir_all(d)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))?;
    let m = std::fs::symlink_metadata(d)?;
    anyhow::ensure!(m.is_dir() && !m.file_type().is_symlink(), "{} is not a real directory", d.display());
    Ok(())
}

impl RcdBackend {
    pub fn new(c: &crate::config::BackendConfig, run_dir: &Path, up_kbps: u64, down_kbps: u64) -> Result<RcdBackend> {
        let cli = RcloneBackend::new(c)?;
        let bin =
            super::rclone::find_rclone(c.rclone_bin.as_deref()).context("rclone not found: install it (brew install rclone) or set backend.rclone_bin")?;
        let bwlimit = (up_kbps > 0 || down_kbps > 0).then(|| {
            let f = |k: u64| if k == 0 { "off".to_string() } else { format!("{k}k") };
            format!("{}:{}", f(up_kbps), f(down_kbps))
        });
        Ok(RcdBackend {
            cli,
            bin,
            config: c.rclone_config.clone(),
            remote: c.remote.clone().unwrap_or_default().trim_end_matches('/').to_string(),
            run_dir: usable_run_dir(run_dir),
            user: crate::util::rand_id(),
            pass: crate::util::rand_id(),
            bwlimit,
            proc_: Mutex::new(None),
            tag: crate::util::rand_id()[..8].to_string(),
            generation: AtomicU64::new(0),
            orphans_checked: std::sync::Once::new(),
            md5_seen: Mutex::new(None),
        })
    }

    /// The rcd's pid, if running (tests use it to simulate a crash of the child).
    pub fn child_pid(&self) -> Option<u32> {
        self.proc_.lock().unwrap_or_else(|p| p.into_inner()).as_ref().map(|p| p.child.id())
    }

    pub fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    /// Files of this instance in the run dir (socket and pidfile) contain this tag.
    pub fn tag(&self) -> &str {
        &self.tag
    }

    fn auth(&self) -> String {
        httpc::base64(format!("{}:{}", self.user, self.pass).as_bytes())
    }

    /// `fs` for rc calls: the pinned Drive folder (`name,root_folder_id=ID:`) or `name:folder`.
    fn fs(&self) -> String {
        self.cli.pinned_base().unwrap_or_else(|| self.remote.clone())
    }

    fn key(&self, key: &str) -> Result<String> {
        if !valid_key(key) {
            bail!("invalid remote key");
        }
        Ok(key.to_string())
    }

    /// Kill rcd children left by tierstore processes that died without dropping us.
    fn clean_orphans(&self) {
        let Ok(rd) = std::fs::read_dir(&self.run_dir) else { return };
        for ent in rd.flatten() {
            let p = ent.path();
            let name = ent.file_name().to_string_lossy().to_string();
            if !(name.starts_with("rcd-") && name.ends_with(".pid")) {
                continue;
            }
            let Ok(s) = std::fs::read_to_string(&p) else { continue };
            let mut it = s.split_whitespace();
            let (Some(owner), Some(child), Some(sock)) =
                (it.next().and_then(|x| x.parse::<i64>().ok()), it.next().and_then(|x| x.parse::<i32>().ok()), it.next())
            else {
                continue;
            };
            if crate::fsutil::pid_alive(owner) {
                continue;
            }
            if let Ok(o) = Command::new("/bin/ps").args(["-o", "command=", "-p", &child.to_string()]).stdin(Stdio::null()).output() {
                let cmd = String::from_utf8_lossy(&o.stdout);
                if cmd.contains(" rcd ") && cmd.contains(sock) {
                    unsafe { libc::kill(child, libc::SIGTERM) };
                }
            }
            let _ = std::fs::remove_file(sock);
            let _ = std::fs::remove_file(&p);
        }
    }

    fn spawn(&self) -> Result<Proc> {
        mkdir_private(&self.run_dir)?;
        self.orphans_checked.call_once(|| self.clean_orphans());
        let gen = self.generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let me = std::process::id();
        let sock = self.run_dir.join(format!("rcd-{me}-{}-{gen}.sock", self.tag));
        let pidfile = self.run_dir.join(format!("rcd-{me}-{}-{gen}.pid", self.tag));
        let _ = std::fs::remove_file(&sock);
        let mut c = Command::new(&self.bin);
        if let Some(cfg) = &self.config {
            c.arg("--config").arg(cfg);
        }
        c.args(["--retries", "1", "--low-level-retries", "3", "--contimeout", "30s", "--timeout", "90s"]);
        if let Some(bw) = &self.bwlimit {
            c.arg("--bwlimit").arg(bw);
        }
        c.args(["rcd", "--rc-serve", "--rc-addr"]).arg(format!("unix://{}", sock.display()));
        c.env("RCLONE_RC_USER", &self.user).env("RCLONE_RC_PASS", &self.pass);
        c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = c.spawn().context("spawn rclone rcd")?;
        crate::fsutil::write_atomic(&pidfile, format!("{me} {} {}\n", child.id(), sock.display()).as_bytes(), 0o600)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
                return Ok(Proc { child, sock, pidfile });
            }
            if let Ok(Some(st)) = child.try_wait() {
                let _ = std::fs::remove_file(&pidfile);
                return Err(err(ErrKind::Fatal, format!("rclone rcd exited at start ({st})")));
            }
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&pidfile);
                return Err(err(ErrKind::Transient, "rclone rcd did not become ready"));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Socket of a live server, starting (or restarting) it if needed.
    fn sock(&self) -> Result<PathBuf> {
        let mut g = self.proc_.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(p) = g.as_mut() {
            if p.child.try_wait().ok().flatten().is_none() {
                return Ok(p.sock.clone());
            }
            let _ = std::fs::remove_file(&p.pidfile);
            let _ = std::fs::remove_file(&p.sock);
            *g = None;
        }
        let p = self.spawn()?;
        let s = p.sock.clone();
        *g = Some(p);
        Ok(s)
    }

    fn reset(&self) {
        let mut g = self.proc_.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(mut p) = g.take() {
            let _ = p.child.kill();
            let _ = p.child.wait();
            let _ = std::fs::remove_file(&p.pidfile);
            let _ = std::fs::remove_file(&p.sock);
        }
    }

    /// Send a request; if the server is gone (connection refused/reset), restart it once.
    fn send(&self, method: &str, path: &str, json: Option<&[u8]>, range: Option<(u64, u64)>, timeout: Duration) -> Result<httpc::Response> {
        let auth = self.auth();
        let mut last = None;
        for attempt in 0..2 {
            let sock = self.sock()?;
            match httpc::send(&sock, &Request { method, path, basic_auth: &auth, json, range, timeout }) {
                Ok(r) => return Ok(r),
                Err(e) => {
                    last = Some(e);
                    if attempt == 0 {
                        self.reset();
                    }
                }
            }
        }
        Err(err(ErrKind::Transient, format!("rclone rcd unreachable: {:#}", last.unwrap())))
    }

    fn call(&self, endpoint: &str, body: Value) -> Result<Value> {
        let b = serde_json::to_vec(&body)?;
        let r = self.send("POST", &format!("/{endpoint}"), Some(&b), None, CALL_TIMEOUT)?;
        let status = r.status;
        let bytes = r.into_bytes(JSON_LIMIT)?;
        let v: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({"error": String::from_utf8_lossy(&bytes)}));
        if status == 200 {
            return Ok(v);
        }
        let msg = v.get("error").and_then(|e| e.as_str()).unwrap_or("rclone rc error").to_string();
        Err(rc_error(status, &msg))
    }

    /// GET an object through `--rc-serve`, streaming into `sink` while hashing.
    fn stream(&self, key: &str, range: Option<(u64, u64)>, sink: &mut dyn Write, ctl: &Ctl) -> Result<(String, u64)> {
        let path = format!("/{}/{}", httpc::pct(&format!("[{}]", self.fs())), httpc::pct(&self.key(key)?));
        let mut r = self.send("GET", &path, None, range, STREAM_TIMEOUT)?;
        match (r.status, range) {
            (200, None) | (206, Some(_)) => {}
            (200, Some(_)) => return Err(err(ErrKind::Fatal, "range not honoured")),
            (404, _) => return Err(err(ErrKind::NotFound, format!("object not found: {key}"))),
            (s, _) => {
                let body = r.into_bytes(64 << 10).unwrap_or_default();
                return Err(rc_error(s, &String::from_utf8_lossy(&body)));
            }
        }
        let expect = range.map(|(_, l)| l).or(r.content_length());
        let mut h = blake3::Hasher::new();
        let mut buf = vec![0u8; crate::hash::BUF];
        let mut done = 0u64;
        loop {
            if ctl.cancelled() {
                return Err(err(ErrKind::Cancelled, "cancelled"));
            }
            let n = r.read(&mut buf).map_err(|e| err(ErrKind::Transient, format!("download interrupted: {e}")))?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            sink.write_all(&buf[..n])?;
            done += n as u64;
            (ctl.progress)(done);
        }
        if let Some(n) = expect {
            if done != n {
                return Err(err(ErrKind::Transient, format!("short read: {done} of {n} bytes")));
            }
        }
        Ok((h.finalize().to_hex().to_string(), done))
    }

    /// Upload a local file with an async copy job; progress from the job's stats group.
    fn copy_in(&self, src: &Path, key: &str, ctl: &Ctl) -> Result<()> {
        anyhow::ensure!(src.is_absolute(), "source must be absolute"); // never parsed as remote:path
        let group = format!("ts-{}", crate::util::rand_id());
        let j = self.call(
            "operations/copyfile",
            json!({"srcFs": "/", "srcRemote": src.to_string_lossy().trim_start_matches('/'), "dstFs": self.fs(), "dstRemote": self.key(key)?,
                   "_async": true, "_group": group}),
        )?;
        let job = j.get("jobid").and_then(|x| x.as_u64()).context("rclone rc returned no jobid")?;
        let res = (|| -> Result<()> {
            let mut stopping = false;
            loop {
                if ctl.cancelled() && !stopping {
                    let _ = self.call("job/stop", json!({"jobid": job}));
                    stopping = true;
                }
                let st = self.call("job/status", json!({"jobid": job}))?;
                if let Ok(s) = self.call("core/stats", json!({"group": group, "short": true})) {
                    if let Some(b) = s.get("bytes").and_then(|x| x.as_u64()) {
                        (ctl.progress)(b);
                    }
                }
                if st.get("finished").and_then(|x| x.as_bool()) == Some(true) {
                    if stopping {
                        return Err(err(ErrKind::Cancelled, "cancelled"));
                    }
                    if st.get("success").and_then(|x| x.as_bool()) == Some(true) {
                        return Ok(());
                    }
                    let msg = st.get("error").and_then(|x| x.as_str()).unwrap_or("upload failed");
                    return Err(rc_error(500, msg));
                }
                std::thread::sleep(Duration::from_millis(if stopping { 50 } else { 200 }));
            }
        })();
        let _ = self.call("core/stats-delete", json!({"group": group}));
        res
    }
}

fn rc_error(status: u16, msg: &str) -> anyhow::Error {
    let l = msg.to_ascii_lowercase();
    let kind = if status == 404 || l.contains("object not found") || l.contains("directory not found") || l.contains("file not found") {
        ErrKind::NotFound
    } else {
        classify(None, msg)
    };
    err(kind, redact_stderr(msg))
}

impl Drop for RcdBackend {
    fn drop(&mut self) {
        self.reset();
    }
}

impl Backend for RcdBackend {
    fn describe(&self) -> String {
        format!("rclone:{}", self.remote)
    }

    fn caps(&self) -> Caps {
        let md5 = self.md5_seen.lock().map(|g| g.unwrap_or(true)).unwrap_or(true);
        Caps { server_md5: md5, server_move: true, byte_resume: false, capacity: true }
    }

    fn check(&self) -> Result<()> {
        match self.call("operations/list", json!({"fs": self.fs(), "remote": "", "opt": {"maxDepth": 1}})) {
            Ok(_) => Ok(()),
            Err(e) if kind_of(&e) == Some(ErrKind::NotFound) => Ok(()), // folder created on first upload
            Err(e) => Err(e),
        }
    }

    fn put_file(&self, src: &Path, key: &str, ctl: &Ctl) -> Result<()> {
        self.copy_in(src, key, ctl)
    }

    fn get_file(&self, key: &str, dst: &mut File, ctl: &Ctl) -> Result<(String, u64)> {
        let r = self.stream(key, None, dst, ctl)?;
        dst.sync_all()?;
        Ok(r)
    }

    fn get_range(&self, key: &str, offset: u64, len: u64, dst: &mut dyn Write, ctl: &Ctl) -> Result<(String, u64)> {
        if len == 0 {
            return Ok((blake3::hash(b"").to_hex().to_string(), 0));
        }
        match self.stream(key, Some((offset, len)), dst, ctl) {
            Err(e) if format!("{e:#}").contains("range not honoured") => self.cli.get_range(key, offset, len, dst, ctl),
            r => r,
        }
    }

    fn stat(&self, key: &str) -> Result<Option<RemoteStat>> {
        let v = match self.call("operations/stat", json!({"fs": self.fs(), "remote": self.key(key)?, "opt": {"hashTypes": ["md5"]}})) {
            Ok(v) => v,
            Err(e) if kind_of(&e) == Some(ErrKind::NotFound) => return Ok(None),
            Err(e) => return Err(e),
        };
        let it = &v["item"];
        if it.is_null() {
            return Ok(None);
        }
        let md5 = it["Hashes"]["md5"].as_str().map(|s| s.to_ascii_lowercase()).filter(|s| s.len() == 32);
        if let Ok(mut g) = self.md5_seen.lock() {
            *g = Some(md5.is_some());
        }
        Ok(Some(RemoteStat { size: it["Size"].as_u64().unwrap_or(0), md5, id: it["ID"].as_str().map(String::from) }))
    }

    fn read_b3(&self, key: &str, ctl: &Ctl) -> Result<(String, u64)> {
        self.stream(key, None, &mut std::io::sink(), ctl)
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        let fs = self.fs();
        self.call("operations/movefile", json!({"srcFs": fs, "srcRemote": self.key(from)?, "dstFs": fs, "dstRemote": self.key(to)?})).map(|_| ())
    }

    fn delete(&self, key: &str) -> Result<()> {
        anyhow::ensure!(key.starts_with("staging/"), "refusing to delete non-staging remote object");
        match self.call("operations/deletefile", json!({"fs": self.fs(), "remote": self.key(key)?})) {
            Ok(_) => Ok(()),
            Err(e) if kind_of(&e) == Some(ErrKind::NotFound) => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let p = prefix.trim_end_matches('/');
        match self.call(
            "operations/list",
            json!({"fs": self.fs(), "remote": self.key(p)?, "opt": {"recurse": true, "filesOnly": true, "noModTime": true, "noMimeType": true}}),
        ) {
            // `Path` is relative to the fs root (it already includes `p`).
            Ok(v) => Ok(v["list"].as_array().into_iter().flatten().filter_map(|x| x["Path"].as_str()).map(String::from).collect()),
            Err(e) if kind_of(&e) == Some(ErrKind::NotFound) => Ok(vec![]),
            Err(e) => Err(e),
        }
    }

    fn put_bytes(&self, key: &str, data: &[u8]) -> Result<()> {
        mkdir_private(&self.run_dir)?;
        let tmp = self.run_dir.join(format!("put-{}", crate::util::rand_id()));
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
            f.write_all(data)?;
            f.sync_all()?;
        }
        let res = self.call(
            "operations/copyfile",
            json!({"srcFs": "/", "srcRemote": tmp.to_string_lossy().trim_start_matches('/'), "dstFs": self.fs(), "dstRemote": self.key(key)?}),
        );
        let _ = std::fs::remove_file(&tmp);
        res.map(|_| ())
    }

    fn get_bytes(&self, key: &str) -> Result<Vec<u8>> {
        let mut v = vec![];
        let cancel = std::sync::atomic::AtomicBool::new(false);
        self.stream(key, None, &mut v, &noop_ctl(&cancel))?;
        Ok(v)
    }

    fn capacity(&self) -> Result<Capacity> {
        let name = self.remote.split_once(':').map(|(n, _)| format!("{n}:")).unwrap_or_default();
        let v = self.call("operations/about", json!({"fs": name}))?;
        Ok(Capacity { total: v["total"].as_u64(), used: v["used"].as_u64(), free: v["free"].as_u64() })
    }
}
