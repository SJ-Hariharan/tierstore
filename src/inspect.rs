//! Zero-LLM content digests: extracts structured metadata from ML weights (GGUF, Safetensors),
//! tabular datasets (CSV, TSV, JSONL, Parquet), docs (Markdown, text), and project manifests
//! (Cargo.toml, package.json, pyproject.toml, README.md) by reading at most small headers.

use crate::engine::Engine;
use crate::util::now;
use anyhow::{Context, Result};
use rusqlite::params;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

const MAX_TEXT_READ: usize = 64 * 1024;
const MAX_ST_HEADER: u64 = 16 * 1024 * 1024;
const MAX_GGUF_KV_SCAN: u64 = 2048;

#[derive(Debug, Clone, Serialize)]
pub struct DigestRecord {
    pub path: String,
    pub kind: String,
    pub project: Option<String>,
    pub title: Option<String>,
    pub summary: String,
    pub metadata: Value,
    pub updated_at: i64,
}

/// Inspect a file or project directory, store its digest in SQLite, and index it into FTS5.
pub fn inspect_and_store(e: &Engine, path: &Path) -> Result<Option<DigestRecord>> {
    let rec = if path.is_dir() { inspect_project(path)? } else { inspect_file(path)? };
    let Some(mut d) = rec else { return Ok(None) };
    d.project = d.project.or_else(|| project_for_path(e, path));
    store_digest(e, &d)?;
    Ok(Some(d))
}

/// Best-effort file/project digest without failing scans or uploads.
pub fn inspect_best_effort(e: &Engine, path: &Path) {
    let _ = inspect_and_store(e, path);
}

pub fn store_digest(e: &Engine, d: &DigestRecord) -> Result<()> {
    let meta_s = serde_json::to_string(&d.metadata)?;
    let db = e.db();
    db.execute(
        "INSERT INTO digests(path, kind, project, title, summary, metadata_json, content_hash, updated_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
         ON CONFLICT(path) DO UPDATE SET kind=excluded.kind, project=excluded.project, title=excluded.title,
           summary=excluded.summary, metadata_json=excluded.metadata_json, updated_at=excluded.updated_at",
        params![d.path, d.kind, d.project, d.title, d.summary, meta_s, Value::Null.as_str(), d.updated_at],
    )?;
    drop(db);
    let _ = crate::memory::index_digest(e, d);
    Ok(())
}

pub fn get_digest(e: &Engine, path: &Path) -> Result<Option<DigestRecord>> {
    let ps = path.to_string_lossy().to_string();
    let db = e.db();
    let mut st = db.prepare("SELECT path, kind, project, title, summary, metadata_json, updated_at FROM digests WHERE path=?1")?;
    let mut rows = st.query([&ps])?;
    let Some(r) = rows.next()? else { return Ok(None) };
    let meta_s: String = r.get(5)?;
    Ok(Some(DigestRecord {
        path: r.get(0)?,
        kind: r.get(1)?,
        project: r.get(2)?,
        title: r.get(3)?,
        summary: r.get(4)?,
        metadata: serde_json::from_str(&meta_s).unwrap_or_else(|_| json!({})),
        updated_at: r.get(6)?,
    }))
}

fn project_for_path(e: &Engine, path: &Path) -> Option<String> {
    let db = e.db();
    let mut cur = if path.is_dir() { Some(path) } else { path.parent() };
    while let Some(d) = cur {
        let s = d.to_string_lossy().to_string();
        if let Ok(found) = db.query_row("SELECT path FROM projects WHERE path=?1", [&s], |r| r.get::<_, String>(0)) {
            return Some(found);
        }
        cur = d.parent();
    }
    None
}

