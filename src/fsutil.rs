//! Low-level filesystem primitives: identity, no-follow opens, no-clobber rename, volume space,
//! open-file detection and APFS clones.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// Stable identity of a file at a point in time. Two identities that compare equal mean the path
/// still refers to the same inode with unchanged size and timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileId {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub mode: u32,
    pub nlink: u64,
}

impl FileId {
    pub fn from_meta(m: &std::fs::Metadata) -> FileId {
        FileId {
            dev: m.dev(),
            ino: m.ino(),
            size: m.size(),
            mtime_ns: m.mtime() * 1_000_000_000 + m.mtime_nsec(),
            ctime_ns: m.ctime() * 1_000_000_000 + m.ctime_nsec(),
            mode: m.mode(),
            nlink: m.nlink(),
        }
    }
    /// Same content-relevant identity (ignores nlink).
    pub fn same_content_identity(&self, o: &FileId) -> bool {
        self.dev == o.dev && self.ino == o.ino && self.size == o.size && self.mtime_ns == o.mtime_ns && self.ctime_ns == o.ctime_ns
    }
}

/// lstat identity of a regular file; errors for symlinks and non-regular files.
pub fn regular_file_id(p: &Path) -> Result<FileId> {
    let m = std::fs::symlink_metadata(p).with_context(|| format!("stat {}", p.display()))?;
    if m.file_type().is_symlink() {
        bail!("refusing symlink: {}", p.display());
    }
    if !m.file_type().is_file() {
        bail!("not a regular file: {}", p.display());
    }
    Ok(FileId::from_meta(&m))
}

/// Open for reading without following a symlink at the final component.
pub fn open_nofollow(p: &Path) -> Result<File> {
    let f = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(p).with_context(|| format!("open {}", p.display()))?;
    Ok(f)
}

/// Create a new file exclusively with mode 0600 (fails if it exists, never follows symlinks).
pub fn create_excl(p: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(p)
        .with_context(|| format!("create {}", p.display()))?;
    Ok(f)
}

