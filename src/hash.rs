//! Single-pass content hashing: BLAKE3 (content id, dedup key) and MD5 (matches the checksum
//! Google Drive computes server-side, used for remote verification without read-back).

use crate::fsutil::{open_nofollow, FileId};
use anyhow::{bail, Result};
use md5::{Digest, Md5};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub const BUF: usize = 1 << 20; // 1 MiB: bounded memory regardless of file size

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hashes {
    pub b3: String,
    pub md5: String,
    pub size: u64,
}

pub struct Hasher {
    b3: blake3::Hasher,
    md5: Md5,
    n: u64,
}

impl Default for Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Hasher {
    pub fn new() -> Self {
        Hasher { b3: blake3::Hasher::new(), md5: Md5::new(), n: 0 }
    }
    pub fn update(&mut self, d: &[u8]) {
        self.b3.update(d);
        self.md5.update(d);
        self.n += d.len() as u64;
    }
    pub fn finish(self) -> Hashes {
        Hashes { b3: self.b3.finalize().to_hex().to_string(), md5: hex::encode(self.md5.finalize()), size: self.n }
    }
}

/// Hash a regular file and return its hashes plus the identity observed while hashing.
/// Fails if the file is a symlink, or if its identity changed between open and end of read
/// (concurrent modification), so a hash is never attributed to content it did not see.
pub fn hash_file(p: &Path) -> Result<(Hashes, FileId)> {
    let before = crate::fsutil::regular_file_id(p)?;
    let mut f = open_nofollow(p)?;
    let fm = f.metadata()?;
    if fm.ino() != before.ino || fm.dev() != before.dev {
        bail!("file replaced while opening: {}", p.display());
    }
    let mut h = Hasher::new();
    let mut buf = vec![0u8; BUF];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let after = crate::fsutil::regular_file_id(p)?;
    let after_fd = crate::fsutil::FileId::from_meta(&f.metadata()?);
    if !before.same_content_identity(&after) || !before.same_content_identity(&after_fd) {
        bail!("file changed while hashing: {}", p.display());
    }
    let hs = h.finish();
    if hs.size != before.size {
        bail!("file size changed while hashing: {}", p.display());
    }
    Ok((hs, before))
}

/// BLAKE3 of an arbitrary reader (used for read-back verification of remote objects).
pub fn b3_reader<R: Read>(mut r: R) -> Result<(String, u64)> {
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; BUF];
    let mut n_total = 0u64;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        n_total += n as u64;
    }
    Ok((h.finalize().to_hex().to_string(), n_total))
}

/// Cheap pre-filter for duplicate detection: first and last 64 KiB plus size.
pub fn quick_sig(p: &Path) -> Result<String> {
    use std::io::{Seek, SeekFrom};
    let mut f = open_nofollow(p)?;
    let size = f.metadata()?.len();
    let mut h = blake3::Hasher::new();
    h.update(&size.to_le_bytes());
    let mut buf = vec![0u8; 65536];
    let n = f.read(&mut buf)?;
    h.update(&buf[..n]);
    if size > 131072 {
        f.seek(SeekFrom::End(-65536))?;
        let mut tail = vec![0u8; 65536];
        f.read_exact(&mut tail)?;
        h.update(&tail);
    }
    Ok(h.finalize().to_hex().to_string())
}

/// Very small heuristic secret sniffing for small files before upload. Explicit protected rules
/// remain the primary control; this only adds a second line of defence.
pub fn looks_secret(p: &Path) -> bool {
    let Ok(mut f) = open_nofollow(p) else {
        return false;
    };
    let mut buf = vec![0u8; 16384];
    let n = f.read(&mut buf).unwrap_or(0);
    let s = String::from_utf8_lossy(&buf[..n]);
    const MARKERS: &[&str] = &[
        "-----BEGIN RSA PRIVATE KEY-----",
        "-----BEGIN OPENSSH PRIVATE KEY-----",
        "-----BEGIN PRIVATE KEY-----",
        "-----BEGIN EC PRIVATE KEY-----",
        "-----BEGIN PGP PRIVATE KEY BLOCK-----",
        "-----BEGIN ENCRYPTED PRIVATE KEY-----",
        "\"private_key\":",
        "aws_secret_access_key",
    ];
    if MARKERS.iter().any(|m| s.contains(m)) {
        return true;
    }
    // AWS access key id shape
    s.as_bytes().windows(20).any(|w| w.starts_with(b"AKIA") && w[4..].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn known_vectors() {
        let mut h = Hasher::new();
        h.update(b"abc");
        let r = h.finish();
        assert_eq!(r.md5, "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(r.b3, "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85");
    }
}