pub fn inspect_file(path: &Path) -> Result<Option<DigestRecord>> {
    let meta = std::fs::symlink_metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if !meta.file_type().is_file() {
        return Ok(None);
    }
    let size = meta.len();
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    let ps = path.to_string_lossy().to_string();
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();

    let res = match ext.as_str() {
        "gguf" => inspect_gguf(path, size).ok().flatten(),
        "safetensors" => inspect_safetensors(path, size).ok().flatten(),
        "npy" => inspect_npy(path, size).ok().flatten(),
        "npz" => inspect_npz(path, size).ok().flatten(),
        "csv" => inspect_delimited(path, size, b',', "csv").ok().flatten(),
        "tsv" => inspect_delimited(path, size, b'\t', "tsv").ok().flatten(),
        "jsonl" | "ndjson" => inspect_jsonl(path, size).ok().flatten(),
        "parquet" => inspect_parquet(path, size).ok().flatten(),
        "md" | "markdown" | "txt" | "rst" => inspect_text_doc(path, size).ok().flatten(),
        _ => {
            if size >= 6 {
                let mut magic = [0u8; 6];
                if File::open(path).and_then(|mut f| f.read_exact(&mut magic)).is_ok() {
                    if &magic[..4] == b"GGUF" {
                        return inspect_gguf(path, size);
                    }
                    if &magic[..4] == b"PAR1" {
                        return inspect_parquet(path, size);
                    }
                    if &magic == b"\x93NUMPY" {
                        return inspect_npy(path, size);
                    }
                }
            }
            None
        }
    };
    Ok(res.map(|mut d| {
        d.path = ps;
        if d.title.is_none() {
            d.title = Some(name);
        }
        d.updated_at = now();
        d
    }))
}

pub fn inspect_project(dir: &Path) -> Result<Option<DigestRecord>> {
    if !dir.is_dir() {
        return Ok(None);
    }
    let ps = dir.to_string_lossy().to_string();
    let dir_name = dir.file_name().and_then(|s| s.to_str()).unwrap_or("project").to_string();
    let mut parts = vec![];
    let mut meta = BTreeMap::<String, Value>::new();
    let mut title = dir_name.clone();

    let cargo = dir.join("Cargo.toml");
    if cargo.is_file() {
        if let Ok(text) = read_head_string(&cargo, MAX_TEXT_READ) {
            if let Ok(t) = text.parse::<toml::Table>() {
                if let Some(name) = t.get("package").and_then(|p| p.get("name")).and_then(|v| v.as_str()) {
                    title = name.to_string();
                }
                let ver = t.get("package").and_then(|p| p.get("version")).and_then(|v| v.as_str()).unwrap_or("?");
                let deps = t.get("dependencies").and_then(|d| d.as_table()).map(|d| d.len()).unwrap_or(0);
                let desc = t.get("package").and_then(|p| p.get("description")).and_then(|v| v.as_str()).unwrap_or("");
                meta.insert("ecosystem".into(), json!("rust"));
                meta.insert("version".into(), json!(ver));
                meta.insert("deps_count".into(), json!(deps));
                let mut s = format!("Rust crate {title} v{ver} ({deps} deps)");
                if !desc.is_empty() {
                    s.push_str(&format!(" — {}", truncate(desc, 160)));
                }
                parts.push(s);
            }
        }
    }

    let pkg = dir.join("package.json");
    if pkg.is_file() {
        if let Ok(text) = read_head_string(&pkg, MAX_TEXT_READ) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let Some(name) = v["name"].as_str() {
                    title = name.to_string();
                }
                let ver = v["version"].as_str().unwrap_or("?");
                let deps = v["dependencies"].as_object().map(|o| o.len()).unwrap_or(0) + v["devDependencies"].as_object().map(|o| o.len()).unwrap_or(0);
                meta.insert("ecosystem".into(), json!("node"));
                meta.insert("version".into(), json!(ver));
                meta.insert("deps_count".into(), json!(deps));
                let mut s = format!("Node package {title} v{ver} ({deps} deps)");
                if let Some(desc) = v["description"].as_str().filter(|d| !d.is_empty()) {
                    s.push_str(&format!(" — {}", truncate(desc, 160)));
                }
                parts.push(s);
            }
        }
    }

    let py = dir.join("pyproject.toml");
    if py.is_file() {
        if let Ok(text) = read_head_string(&py, MAX_TEXT_READ) {
            if let Ok(t) = text.parse::<toml::Table>() {
                if let Some(name) = t.get("project").and_then(|p| p.get("name")).and_then(|v| v.as_str()) {
                    title = name.to_string();
                }
                let deps = t.get("project").and_then(|p| p.get("dependencies")).and_then(|d| d.as_array()).map(|a| a.len()).unwrap_or(0);
                meta.insert("ecosystem".into(), json!("python"));
                meta.insert("deps_count".into(), json!(deps));
                parts.push(format!("Python project {title} ({deps} deps)"));
            }
        }
    }

    for rn in ["README.md", "README.MD", "README.txt", "README"] {
        let rp = dir.join(rn);
        if rp.is_file() {
            if let Ok(Some(rd)) = inspect_text_doc(&rp, rp.metadata().map(|m| m.len()).unwrap_or(0)) {
                parts.push(truncate(&rd.summary, 240));
                if let Some(rt) = rd.title {
                    meta.insert("readme_title".into(), json!(rt));
                }
                break;
            }
        }
    }

    if parts.is_empty() {
        return Ok(None);
    }
    Ok(Some(DigestRecord {
        path: ps,
        kind: "project".into(),
        project: Some(dir.to_string_lossy().to_string()),
        title: Some(title),
        summary: parts.join(" | "),
        metadata: Value::Object(meta.into_iter().collect()),
        updated_at: now(),
    }))
}

