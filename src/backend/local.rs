//! Directory backend: an external disk, a NAS mount, or a test directory. Supports complete
//! integration and failure testing without cloud credentials (see `Faults`).

use super::*;
use crate::paths::valid_key;
use anyhow::{bail, Context};
use std::io::{Read, Write};
use std::path::PathBuf;

/// Fault injection, honoured only when TIERSTORE_ALLOW_FAULTS=1 (tests). Format of
/// TIERSTORE_FAULTS: comma separated `name` or `name=value`.
#[derive(Debug, Clone, Default)]
pub struct Faults {
    pub put_abort_after: Option<u64>,
    pub get_abort_after: Option<u64>,
    pub corrupt_put: bool,
    pub corrupt_get: bool,
    pub capacity_free: Option<u64>,
    pub offline: bool,
    pub put_delay_ms: u64,
    pub get_delay_ms: u64,
}

impl Faults {
    pub fn from_env() -> Faults {
        if std::env::var("TIERSTORE_ALLOW_FAULTS").ok().as_deref() != Some("1") {
            return Faults::default();
        }
        Self::parse(&std::env::var("TIERSTORE_FAULTS").unwrap_or_default())
    }
    pub fn parse(s: &str) -> Faults {
        let mut f = Faults::default();
        for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            let n = v.parse::<u64>().ok();
            match k {
                "put_abort_after" => f.put_abort_after = n,
                "get_abort_after" => f.get_abort_after = n,
                "corrupt_put" => f.corrupt_put = true,
                "corrupt_get" => f.corrupt_get = true,
                "capacity_free" => f.capacity_free = n,
                "offline" => f.offline = true,
                "put_delay_ms" => f.put_delay_ms = n.unwrap_or(0),
                "get_delay_ms" => f.get_delay_ms = n.unwrap_or(0),
                _ => {}
            }
        }
        f
    }
}

pub struct LocalBackend {
    root: PathBuf,
    faults: Faults,
}

impl LocalBackend {
    pub fn new(root: &Path, faults: Faults) -> Result<LocalBackend> {
        anyhow::ensure!(root.is_absolute(), "local backend path must be absolute");
        Ok(LocalBackend { root: root.to_path_buf(), faults })
    }

    fn path(&self, key: &str) -> Result<PathBuf> {
        if !valid_key(key) {
            bail!("invalid remote key");
        }
        Ok(self.root.join(key))
    }

    fn online(&self) -> Result<()> {
        if self.faults.offline {
            return Err(err(ErrKind::Transient, "backend offline (injected)"));
        }
        if !self.root.is_dir() {
            return Err(err(ErrKind::Transient, format!("backend directory not available: {}", self.root.display())));
        }
        Ok(())
    }

    fn copy_stream<R: Read, W: Write>(&self, mut r: R, mut w: W, ctl: &Ctl, abort_after: Option<u64>, corrupt: bool, delay_ms: u64) -> Result<(String, u64)> {
        let mut buf = vec![0u8; crate::hash::BUF];
        let mut h = blake3::Hasher::new();
        let mut done = 0u64;
        let pacer = Pacer::new(ctl.bwlimit_bps);
        let mut first = true;
        loop {
            if ctl.cancelled() {
                return Err(err(ErrKind::Cancelled, "cancelled"));
            }
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            if delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            if let Some(a) = abort_after {
                if done + n as u64 > a {
                    let keep = (a - done) as usize;
                    w.write_all(&buf[..keep])?;
                    return Err(err(ErrKind::Transient, "connection reset (injected)"));
                }
            }
            if corrupt && first && n > 0 {
                buf[0] ^= 0xff;
            }
            first = false;
            h.update(&buf[..n]);
            w.write_all(&buf[..n])?;
            done += n as u64;
            (ctl.progress)(done);
            pacer.pace(done);
        }
        Ok((h.finalize().to_hex().to_string(), done))
    }
}

impl Backend for LocalBackend {
    fn describe(&self) -> String {
        format!("local:{}", self.root.display())
    }

    fn caps(&self) -> Caps {
        Caps { server_md5: false, server_move: true, byte_resume: false, capacity: true }
    }

    fn check(&self) -> Result<()> {
        self.online()
    }

