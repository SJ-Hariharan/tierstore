use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn now_ns() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as i64).unwrap_or(0)
}

/// Random lowercase hex id (128 bits) from the OS CSPRNG.
pub fn rand_id() -> String {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).expect("OS random source unavailable");
    hex::encode(b)
}

pub fn human_bytes(n: u64) -> String {
    const U: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// Parse "10GB", "512MiB", "1.5G", "0", "123" (bytes).
pub fn parse_bytes(s: &str) -> anyhow::Result<u64> {
    let t = s.trim();
    let split = t.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let v: f64 = num.parse().map_err(|_| anyhow::anyhow!("invalid size: {s}"))?;
    let mult: f64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" | "tib" => 1024.0f64.powi(4),
        u => anyhow::bail!("unknown size unit: {u}"),
    };
    if v < 0.0 || !v.is_finite() {
        anyhow::bail!("invalid size: {s}");
    }
    Ok((v * mult) as u64)
}

pub fn fmt_duration(secs: f64) -> String {
    if !secs.is_finite() {
        return "unknown".into();
    }
    let s = secs.round() as u64;
    if s < 90 {
        format!("{s}s")
    } else if s < 5400 {
        format!("{}m", s / 60)
    } else {
        format!("{:.1}h", s as f64 / 3600.0)
    }
}

/// Redact a path for logs: keeps only the file name's extension and depth.
pub fn redact(p: &str) -> String {
    let depth = p.matches('/').count();
    let ext = std::path::Path::new(p).extension().and_then(|e| e.to_str()).unwrap_or("");
    format!("<path depth={depth} ext={ext}>")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bytes() {
        assert_eq!(parse_bytes("10GB").unwrap(), 10 * 1024 * 1024 * 1024);
        assert_eq!(parse_bytes("512").unwrap(), 512);
        assert_eq!(parse_bytes("1.5k").unwrap(), 1536);
        assert!(parse_bytes("-1").is_err());
        assert!(parse_bytes("1x").is_err());
    }
}

/// "30GiB", "1.5 TB", "512MiB", "4096" → bytes. Binary (KiB/MiB/GiB/TiB) and decimal (KB/MB/GB/TB)
/// units; a bare number is bytes. None if it is not a size.
pub fn parse_size(s: &str) -> Option<u64> {
    let t = s.trim();
    let split = t.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: f64 = num.parse().ok()?;
    let mult: f64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "k" | "kb" => 1e3,
        "m" | "mb" => 1e6,
        "g" | "gb" => 1e9,
        "t" | "tb" => 1e12,
        "kib" => 1024.0,
        "mib" => 1024.0 * 1024.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    let v = n * mult;
    (v.is_finite() && v >= 0.0 && v < u64::MAX as f64).then_some(v.round() as u64)
}

#[cfg(test)]
mod size_tests {
    #[test]
    fn sizes() {
        use super::parse_size as p;
        assert_eq!(p("30GiB"), Some(30 << 30));
        assert_eq!(p("2 TiB"), Some(2 << 40));
        assert_eq!(p("1.5GB"), Some(1_500_000_000));
        assert_eq!(p("4096"), Some(4096));
        assert_eq!(p("true"), None);
        assert_eq!(p("12 parsecs"), None);
    }
}