fn inspect_gguf(path: &Path, size: u64) -> Result<Option<DigestRecord>> {
    let mut f = BufReader::new(File::open(path)?);
    let mut magic = [0u8; 4];
    if f.read_exact(&mut magic).is_err() || &magic != b"GGUF" {
        return Ok(None);
    }
    let version = read_u32_le(&mut f)?;
    let tensor_count = read_u64_le(&mut f)?;
    let kv_count = read_u64_le(&mut f)?;
    let mut kvs = BTreeMap::<String, Value>::new();
    let max_kv = kv_count.min(MAX_GGUF_KV_SCAN);
    for _ in 0..max_kv {
        let Ok(key) = read_gguf_string(&mut f) else { break };
        let Ok(vtype) = read_u32_le(&mut f) else { break };
        match read_gguf_val(&mut f, vtype) {
            Ok(Some(v)) => {
                if key.starts_with("general.") || key.ends_with(".context_length") || key.ends_with(".embedding_length") || key.ends_with(".block_count") {
                    kvs.insert(key, v);
                }
            }
            Ok(None) => {}
            Err(_) => break,
        }
    }
    let arch = kvs.get("general.architecture").and_then(|v| v.as_str()).unwrap_or("unknown");
    let model_name = kvs.get("general.name").and_then(|v| v.as_str()).map(String::from);
    let ftype = kvs.get("general.file_type").and_then(|v| v.as_u64()).map(gguf_quant_name);
    let ctx = kvs.get(&format!("{arch}.context_length")).and_then(|v| v.as_u64());
    let layers = kvs.get(&format!("{arch}.block_count")).and_then(|v| v.as_u64());

    let mut summary = format!("GGUF v{version} model ({arch}, {tensor_count} tensors, {})", crate::util::human_bytes(size));
    if let Some(q) = ftype {
        summary.push_str(&format!(", quant={q}"));
    }
    if let Some(c) = ctx {
        summary.push_str(&format!(", ctx={c}"));
    }
    if let Some(l) = layers {
        summary.push_str(&format!(", layers={l}"));
    }
    if let Some(n) = &model_name {
        summary.push_str(&format!(" — {n}"));
    }
    let meta = json!({
        "format": "gguf",
        "version": version,
        "architecture": arch,
        "name": model_name,
        "quantization": ftype,
        "tensor_count": tensor_count,
        "context_length": ctx,
        "layers": layers,
        "size": size,
    });
    Ok(Some(DigestRecord { path: String::new(), kind: "model_gguf".into(), project: None, title: model_name, summary, metadata: meta, updated_at: 0 }))
}

