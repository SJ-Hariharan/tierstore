//! Storage backends. Providers declare their real capabilities; nothing is assumed.

pub mod gdrive;
pub mod httpc;
pub mod local;
pub mod rcd;
pub mod rclone;

use anyhow::Result;
use serde::Serialize;
use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

#[derive(Debug, Clone, Copy, Serialize, Default)]
pub struct Caps {
    /// Provider computes an MD5 of the bytes it received (Drive's md5Checksum).
    pub server_md5: bool,
    /// Rename/move happens server-side without re-transfer.
    pub server_move: bool,
    /// An interrupted single transfer continues from an offset. False means: restart.
    pub byte_resume: bool,
    pub capacity: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoteStat {
    pub size: u64,
    pub md5: Option<String>,
    pub id: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Default)]
pub struct Capacity {
    pub total: Option<u64>,
    pub used: Option<u64>,
    pub free: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ErrKind {
    NotFound,
    Quota,
    Auth,
    Transient,
    Cancelled,
    Corrupt,
    Fatal,
}

#[derive(Debug)]
pub struct BackendError {
    pub kind: ErrKind,
    pub msg: String,
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.msg)
    }
}
impl std::error::Error for BackendError {}

pub fn err(kind: ErrKind, msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(BackendError { kind, msg: msg.into() })
}

pub fn kind_of(e: &anyhow::Error) -> Option<ErrKind> {
    e.chain().find_map(|c| c.downcast_ref::<BackendError>()).map(|b| b.kind)
}

/// Per-transfer control: progress reporting, cancellation, bandwidth limit.
pub struct Ctl<'a> {
    pub progress: &'a (dyn Fn(u64) + Sync),
    pub cancel: &'a AtomicBool,
    pub bwlimit_bps: u64,
}

impl Ctl<'_> {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

pub fn noop_ctl<'a>(cancel: &'a AtomicBool) -> Ctl<'a> {
    static NOOP: fn(u64) = |_| {};
    Ctl { progress: &NOOP, cancel, bwlimit_bps: 0 }
}

/// Simple pacing limiter for our own copy loops.
pub struct Pacer {
    start: Instant,
    bps: u64,
}
impl Pacer {
    pub fn new(bps: u64) -> Self {
        Pacer { start: Instant::now(), bps }
    }
    pub fn pace(&self, done: u64) {
        if self.bps == 0 {
            return;
        }
        let should = done as f64 / self.bps as f64;
        let el = self.start.elapsed().as_secs_f64();
        if should > el {
            std::thread::sleep(std::time::Duration::from_secs_f64((should - el).min(5.0)));
        }
    }
}

pub trait Backend: Send + Sync {
    fn describe(&self) -> String;
    fn caps(&self) -> Caps;
    /// Reachability and authentication check.
    fn check(&self) -> Result<()>;
    fn put_file(&self, src: &Path, key: &str, ctl: &Ctl) -> Result<()>;
    /// Upload with optional resumable session URI persistence. Backends without byte-resume
    /// fall back to `put_file`.
    fn put_file_resumable(&self, src: &Path, key: &str, _existing_uri: Option<&str>, _on_uri: &(dyn Fn(Option<&str>) + Sync), ctl: &Ctl) -> Result<RemoteStat> {
        self.put_file(src, key, ctl)?;
        let size = std::fs::metadata(src).map(|m| m.len()).unwrap_or(0);
        Ok(RemoteStat { size, md5: None, id: None })
    }
    /// Stream the object into `dst` (an already-created exclusive temp file). Returns bytes written.
    /// The BLAKE3 of the streamed bytes is returned too so callers verify without re-reading.
    fn get_file(&self, key: &str, dst: &mut File, ctl: &Ctl) -> Result<(String, u64)>;
    /// Stream `len` bytes starting at `offset` (one member of a bundle). Returns (BLAKE3, bytes).
    fn get_range(&self, _key: &str, _offset: u64, _len: u64, _dst: &mut dyn std::io::Write, _ctl: &Ctl) -> Result<(String, u64)> {
        anyhow::bail!("range reads not supported")
    }
    fn stat(&self, key: &str) -> Result<Option<RemoteStat>>;
    /// Download-and-hash without storing (independent read-back verification).
    fn read_b3(&self, key: &str, ctl: &Ctl) -> Result<(String, u64)>;
    fn rename(&self, from: &str, to: &str) -> Result<()>;
    /// Only ever used for our own unverified staging uploads.
    fn delete(&self, key: &str) -> Result<()>;
    fn list(&self, prefix: &str) -> Result<Vec<String>>;
    fn put_bytes(&self, key: &str, data: &[u8]) -> Result<()>;
    fn get_bytes(&self, key: &str) -> Result<Vec<u8>>;
    fn capacity(&self) -> Result<Capacity>;
}

pub fn object_key(content_id: &str) -> String {
    format!("objects/{}/{}", &content_id[..2], content_id)
}

pub fn manifest_key(artifact_id: &str) -> String {
    format!("manifests/{artifact_id}.json")
}

pub fn staging_key(transfer_id: &str) -> String {
    format!("staging/{transfer_id}")
}

/// Build the configured backend. Returns None when kind = "none". `run_dir` holds the rclone rc
/// socket (0700); the bandwidth limits (KiB/s, 0 = off) apply to the whole rc server.
pub fn from_config(c: &crate::config::BackendConfig, run_dir: &Path, up_kbps: u64, down_kbps: u64) -> Result<Option<Box<dyn Backend>>> {
    let data_dir = run_dir.parent().unwrap_or(run_dir);
    match c.kind.as_str() {
        "none" => Ok(None),
        "local" => Ok(Some(Box::new(local::LocalBackend::new(Path::new(c.path.as_deref().unwrap_or("")), local::Faults::from_env())?))),
        "gdrive" => {
            let folder = c.gdrive_folder.as_deref().unwrap_or("tierstore");
            let opts = gdrive::GDriveOptions::production(folder, data_dir, c.gdrive_auth_path.as_deref());
            Ok(Some(Box::new(gdrive::GDriveBackend::new(opts)?)))
        }
        "rclone" if c.rcd => Ok(Some(Box::new(rcd::RcdBackend::new(c, run_dir, up_kbps, down_kbps)?))),
        "rclone" => Ok(Some(Box::new(rclone::RcloneBackend::new(c)?))),
        k => anyhow::bail!("unknown backend {k}"),
    }
}