/// Write a small file atomically (temp + fsync + rename + dir fsync).
pub fn write_atomic(p: &Path, data: &[u8], mode: u32) -> Result<()> {
    let dir = p.parent().context("no parent")?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{}.tmp-{}", p.file_name().and_then(|s| s.to_str()).unwrap_or("f"), crate::util::rand_id()));
    {
        let mut f = create_excl(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    if let Err(e) = std::fs::rename(&tmp, p) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    fsync_dir(dir);
    Ok(())
}

pub fn fsync_dir(dir: &Path) {
    if let Ok(f) = File::open(dir) {
        let _ = f.sync_all();
    }
}

fn cstr(p: &Path) -> Result<CString> {
    CString::new(p.as_os_str().as_bytes()).context("path contains NUL")
}

/// Rename `from` to `to`, failing (EEXIST) instead of replacing an existing `to`.
pub fn rename_noclobber(from: &Path, to: &Path) -> Result<()> {
    let a = cstr(from)?;
    let b = cstr(to)?;
    #[cfg(target_os = "macos")]
    {
        const RENAME_EXCL: libc::c_uint = 0x0000_0004;
        extern "C" {
            fn renamex_np(from: *const libc::c_char, to: *const libc::c_char, flags: libc::c_uint) -> libc::c_int;
        }
        let r = unsafe { renamex_np(a.as_ptr(), b.as_ptr(), RENAME_EXCL) };
        if r == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        // Some filesystems (e.g. exFAT/SMB) do not support RENAME_EXCL: fall back to link+unlink.
        if e.raw_os_error() != Some(libc::ENOTSUP) && e.raw_os_error() != Some(libc::EINVAL) {
            return Err(anyhow::Error::new(e).context(format!("rename to {}", to.display())));
        }
    }
    #[cfg(target_os = "linux")]
    {
        let r = unsafe { libc::renameat2(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_NOREPLACE) };
        if r == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINVAL) && e.raw_os_error() != Some(libc::ENOSYS) {
            return Err(anyhow::Error::new(e).context(format!("rename to {}", to.display())));
        }
    }
    // Portable fallback: hard link fails if `to` exists; then remove `from`.
    std::fs::hard_link(from, to).with_context(|| format!("link to {}", to.display()))?;
    std::fs::remove_file(from)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct VolumeSpace {
    pub total: u64,
    pub free: u64,
    /// Available to unprivileged users. On APFS this excludes purgeable space.
    pub avail: u64,
}

pub fn volume_space(p: &Path) -> Result<VolumeSpace> {
    let c = cstr(p)?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::statvfs(c.as_ptr(), &mut s) };
    if r != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let f = s.f_frsize as u64;
    Ok(VolumeSpace { total: s.f_blocks as u64 * f, free: s.f_bfree as u64 * f, avail: s.f_bavail as u64 * f })
}

/// Best-effort check whether any process has the file open (uses `lsof`, never a shell).
/// Returns Ok(None) when lsof is unavailable (caller decides; eviction treats unknown as "skip"
/// only when `strict` is requested).
pub fn open_by_other_process(p: &Path) -> Option<bool> {
    let out = std::process::Command::new("/usr/sbin/lsof")
        .arg("-t")
        .arg("--")
        .arg(p)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let me = std::process::id().to_string();
    let pids: Vec<String> = String::from_utf8_lossy(&out.stdout).lines().map(|s| s.trim().to_string()).filter(|s| !s.is_empty() && *s != me).collect();
    // lsof exits 1 with no output when nothing has the file open.
    Some(!pids.is_empty())
}

/// Replace `dup` with an APFS copy-on-write clone of `src` (macOS). The caller must have verified
/// that both have identical content. Atomic: clone to a temp name, then rename over `dup`.
#[cfg(target_os = "macos")]
pub fn clone_replace(src: &Path, dup: &Path, expect: &FileId) -> Result<()> {
    extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32) -> libc::c_int;
    }
    const CLONE_NOFOLLOW: u32 = 0x0001;
    let dir = dup.parent().context("no parent")?;
    let tmp = dir.join(format!(".tierstore-clone-{}", crate::util::rand_id()));
    let a = cstr(src)?;
    let b = cstr(&tmp)?;
    let r = unsafe { clonefile(a.as_ptr(), b.as_ptr(), CLONE_NOFOLLOW) };
    if r != 0 {
        return Err(anyhow::Error::new(std::io::Error::last_os_error()).context("clonefile"));
    }
    // Keep the duplicate's own permissions and mtime.
    let m = std::fs::symlink_metadata(dup)?;
    let res = (|| -> Result<()> {
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(m.mode() & 0o7777))?;
        set_mtime(&tmp, m.mtime() * 1_000_000_000 + m.mtime_nsec())?;
        // The duplicate must still be the exact file that was verified.
        anyhow::ensure!(regular_file_id(dup)?.same_content_identity(expect), "duplicate changed before replacement");
        std::fs::rename(&tmp, dup)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

#[cfg(not(target_os = "macos"))]
pub fn clone_replace(_src: &Path, _dup: &Path, _expect: &FileId) -> Result<()> {
    bail!("copy-on-write clone replacement is only implemented on macOS/APFS")
}

pub fn set_mtime(p: &Path, mtime_ns: i64) -> Result<()> {
    let c = cstr(p)?;
    let ts = libc::timespec { tv_sec: (mtime_ns.div_euclid(1_000_000_000)) as libc::time_t, tv_nsec: (mtime_ns.rem_euclid(1_000_000_000)) as libc::c_long };
    let times = [libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT }, ts];
    let r = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
    if r != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn pid_alive(pid: i64) -> bool {
    if pid <= 0 || pid > i32::MAX as i64 {
        return false;
    }
    let r = unsafe { libc::kill(pid as libc::pid_t, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Exclusive advisory lock on a lock file (blocks). Released when the File is dropped.
pub fn lock_exclusive(p: &Path) -> Result<File> {
    use fs2::FileExt;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let f = OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(p)?;
    f.lock_exclusive()?;
    Ok(f)
}

pub fn try_lock_exclusive(p: &Path) -> Result<Option<File>> {
    use fs2::FileExt;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let f = OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(p)?;
    match f.try_lock_exclusive() {
        Ok(()) => Ok(Some(f)),
        Err(_) => Ok(None),
    }
}

/// Recursive size of a directory without following symlinks: (logical, allocated, files).
pub fn dir_usage(p: &Path) -> (u64, u64, u64) {
    let mut stack = vec![p.to_path_buf()];
    let (mut l, mut a, mut n) = (0u64, 0u64, 0u64);
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else { continue }; // DirEntry::metadata does not follow symlinks
            if m.is_dir() {
                stack.push(e.path());
            } else if m.is_file() {
                l += m.size();
                a += m.blocks() * 512;
                n += 1;
            }
        }
    }
    (l, a, n)
}