fn inspect_safetensors(path: &Path, size: u64) -> Result<Option<DigestRecord>> {
    let mut f = File::open(path)?;
    let mut len_buf = [0u8; 8];
    if f.read_exact(&mut len_buf).is_err() {
        return Ok(None);
    }
    let header_len = u64::from_le_bytes(len_buf);
    if header_len == 0 || header_len > MAX_ST_HEADER || header_len + 8 > size {
        return Ok(None);
    }
    let mut header = vec![0u8; header_len as usize];
    f.read_exact(&mut header)?;
    let v: Value = serde_json::from_slice(&header)?;
    let Some(obj) = v.as_object() else { return Ok(None) };

    let mut tensor_count = 0u64;
    let mut total_params = 0u64;
    let mut dtypes = BTreeMap::<String, u64>::new();
    for (k, info) in obj {
        if k == "__metadata__" {
            continue;
        }
        tensor_count += 1;
        if let Some(dt) = info["dtype"].as_str() {
            *dtypes.entry(dt.to_string()).or_insert(0) += 1;
        }
        if let Some(shape) = info["shape"].as_array() {
            let n = shape.iter().filter_map(|d| d.as_u64()).fold(1u64, |a, b| a.saturating_mul(b));
            total_params = total_params.saturating_add(n);
        }
    }
    let primary_dtype = dtypes.iter().max_by_key(|(_, c)| *c).map(|(k, _)| k.clone()).unwrap_or_else(|| "unknown".into());
    let summary =
        format!("Safetensors ({} params, {tensor_count} tensors, dtype={primary_dtype}, {})", format_params(total_params), crate::util::human_bytes(size));
    Ok(Some(DigestRecord {
        path: String::new(),
        kind: "model_safetensors".into(),
        project: None,
        title: None,
        summary,
        metadata: json!({
            "format": "safetensors",
            "tensor_count": tensor_count,
            "total_params": total_params,
            "dtypes": dtypes,
            "primary_dtype": primary_dtype,
            "size": size,
        }),
        updated_at: 0,
    }))
}

fn inspect_delimited(path: &Path, size: u64, delim: u8, kind: &str) -> Result<Option<DigestRecord>> {
    let text = read_head_string(path, MAX_TEXT_READ)?;
    let mut lines = text.lines();
    let header_line = lines.next().unwrap_or("").trim();
    if header_line.is_empty() {
        return Ok(None);
    }
    let sep = delim as char;
    let cols: Vec<String> = header_line.split(sep).map(|c| c.trim().trim_matches('"').to_string()).filter(|c| !c.is_empty()).take(40).collect();
    let sample_rows = lines.take(200).count();
    let col_preview = cols.iter().take(10).cloned().collect::<Vec<_>>().join(", ");
    let extra = if cols.len() > 10 { format!(", +{} more", cols.len() - 10) } else { String::new() };
    let summary = format!(
        "{} dataset ({} cols, >= {sample_rows} sample rows, {}): [{col_preview}{extra}]",
        kind.to_ascii_uppercase(),
        cols.len(),
        crate::util::human_bytes(size)
    );
    Ok(Some(DigestRecord {
        path: String::new(),
        kind: format!("dataset_{kind}"),
        project: None,
        title: None,
        summary,
        metadata: json!({"format": kind, "columns": cols, "column_count": cols.len(), "sample_rows": sample_rows, "size": size}),
        updated_at: 0,
    }))
}