    fn put_file(&self, src: &Path, key: &str, ctl: &Ctl) -> Result<()> {
        self.online()?;
        let dst = self.path(key)?;
        std::fs::create_dir_all(dst.parent().unwrap())?;
        if let Some(free) = self.faults.capacity_free {
            let sz = std::fs::metadata(src)?.len();
            if sz > free {
                return Err(err(ErrKind::Quota, "storage quota exceeded (injected)"));
            }
        }
        let r = crate::fsutil::open_nofollow(src)?;
        // Write to a sibling temp then rename, so a crash never leaves a truncated object at `key`.
        let tmp = dst.with_extension(format!("part-{}", crate::util::rand_id()));
        let mut w = crate::fsutil::create_excl(&tmp)?;
        let res = self.copy_stream(r, &mut w, ctl, self.faults.put_abort_after, self.faults.corrupt_put, self.faults.put_delay_ms);
        match res {
            Ok(_) => {
                w.sync_all()?;
                drop(w);
                std::fs::rename(&tmp, &dst)?;
                Ok(())
            }
            Err(e) => {
                drop(w);
                let _ = std::fs::remove_file(&tmp);
                if let Some(io) = e.downcast_ref::<std::io::Error>() {
                    if io.raw_os_error() == Some(libc::ENOSPC) {
                        return Err(err(ErrKind::Quota, "backend volume full"));
                    }
                }
                Err(e)
            }
        }
    }

    fn get_file(&self, key: &str, dst: &mut File, ctl: &Ctl) -> Result<(String, u64)> {
        self.online()?;
        let p = self.path(key)?;
        let r = File::open(&p).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                err(ErrKind::NotFound, format!("missing remote object {key}"))
            } else {
                e.into()
            }
        })?;
        let out = self.copy_stream(r, &mut *dst, ctl, self.faults.get_abort_after, self.faults.corrupt_get, self.faults.get_delay_ms)?;
        dst.sync_all()?;
        Ok(out)
    }

    fn get_range(&self, key: &str, offset: u64, len: u64, dst: &mut dyn Write, ctl: &Ctl) -> Result<(String, u64)> {
        use std::io::{Seek, SeekFrom};
        self.online()?;
        let p = self.path(key)?;
        let mut r = File::open(&p).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                err(ErrKind::NotFound, format!("missing remote object {key}"))
            } else {
                e.into()
            }
        })?;
        r.seek(SeekFrom::Start(offset))?;
        let mut limited = r.take(len);
        self.copy_stream(&mut limited, dst, ctl, self.faults.get_abort_after, self.faults.corrupt_get, self.faults.get_delay_ms)
    }

    fn stat(&self, key: &str) -> Result<Option<RemoteStat>> {
        self.online()?;
        match std::fs::metadata(self.path(key)?) {
            Ok(m) => Ok(Some(RemoteStat { size: m.len(), md5: None, id: None })),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn read_b3(&self, key: &str, ctl: &Ctl) -> Result<(String, u64)> {
        self.online()?;
        let p = self.path(key)?;
        let r = File::open(&p).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                err(ErrKind::NotFound, format!("missing remote object {key}"))
            } else {
                e.into()
            }
        })?;
        self.copy_stream(r, std::io::sink(), ctl, None, false, 0)
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.online()?;
        let a = self.path(from)?;
        let b = self.path(to)?;
        std::fs::create_dir_all(b.parent().unwrap())?;
        std::fs::rename(a, b).context("remote rename")?;
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.online()?;
        anyhow::ensure!(key.starts_with("staging/"), "refusing to delete non-staging remote object");
        match std::fs::remove_file(self.path(key)?) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        self.online()?;
        let base = self.path(prefix.trim_end_matches('/'))?;
        let mut out = vec![];
        let mut stack = vec![base];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in rd.flatten() {
                let ft = e.file_type()?;
                if ft.is_dir() {
                    stack.push(e.path());
                } else if ft.is_file() {
                    if let Ok(rel) = e.path().strip_prefix(&self.root) {
                        out.push(rel.to_string_lossy().to_string());
                    }
                }
            }
        }
        out.sort();
        Ok(out)
    }

    fn put_bytes(&self, key: &str, data: &[u8]) -> Result<()> {
        self.online()?;
        crate::fsutil::write_atomic(&self.path(key)?, data, 0o600)
    }

    fn get_bytes(&self, key: &str) -> Result<Vec<u8>> {
        self.online()?;
        std::fs::read(self.path(key)?).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                err(ErrKind::NotFound, format!("missing {key}"))
            } else {
                e.into()
            }
        })
    }

    fn capacity(&self) -> Result<Capacity> {
        self.online()?;
        let v = crate::fsutil::volume_space(&self.root)?;
        let free = self.faults.capacity_free.unwrap_or(v.avail);
        Ok(Capacity { total: Some(v.total), used: Some(v.total.saturating_sub(v.free)), free: Some(free) })
    }
}
