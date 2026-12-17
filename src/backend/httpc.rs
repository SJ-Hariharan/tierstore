//! Minimal blocking HTTP/1.1 client over a Unix-domain socket, for rclone's remote-control
//! server (`rclone rcd --rc-addr unix://…`). One request per connection (`Connection: close`).
//! Response bodies are *streamed*: a multi-gigabyte download never sits in memory.

use anyhow::{bail, Context, Result};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

/// A response whose body has not been read yet.
pub struct Response {
    pub status: u16,
    headers: Vec<(String, String)>,
    body: Body,
}

enum Body {
    Length(std::io::Take<BufReader<UnixStream>>),
    Chunked { r: BufReader<UnixStream>, left: u64, done: bool },
    UntilClose(BufReader<UnixStream>),
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn content_length(&self) -> Option<u64> {
        self.header("content-length").and_then(|v| v.trim().parse().ok())
    }

    /// Read the whole body (only for small JSON replies).
    pub fn into_bytes(mut self, limit: usize) -> Result<Vec<u8>> {
        let mut v = Vec::new();
        (&mut self).take(limit as u64 + 1).read_to_end(&mut v)?;
        anyhow::ensure!(v.len() <= limit, "response body larger than {limit} bytes");
        Ok(v)
    }
}

impl Read for Response {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.body {
            Body::Length(r) => r.read(buf),
            Body::UntilClose(r) => r.read(buf),
            Body::Chunked { r, left, done } => {
                if *done || buf.is_empty() {
                    return Ok(0);
                }
                if *left == 0 {
                    let mut line = String::new();
                    r.read_line(&mut line)?;
                    let size = line.trim().split(';').next().unwrap_or("");
                    let n = u64::from_str_radix(size, 16).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad chunk size"))?;
                    if n == 0 {
                        *done = true;
                        // trailers until the empty line
                        loop {
                            let mut t = String::new();
                            if r.read_line(&mut t)? == 0 || t == "\r\n" || t == "\n" {
                                break;
                            }
                        }
                        return Ok(0);
                    }
                    *left = n;
                }
                let want = (*left).min(buf.len() as u64) as usize;
                let n = r.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "connection closed inside a chunk"));
                }
                *left -= n as u64;
                if *left == 0 {
                    let mut crlf = [0u8; 2];
                    r.read_exact(&mut crlf)?;
                }
                Ok(n)
            }
        }
    }
}

pub struct Request<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub basic_auth: &'a str,
    pub json: Option<&'a [u8]>,
    pub range: Option<(u64, u64)>,
    pub timeout: Duration,
}

pub fn send(sock: &Path, rq: &Request) -> Result<Response> {
    let s = UnixStream::connect(sock).with_context(|| format!("connect {}", sock.display()))?;
    s.set_read_timeout(Some(rq.timeout))?;
    s.set_write_timeout(Some(rq.timeout))?;
    let mut w = std::io::BufWriter::new(s.try_clone()?);
    anyhow::ensure!(!rq.path.contains(['\r', '\n', ' ']), "invalid request path");
    write!(w, "{} {} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic {}\r\nConnection: close\r\n", rq.method, rq.path, rq.basic_auth)?;
    if let Some((off, len)) = rq.range {
        anyhow::ensure!(len > 0, "empty range");
        write!(w, "Range: bytes={}-{}\r\n", off, off + len - 1)?;
    }
    match rq.json {
        Some(b) => write!(w, "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n", b.len())?,
        None => write!(w, "Content-Length: 0\r\n\r\n")?,
    }
    if let Some(b) = rq.json {
        w.write_all(b)?;
    }
    w.flush()?;
    drop(w);

    let mut r = BufReader::with_capacity(256 << 10, s);
    let mut status_line = String::new();
    r.read_line(&mut status_line)?;
    let status: u16 = status_line.split_whitespace().nth(1).and_then(|x| x.parse().ok()).with_context(|| format!("bad HTTP status line {status_line:?}"))?;
    let mut headers = vec![];
    loop {
        let mut l = String::new();
        if r.read_line(&mut l)? == 0 {
            bail!("connection closed in headers");
        }
        let l = l.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let chunked = headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked"));
    let len = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.parse::<u64>().ok());
    let body = if chunked {
        Body::Chunked { r, left: 0, done: false }
    } else if let Some(n) = len {
        Body::Length(r.take(n))
    } else {
        Body::UntilClose(r)
    };
    Ok(Response { status, headers, body })
}

/// Standard base64 (for the Basic auth header).
pub fn base64(v: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut o = String::with_capacity(v.len().div_ceil(3) * 4);
    for c in v.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        o.push(T[(n >> 18) as usize & 63] as char);
        o.push(T[(n >> 12) as usize & 63] as char);
        o.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        o.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    o
}

/// Percent-encode a path for the request line (keeps `/` and `:`).
pub fn pct(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~/:,=".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

#[cfg(test)]
mod tests {
    #[test]
    fn b64() {
        assert_eq!(super::base64(b"u:p"), "dTpw");
        assert_eq!(super::base64(b"ab"), "YWI=");
        assert_eq!(super::base64(b"abc"), "YWJj");
        assert_eq!(super::base64(b"a"), "YQ==");
    }
}