fn inspect_jsonl(path: &Path, size: u64) -> Result<Option<DigestRecord>> {
    let text = read_head_string(path, MAX_TEXT_READ)?;
    let mut keys = Vec::<String>::new();
    let mut sample_rows = 0u64;
    for line in text.lines().take(50) {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(t) {
            if keys.is_empty() {
                keys = obj.keys().take(20).cloned().collect();
            }
            sample_rows += 1;
        }
    }
    if sample_rows == 0 {
        return Ok(None);
    }
    let preview = keys.iter().take(10).cloned().collect::<Vec<_>>().join(", ");
    let summary = format!("JSONL dataset (>= {sample_rows} sample records, {}): keys=[{preview}]", crate::util::human_bytes(size));
    Ok(Some(DigestRecord {
        path: String::new(),
        kind: "dataset_jsonl".into(),
        project: None,
        title: None,
        summary,
        metadata: json!({"format": "jsonl", "keys": keys, "sample_rows": sample_rows, "size": size}),
        updated_at: 0,
    }))
}

fn inspect_parquet(path: &Path, size: u64) -> Result<Option<DigestRecord>> {
    let mut f = File::open(path)?;
    let mut magic = [0u8; 4];
    if f.read_exact(&mut magic).is_err() || &magic != b"PAR1" {
        return Ok(None);
    }
    let summary = format!("Parquet columnar dataset ({})", crate::util::human_bytes(size));
    Ok(Some(DigestRecord {
        path: String::new(),
        kind: "dataset_parquet".into(),
        project: None,
        title: None,
        summary,
        metadata: json!({"format": "parquet", "size": size}),
        updated_at: 0,
    }))
}

fn inspect_text_doc(path: &Path, size: u64) -> Result<Option<DigestRecord>> {
    let text = read_head_string(path, MAX_TEXT_READ)?;
    let mut title = None;
    let mut body_parts = Vec::<String>::new();
    for line in text.lines().take(60) {
        let t = line.trim();
        if t.is_empty() || t.starts_with("```") || t.starts_with("<!--") {
            continue;
        }
        if let Some(h) = t.strip_prefix('#') {
            let h = h.trim_start_matches('#').trim();
            if title.is_none() && !h.is_empty() {
                title = Some(truncate(h, 120));
                continue;
            }
        }
        body_parts.push(t.to_string());
        if body_parts.iter().map(|s| s.len()).sum::<usize>() >= 240 {
            break;
        }
    }
    if title.is_none() && body_parts.is_empty() {
        return Ok(None);
    }
    let summary = truncate(&body_parts.join(" "), 280);
    let summary = if summary.is_empty() { title.clone().unwrap_or_default() } else { summary };
    Ok(Some(DigestRecord {
        path: String::new(),
        kind: "document".into(),
        project: None,
        title,
        summary,
        metadata: json!({"format": "text", "size": size}),
        updated_at: 0,
    }))
}

fn inspect_npy(path: &Path, size: u64) -> Result<Option<DigestRecord>> {
    let mut f = File::open(path)?;
    let mut prefix = [0u8; 8];
    if f.read_exact(&mut prefix).is_err() || &prefix[..6] != b"\x93NUMPY" {
        return Ok(None);
    }
    let major = prefix[6];
    let hdr_len = if major == 1 {
        let mut b = [0u8; 2];
        f.read_exact(&mut b)?;
        u16::from_le_bytes(b) as usize
    } else {
        let mut b = [0u8; 4];
        f.read_exact(&mut b)?;
        u32::from_le_bytes(b) as usize
    };
    if hdr_len == 0 || hdr_len > 64 * 1024 {
        return Ok(None);
    }
    let mut hbuf = vec![0u8; hdr_len];
    f.read_exact(&mut hbuf)?;
    let header = String::from_utf8_lossy(&hbuf);
    let dtype = extract_py_str(&header, "descr").unwrap_or_else(|| "unknown".into());
    let shape = extract_py_tuple(&header, "shape");
    let elems: u64 = if shape.is_empty() { 1 } else { shape.iter().fold(1u64, |a, &b| a.saturating_mul(b)) };
    let shape_s = format!("({})", shape.iter().map(|d| d.to_string()).collect::<Vec<_>>().join(", "));
    let summary = format!("NumPy array shape={shape_s}, dtype={dtype}, {} elems ({})", format_params(elems), crate::util::human_bytes(size));
    Ok(Some(DigestRecord {
        path: String::new(),
        kind: "dataset_npy".into(),
        project: None,
        title: None,
        summary,
        metadata: json!({"format": "npy", "version": major, "dtype": dtype, "shape": shape, "elements": elems, "size": size}),
        updated_at: 0,
    }))
}

