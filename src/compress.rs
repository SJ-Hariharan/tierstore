//! Smart Zstandard compression for cold archive objects and FastCDC chunks.
//!
//! Already-compressed media/archives (zip, gzip, zstd, png, jpeg, mp4, …) are skipped by magic
//! bytes and a fast 64 KiB trial ratio check so CPU is never wasted on incompressible blobs.

use anyhow::{Context, Result};
use md5::{Digest, Md5};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

pub const ZSTD_LEVEL: i32 = 3;
const TRIAL_BYTES: usize = 64 * 1024;
const RATIO_NUM: u64 = 92; // keep compressed only when stored_size < raw_size * 0.92
const RATIO_DEN: u64 = 100;

#[derive(Debug, Clone)]
pub struct CompressOutcome {
    /// "zstd" | "none"
    pub compression: &'static str,
    pub raw_size: u64,
    pub stored_size: u64,
    pub raw_b3: String,
    pub raw_md5: String,
    pub stored_md5: String,
}

/// True when the leading magic bytes identify an already-compressed container or media format.
pub fn should_skip_magic(head: &[u8]) -> bool {
    if head.len() >= 4 {
        let h4 = &head[..4];
        if h4 == b"PK\x03\x04" || h4 == b"PK\x05\x06" || h4 == b"PK\x07\x08" {
            return true; // zip / docx / xlsx / jar / whl
        }
        if h4 == [0x28, 0xb5, 0x2f, 0xfd] {
            return true; // zstd
        }
        if h4 == b"Rar!" {
            return true; // rar
        }
    }
    if head.len() >= 2 && head[..2] == [0x1f, 0x8b] {
        return true; // gzip
    }
    if head.len() >= 3 && (&head[..3] == b"BZh" || head[..3] == [0xff, 0xd8, 0xff]) {
        return true; // bzip2 / jpeg
    }
    if head.len() >= 6 && (&head[..6] == b"\xfd7zXZ\x00" || &head[..6] == b"7z\xbc\xaf\x27\x1c") {
        return true; // xz / 7z
    }
    if head.len() >= 8 && (&head[..8] == b"\x89PNG\r\n\x1a\n" || &head[4..8] == b"ftyp") {
        return true; // png / mp4 / mov / heic / avif
    }
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return true; // webp
    }
    false
}

/// Compresses `data` with zstd only if it shrinks below 92% of the raw size.
pub fn compress_bytes_if_worth(data: &[u8]) -> (Vec<u8>, &'static str) {
    if data.len() < 4096 || should_skip_magic(&data[..data.len().min(16)]) {
        return (data.to_vec(), "none");
    }
    let sample_len = data.len().min(TRIAL_BYTES);
    if let Ok(trial) = zstd::encode_all(&data[..sample_len], ZSTD_LEVEL) {
        if (trial.len() as u64) * RATIO_DEN >= (sample_len as u64) * RATIO_NUM {
            return (data.to_vec(), "none");
        }
    }
    if let Ok(out) = zstd::encode_all(data, ZSTD_LEVEL) {
        if (out.len() as u64) * RATIO_DEN < (data.len() as u64) * RATIO_NUM {
            return (out, "zstd");
        }
    }
    (data.to_vec(), "none")
}

/// Decompresses a zstd byte slice.
pub fn decompress_zstd_bytes(data: &[u8]) -> Result<Vec<u8>> {
    zstd::decode_all(data).context("decompress zstd chunk")
}

/// Decides whether `src` is worth compressing (magic + 64 KiB trial) and writes either a zstd
/// stream or no file (when `"none"`, caller uploads `src` directly without duplicating bytes on disk).
pub fn smart_compress_file(src: &Path, dst: &Path, enable_zstd: bool) -> Result<CompressOutcome> {
    let mut f = File::open(src).with_context(|| format!("open {}", src.display()))?;
    let raw_size = f.metadata()?.len();

    let mut head = [0u8; TRIAL_BYTES];
    let head_n = read_full_or_eof(&mut f, &mut head)?;
    let try_zstd = enable_zstd
        && raw_size >= TRIAL_BYTES as u64
        && !should_skip_magic(&head[..head_n.min(16)])
        && zstd::encode_all(&head[..head_n], ZSTD_LEVEL).map(|t| (t.len() as u64) * RATIO_DEN < (head_n as u64) * RATIO_NUM).unwrap_or(false);

    f.seek(SeekFrom::Start(0))?;
    if try_zstd {
        let out_f = File::create(dst).with_context(|| format!("create {}", dst.display()))?;
        let mut mw = Md5Writer { inner: out_f, hasher: Md5::new(), written: 0 };
        let mut enc = zstd::stream::Encoder::new(&mut mw, ZSTD_LEVEL).context("init zstd encoder")?;
        let mut b3 = blake3::Hasher::new();
        let mut raw_md5 = Md5::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut seen = 0u64;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            b3.update(&buf[..n]);
            raw_md5.update(&buf[..n]);
            enc.write_all(&buf[..n])?;
            seen += n as u64;
        }
        let mw_ref = enc.finish().context("finish zstd stream")?;
        mw_ref.inner.flush()?;
        let stored_size = mw_ref.written;
        let stored_md5 = hex::encode(mw_ref.hasher.clone().finalize());
        if stored_size * RATIO_DEN < seen * RATIO_NUM {
            return Ok(CompressOutcome {
                compression: "zstd",
                raw_size: seen,
                stored_size,
                raw_b3: b3.finalize().to_hex().to_string(),
                raw_md5: hex::encode(raw_md5.finalize()),
                stored_md5,
            });
        }
        let _ = std::fs::remove_file(dst);
        f.seek(SeekFrom::Start(0))?;
    }

    let mut b3 = blake3::Hasher::new();
    let mut raw_md5 = Md5::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut seen = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        b3.update(&buf[..n]);
        raw_md5.update(&buf[..n]);
        seen += n as u64;
    }
    let raw_md5_hex = hex::encode(raw_md5.finalize());
    Ok(CompressOutcome {
        compression: "none",
        raw_size: seen,
        stored_size: seen,
        raw_b3: b3.finalize().to_hex().to_string(),
        raw_md5: raw_md5_hex.clone(),
        stored_md5: raw_md5_hex,
    })
}

/// Streams zstd decompression from `src` into `dst`, returning `(raw_blake3, raw_bytes)`.
pub fn decompress_zstd_to_file(src: &Path, dst: &mut File) -> Result<(String, u64)> {
    decompress_zstd_to_writer(src, dst)
}

/// Streams zstd decompression from `src` into any writer, returning `(raw_blake3, raw_bytes)`.
pub fn decompress_zstd_to_writer(src: &Path, dst: &mut dyn Write) -> Result<(String, u64)> {
    let f = File::open(src).with_context(|| format!("open compressed {}", src.display()))?;
    let mut dec = zstd::stream::Decoder::new(f).context("init zstd decoder")?;
    let mut b3 = blake3::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = dec.read(&mut buf)?;
        if n == 0 {
            break;
        }
        b3.update(&buf[..n]);
        dst.write_all(&buf[..n])?;
        total += n as u64;
    }
    Ok((b3.finalize().to_hex().to_string(), total))
}

fn read_full_or_eof(r: &mut impl Read, buf: &mut [u8]) -> Result<usize> {
    let mut off = 0;
    while off < buf.len() {
        let n = r.read(&mut buf[off..])?;
        if n == 0 {
            break;
        }
        off += n;
    }
    Ok(off)
}

struct Md5Writer<W: Write> {
    inner: W,
    hasher: Md5,
    written: u64,
}

impl<W: Write> Write for Md5Writer<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}