fn inspect_npz(path: &Path, size: u64) -> Result<Option<DigestRecord>> {
    let f = File::open(path)?;
    let mut buf = Vec::with_capacity(64 * 1024);
    f.take((64 * 1024) as u64).read_to_end(&mut buf)?;
    if buf.len() < 4 || &buf[..4] != b"PK\x03\x04" {
        return Ok(None);
    }
    let mut names = Vec::<String>::new();
    let mut i = 0usize;
    while i + 30 <= buf.len() && names.len() < 20 {
        if &buf[i..i + 4] == b"PK\x03\x04" {
            let fn_len = u16::from_le_bytes([buf[i + 26], buf[i + 27]]) as usize;
            let ex_len = u16::from_le_bytes([buf[i + 28], buf[i + 29]]) as usize;
            let comp_sz = u32::from_le_bytes([buf[i + 18], buf[i + 19], buf[i + 20], buf[i + 21]]) as usize;
            if i + 30 + fn_len <= buf.len() {
                let nm = String::from_utf8_lossy(&buf[i + 30..i + 30 + fn_len]).to_string();
                if nm.ends_with(".npy") {
                    names.push(nm);
                }
            }
            let step = 30usize.saturating_add(fn_len).saturating_add(ex_len).saturating_add(comp_sz);
            if step == 0 || i + step >= buf.len() {
                break;
            }
            i += step;
        } else {
            break;
        }
    }
    let preview = if names.is_empty() { "archive".into() } else { names.join(", ") };
    let summary = format!("NumPy NPZ archive ({}) arrays=[{preview}]", crate::util::human_bytes(size));
    Ok(Some(DigestRecord {
        path: String::new(),
        kind: "dataset_npz".into(),
        project: None,
        title: None,
        summary,
        metadata: json!({"format": "npz", "arrays": names, "size": size}),
        updated_at: 0,
    }))
}

fn extract_py_str(s: &str, key: &str) -> Option<String> {
    let needle = format!("'{key}'");
    let pos = s.find(&needle)?;
    let rest = s[pos + needle.len()..].trim_start().strip_prefix(':')?.trim_start();
    let quote = rest.chars().next().filter(|c| *c == '\'' || *c == '"')?;
    let inner = &rest[1..];
    let end = inner.find(quote)?;
    Some(inner[..end].to_string())
}

fn extract_py_tuple(s: &str, key: &str) -> Vec<u64> {
    let needle = format!("'{key}'");
    let Some(pos) = s.find(&needle) else { return vec![] };
    let rest = s[pos + needle.len()..].trim_start();
    let Some(after_colon) = rest.strip_prefix(':').map(str::trim_start) else { return vec![] };
    let Some(after_paren) = after_colon.strip_prefix('(') else { return vec![] };
    let Some(end) = after_paren.find(')') else { return vec![] };
    after_paren[..end].split(',').filter_map(|p| p.trim().parse::<u64>().ok()).collect()
}

fn read_head_string(path: &Path, max_bytes: usize) -> Result<String> {
    let f = File::open(path)?;
    let mut buf = Vec::with_capacity(max_bytes.min(8192));
    f.take(max_bytes as u64).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).to_string())
}

fn read_u32_le(r: &mut impl Read) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64_le(r: &mut impl Read) -> Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn read_gguf_string(r: &mut impl Read) -> Result<String> {
    let len = read_u64_le(r)?;
    anyhow::ensure!(len <= 64 * 1024, "GGUF string too large");
    let mut b = vec![0u8; len as usize];
    r.read_exact(&mut b)?;
    Ok(String::from_utf8_lossy(&b).to_string())
}

fn skip_bytes(r: &mut impl Read, mut n: u64) -> Result<()> {
    let mut buf = [0u8; 4096];
    while n > 0 {
        let take = n.min(buf.len() as u64) as usize;
        r.read_exact(&mut buf[..take])?;
        n -= take as u64;
    }
    Ok(())
}

fn read_gguf_val(r: &mut impl Read, vtype: u32) -> Result<Option<Value>> {
    match vtype {
        0 => {
            let mut b = [0u8; 1];
            r.read_exact(&mut b)?;
            Ok(Some(json!(b[0])))
        }
        1 => {
            let mut b = [0u8; 1];
            r.read_exact(&mut b)?;
            Ok(Some(json!(b[0] as i8)))
        }
        2 => {
            let mut b = [0u8; 2];
            r.read_exact(&mut b)?;
            Ok(Some(json!(u16::from_le_bytes(b))))
        }
        3 => {
            let mut b = [0u8; 2];
            r.read_exact(&mut b)?;
            Ok(Some(json!(i16::from_le_bytes(b))))
        }
        4 => Ok(Some(json!(read_u32_le(r)?))),
        5 => {
            let mut b = [0u8; 4];
            r.read_exact(&mut b)?;
            Ok(Some(json!(i32::from_le_bytes(b))))
        }
        6 => {
            let mut b = [0u8; 4];
            r.read_exact(&mut b)?;
            Ok(Some(json!(f32::from_le_bytes(b))))
        }
        7 => {
            let mut b = [0u8; 1];
            r.read_exact(&mut b)?;
            Ok(Some(json!(b[0] != 0)))
        }
        8 => Ok(Some(json!(read_gguf_string(r)?))),
        9 => {
            // Array: read element type and count, then skip elements to avoid loading vocab arrays.
            let et = read_u32_le(r)?;
            let count = read_u64_le(r)?;
            if count > 2_000_000 {
                anyhow::bail!("GGUF array too large");
            }
            match et {
                0 | 1 | 7 => skip_bytes(r, count)?,
                2 | 3 => skip_bytes(r, count * 2)?,
                4..=6 => skip_bytes(r, count * 4)?,
                10..=12 => skip_bytes(r, count * 8)?,
                8 => {
                    for _ in 0..count {
                        let len = read_u64_le(r)?;
                        skip_bytes(r, len)?;
                    }
                }
                _ => anyhow::bail!("unsupported GGUF array element type {et}"),
            }
            Ok(None)
        }
        10 => Ok(Some(json!(read_u64_le(r)?))),
        11 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)?;
            Ok(Some(json!(i64::from_le_bytes(b))))
        }
        12 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)?;
            Ok(Some(json!(f64::from_le_bytes(b))))
        }
        _ => anyhow::bail!("unknown GGUF value type {vtype}"),
    }
}

fn gguf_quant_name(ft: u64) -> &'static str {
    match ft {
        0 => "F32",
        1 => "F16",
        2 => "Q4_0",
        3 => "Q4_1",
        7 => "Q8_0",
        8 => "Q5_0",
        9 => "Q5_1",
        10 => "Q2_K",
        11 => "Q3_K_S",
        12 => "Q3_K_M",
        13 => "Q3_K_L",
        14 => "Q4_K_S",
        15 => "Q4_K_M",
        16 => "Q5_K_S",
        17 => "Q5_K_M",
        18 => "Q6_K",
        _ => "custom",
    }
}

fn format_params(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
