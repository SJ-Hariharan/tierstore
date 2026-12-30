//! Tests for Tierstore v2: zero-LLM content digests, unified FTS5 BM25 memory, MCP resources,
//! PreToolUse auto-hydration hook, smart Zstd compression, FastCDC chunk dedup, and `tier auto`.

use serde_json::json;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use tempfile::TempDir;
use tierstore::archive;
use tierstore::backend;
use tierstore::config::BackendConfig;
use tierstore::engine::Engine;
use tierstore::inspect;
use tierstore::integrations::{handle_post_tool_use, handle_pre_compact, handle_pre_tool_use};
use tierstore::mcp::Session;
use tierstore::memory::{self, RememberInput};
use tierstore::policy;
use tierstore::restore;
use tierstore::transfer;

fn setup_env() -> (TempDir, std::path::PathBuf, std::path::PathBuf, Engine) {
    let tmp = TempDir::new().unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    let data = base.join("data");
    let root = base.join("root");
    let remote = base.join("remote");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&remote).unwrap();
    let mut e = Engine::open_at(&data, "test").unwrap();
    let mut cfg = e.cfg.clone();
    cfg.backend = BackendConfig { kind: "local".into(), path: Some(remote.to_string_lossy().into()), ..Default::default() };
    cfg.archive.quarantine_hours = 24;
    cfg.archive.min_size_bytes = 1024;
    cfg.archive.bundle_small_files = false;
    cfg.budgets.min_free_bytes = 0;
    cfg.budgets.hysteresis_bytes = 0;
    cfg.budgets.cloud_min_free_bytes = 0;
    cfg.approvals.notify = false;
    cfg.mcp.allow_restore = true;
    cfg.mcp.allow_archive = true;
    cfg.mcp.default_scopes = vec!["read".into(), "lease".into(), "restore".into(), "annotate".into(), "propose".into(), "archive".into()];
    e.set_config(cfg).unwrap();
    e.add_root(&root, false).unwrap();
    (tmp, data, root, e)
}

fn write_gguf(p: &Path) {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"GGUF");
    buf.extend_from_slice(&3u32.to_le_bytes()); // version 3
    buf.extend_from_slice(&42u64.to_le_bytes()); // tensor_count
    buf.extend_from_slice(&2u64.to_le_bytes()); // kv_count
                                                // general.architecture = "llama"
    let k1 = b"general.architecture";
    buf.extend_from_slice(&(k1.len() as u64).to_le_bytes());
    buf.extend_from_slice(k1);
    buf.extend_from_slice(&8u32.to_le_bytes()); // string
    let v1 = b"llama";
    buf.extend_from_slice(&(v1.len() as u64).to_le_bytes());
    buf.extend_from_slice(v1);
    // general.file_type = 15 (Q4_K_M)
    let k2 = b"general.file_type";
    buf.extend_from_slice(&(k2.len() as u64).to_le_bytes());
    buf.extend_from_slice(k2);
    buf.extend_from_slice(&4u32.to_le_bytes()); // u32
    buf.extend_from_slice(&15u32.to_le_bytes());
    std::fs::write(p, &buf).unwrap();
}

fn write_safetensors(p: &Path) {
    let hdr = json!({
        "model.embed": {"dtype": "BF16", "shape": [1000, 512], "data_offsets": [0, 1024]},
        "model.norm": {"dtype": "BF16", "shape": [512], "data_offsets": [1024, 2048]}
    });
    let hb = serde_json::to_vec(&hdr).unwrap();
    let mut buf = Vec::new();
    buf.extend_from_slice(&(hb.len() as u64).to_le_bytes());
    buf.extend_from_slice(&hb);
    buf.extend_from_slice(&vec![0u8; 2048]);
    std::fs::write(p, &buf).unwrap();
}

#[test]
fn digests_and_fts5_memory_and_mcp_resources() {
    let (_tmp, data, root, e) = setup_env();
    let proj = root.join("demo-proj");
    std::fs::create_dir_all(&proj).unwrap();

    // Create sample files for every digest type.
    let gguf = proj.join("small.gguf");
    write_gguf(&gguf);
    let st = proj.join("weights.safetensors");
    write_safetensors(&st);
    let csv = proj.join("metrics.csv");
    std::fs::write(&csv, "epoch,loss,accuracy\n1,0.5,0.8\n2,0.3,0.9\n").unwrap();
    let jsonl = proj.join("eval.jsonl");
    std::fs::write(&jsonl, "{\"prompt\":\"hi\",\"score\":0.9}\n{\"prompt\":\"bye\",\"score\":0.8}\n").unwrap();
    let md = proj.join("README.md");
    std::fs::write(&md, "# Demo Project\nThis evaluates quantized Llama checkpoints.\n").unwrap();
    std::fs::write(proj.join("Cargo.toml"), "[package]\nname = \"demo-proj\"\nversion = \"0.2.0\"\n[dependencies]\nanyhow = \"1\"\n").unwrap();

    assert!(inspect::inspect_and_store(&e, &gguf).unwrap().unwrap().summary.contains("Q4_K_M"));
    assert!(inspect::inspect_and_store(&e, &st).unwrap().unwrap().summary.contains("BF16"));
    assert!(inspect::inspect_and_store(&e, &csv).unwrap().unwrap().summary.contains("accuracy"));
    assert!(inspect::inspect_and_store(&e, &jsonl).unwrap().unwrap().summary.contains("prompt"));
    assert!(inspect::inspect_and_store(&e, &md).unwrap().unwrap().title.as_deref() == Some("Demo Project"));
    assert!(inspect::inspect_and_store(&e, &proj).unwrap().unwrap().summary.contains("Rust crate demo-proj"));

    // Remember -> Recall -> Forget + MEMORY.md
    let mem = memory::remember(
        &e,
        RememberInput {
            kind: "decision",
            title: "Quantization choice",
            content: "Keep Q4_K_M checkpoint archived after eval benchmark passes",
            project: Some(proj.to_str().unwrap()),
            tags: &["quant".into(), "benchmark".into()],
            paths: &[gguf.to_string_lossy().into()],
            pinned: true,
            supersedes: None,
            related_ids: &[],
        },
    )
    .unwrap();
    assert!(root.join(".tierstore/MEMORY.md").is_file());

    let hits = memory::recall(&e, "Q4_K_M", None, None, 10).unwrap();
    assert!(!hits.is_empty(), "expected FTS5 hit for Q4_K_M");
    assert!(hits.iter().any(|h| h.entity_type == "memory" && h.entity_id == mem.id));
    assert!(hits.iter().any(|h| h.entity_type == "digest" && h.path.ends_with("small.gguf")));

    // MCP initialize + resources + 4 new tools
    let mut sess = Session::new(&data, "claude-code", None);
    let init = sess
        .handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25", "clientInfo": {"name": "claude-code"}}}))
        .unwrap();
    assert!(init["result"]["capabilities"]["resources"].is_object());

    let rlist = sess.handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "resources/list"})).unwrap();
    assert_eq!(rlist["result"]["resources"].as_array().unwrap().len(), 3);

    let rread = sess.handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "resources/read", "params": {"uri": "tierstore://workspace"}})).unwrap();
    assert!(rread["result"]["contents"][0]["text"].as_str().unwrap().contains("Tierstore v2"));

    let (is_err, res) = sess.call("recall", json!({"query": "quantized"}));
    assert!(!is_err);
    assert!(!res["hits"].as_array().unwrap().is_empty());

    let (is_err, insp) = sess.call("inspect_artifact", json!({"path": gguf.to_string_lossy()}));
    assert!(!is_err);
    assert_eq!(insp["kind"], "model_gguf");

    let (is_err, rem) = sess.call("remember", json!({"title": "Temp note", "content": "ephemeral test entry"}));
    assert!(!is_err);
    let temp_id = rem["id"].as_str().unwrap().to_string();
    let (is_err, fgt) = sess.call("forget", json!({"id": temp_id}));
    assert!(!is_err);
    assert_eq!(fgt["removed"], true);
    sess.end();

    assert!(memory::forget(&e, &mem.id).unwrap());
}

#[test]
fn zstd_compression_and_fastcdc_chunk_dedup_roundtrip() {
    let (_tmp, _data, root, mut e) = setup_env();
    let mut cfg = e.cfg.clone();
    cfg.archive.compress_zstd = true;
    cfg.archive.chunk_threshold_bytes = 2 * 1024 * 1024; // 2 MiB threshold for test
    e.set_config(cfg).unwrap();

    // 1. Compressible file (< 2 MiB) -> zstd single object roundtrip
    let comp_file = root.join("logs.txt");
    let text = "INFO tierstore benchmark log line repeated many times for compression ratio\n".repeat(4000);
    std::fs::write(&comp_file, text.as_bytes()).unwrap();
    let q1 = archive::queue_archive(&e, &comp_file, false).unwrap();
    let stop = AtomicBool::new(false);
    transfer::drain_parallel(&e, 2, &stop).unwrap();
    let (comp, stored_sz): (String, i64) = e
        .db()
        .query_row("SELECT compression, stored_size FROM objects WHERE content_id=(SELECT content_id FROM artifacts WHERE id=?1)", [&q1.artifact_id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(comp, "zstd");
    assert!((stored_sz as u64) < (text.len() as u64) / 2);

    archive::evict(&e, &q1.artifact_id).unwrap();
    let ctl = backend::noop_ctl(&stop);
    let rest1 = restore::restore(&e, &q1.artifact_id, &restore::Opts { dest: None, lease_minutes: 0, ctl: &ctl }).unwrap();
    assert!(Path::new(&rest1.path).exists());
    assert_eq!(std::fs::read(&comp_file).unwrap(), text.as_bytes());

    // 2. FastCDC chunking + cross-file chunk dedup (two 11 MiB files sharing 10 MiB prefix > CHUNK_MAX 8 MiB)
    let prefix: Vec<u8> = (0..(10 * 1024 * 1024)).map(|i| ((i * 17 + i / 997) % 251) as u8).collect();
    let mut b1 = prefix.clone();
    b1.extend((0..(1024 * 1024)).map(|i| ((i * 29 + 3) % 251) as u8));
    let mut b2 = prefix;
    b2.extend((0..(1024 * 1024)).map(|i| ((i * 53 + 11) % 251) as u8));

    let f1 = root.join("model_v1.bin");
    let f2 = root.join("model_v2.bin");
    std::fs::write(&f1, &b1).unwrap();
    std::fs::write(&f2, &b2).unwrap();

    let qa = archive::queue_archive(&e, &f1, false).unwrap();
    transfer::drain_parallel(&e, 2, &stop).unwrap();
    let chunks_after_first: i64 = e.db().query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
    assert!(chunks_after_first >= 1);

    let qb = archive::queue_archive(&e, &f2, false).unwrap();
    transfer::drain_parallel(&e, 2, &stop).unwrap();
    let chunks_after_second: i64 = e.db().query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
    assert!(chunks_after_second < chunks_after_first * 2, "shared prefix chunks should deduplicate");

    archive::evict(&e, &qa.artifact_id).unwrap();
    archive::purge_artifact(&e, &qa.artifact_id).unwrap();
    archive::evict(&e, &qb.artifact_id).unwrap();
    archive::purge_artifact(&e, &qb.artifact_id).unwrap();

    restore::restore(&e, &qa.artifact_id, &restore::Opts { dest: None, lease_minutes: 0, ctl: &ctl }).unwrap();
    restore::restore(&e, &qb.artifact_id, &restore::Opts { dest: None, lease_minutes: 0, ctl: &ctl }).unwrap();
    assert_eq!(std::fs::read(&f1).unwrap(), b1);
    assert_eq!(std::fs::read(&f2).unwrap(), b2);
}

#[test]
fn pre_tool_use_auto_hydration_and_auto_presets() {
    let (_tmp, _data, root, mut e) = setup_env();
    // Test auto presets + idempotency
    let r = policy::apply_auto_preset(&mut e, "balanced").unwrap();
    assert_eq!(r["enabled"], true);
    assert_eq!(r["auto_rules"].as_array().unwrap().len(), 3);
    let r2 = policy::apply_auto_preset(&mut e, "balanced").unwrap();
    assert_eq!(r2["auto_rules"].as_array().unwrap().len(), 3);
    assert_eq!(e.cfg.approvals.rules.len(), 3);

    policy::apply_auto_preset(&mut e, "aggressive").unwrap();
    assert_eq!(e.cfg.automation.min_grace_hours, 6);
    policy::apply_auto_preset(&mut e, "conservative").unwrap();
    assert_eq!(e.cfg.automation.min_grace_hours, 72);
    policy::apply_auto_preset(&mut e, "off").unwrap();
    assert!(!e.cfg.automation.enabled);

    // Non-managed path exits cleanly with empty object
    let noop = handle_pre_tool_use(&e, &json!({"tool_name": "Read", "tool_input": {"file_path": "/tmp/unrelated.txt"}}).to_string());
    assert_eq!(noop, json!({}));

    // Archive + evict a file, then let PreToolUse transparently hydrate it
    let target = root.join("dataset.csv");
    let data = "id,val\n1,hello\n2,world\n".repeat(200);
    std::fs::write(&target, data.as_bytes()).unwrap();
    let q = archive::queue_archive(&e, &target, false).unwrap();
    let stop = AtomicBool::new(false);
    transfer::drain_parallel(&e, 1, &stop).unwrap();
    archive::evict(&e, &q.artifact_id).unwrap();
    assert!(!target.exists());

    let out = handle_pre_tool_use(&e, &json!({"tool_name": "Read", "tool_input": {"file_path": target.to_string_lossy()}}).to_string());
    assert!(target.exists(), "PreToolUse should auto-hydrate quarantined file");
    assert!(out["hookSpecificOutput"]["additionalContext"].as_str().unwrap().contains("auto-hydrated"));
    assert_eq!(std::fs::read(&target).unwrap(), data.as_bytes());
}

fn write_npy(p: &Path) {
    let mut dict = b"{'descr': '<f4', 'fortran_order': False, 'shape': (100, 256, 256), }".to_vec();
    let pad = 64 - ((10 + dict.len() + 1) % 64);
    dict.extend(std::iter::repeat_n(b' ', pad));
    dict.push(b'\n');
    let mut buf = Vec::new();
    buf.extend_from_slice(b"\x93NUMPY");
    buf.push(1);
    buf.push(0);
    buf.extend_from_slice(&(dict.len() as u16).to_le_bytes());
    buf.extend_from_slice(&dict);
    buf.extend_from_slice(&[0u8; 64]);
    std::fs::write(p, &buf).unwrap();
}

#[test]
fn v25_npy_digest_hybrid_rrf_graph_hooks_and_fast_quarantine() {
    use std::os::unix::fs::MetadataExt;
    let (_tmp, _data, root, e) = setup_env();
    let proj = root.join("mri-proj");
    std::fs::create_dir_all(&proj).unwrap();

    // 1. NumPy .npy digest + PostToolUse auto-indexing hook
    let npy = proj.join("bdneuro_images_256.npy");
    write_npy(&npy);
    let _ = handle_post_tool_use(&e, &json!({"tool_name": "Write", "tool_input": {"file_path": npy.to_string_lossy()}}).to_string());
    let dig = inspect::get_digest(&e, &npy).unwrap().expect("PostToolUse should index .npy");
    assert_eq!(dig.kind, "dataset_npy");
    assert!(dig.summary.contains("(100, 256, 256)"));
    assert!(dig.summary.contains("<f4"));

    // 2. Hybrid RRF: trigram subword match ("neuro_imag") + concept alias ("arrays")
    let sub_hits = memory::recall(&e, "neuro_imag", None, None, 10).unwrap();
    assert!(sub_hits.iter().any(|h| h.path.ends_with("bdneuro_images_256.npy")), "trigram subword should match: {sub_hits:?}");
    let alias_hits = memory::recall(&e, "numpy", None, None, 10).unwrap();
    assert!(alias_hits.iter().any(|h| h.path.ends_with("bdneuro_images_256.npy")));

    // 3. Memory superseding + knowledge-graph links
    let old_mem = memory::remember(
        &e,
        RememberInput {
            kind: "decision",
            title: "Old batch size",
            content: "Use batch_size=16 for baseline training run",
            project: Some(proj.to_str().unwrap()),
            tags: &["train".into()],
            paths: &[],
            pinned: false,
            supersedes: None,
            related_ids: &[],
        },
    )
    .unwrap();
    let new_mem = memory::remember(
        &e,
        RememberInput {
            kind: "decision",
            title: "Updated batch size",
            content: "Use batch_size=64 with gradient accumulation on M1",
            project: Some(proj.to_str().unwrap()),
            tags: &["train".into()],
            paths: &[],
            pinned: true,
            supersedes: Some(&old_mem.id),
            related_ids: &[],
        },
    )
    .unwrap();
    let h_active = memory::recall_opts(&e, "batch_size", None, Some("memory"), 10, false).unwrap();
    assert!(h_active.iter().any(|h| h.entity_id == new_mem.id));
    assert!(!h_active.iter().any(|h| h.entity_id == old_mem.id), "superseded memory should be hidden by default");
    let link_arr = h_active.iter().find(|h| h.entity_id == new_mem.id).unwrap().meta["links"].as_array().unwrap();
    assert!(link_arr.iter().any(|l| l["relation"] == "supersedes" && l["target_id"] == old_mem.id));
    let h_all = memory::recall_opts(&e, "batch_size", None, Some("memory"), 10, true).unwrap();
    assert!(h_all.iter().any(|h| h.entity_id == old_mem.id));

    // 4. PreCompact hook preserves workspace + pinned memories
    let pc = handle_pre_compact(&e, Some(&proj));
    let ctx = pc["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
    assert!(ctx.contains("Updated batch size"));
    assert!(ctx.contains("Active leases:"));

    // 5. Fast quarantine summary + per-volume pending_purge counts quarantined cleanups
    let target_dir = proj.join("target");
    std::fs::create_dir_all(&target_dir).unwrap();
    std::fs::write(target_dir.join("out.bin"), vec![1u8; 65536]).unwrap();
    std::fs::write(proj.join("Cargo.toml"), "[package]\nname=\"mri-proj\"\nversion=\"0.1.0\"\n").unwrap();
    let _cid = archive::clean_dir(&e, &target_dir).unwrap();
    let qs = archive::quarantine_summary_fast(&e).unwrap();
    assert_eq!(qs.items, 1);
    assert!(qs.alloc_bytes >= 65536);
    let dev = std::fs::symlink_metadata(&root).unwrap().dev();
    assert!(policy::pending_purge_bytes(&e, Some(dev)).unwrap() >= 65536);

    // 6. Streaming FastCDC cumulative progress is monotonic and reaches full file size
    let big = root.join("stream.bin");
    let payload: Vec<u8> = (0..(10 * 1024 * 1024)).map(|i| ((i * 19 + i / 503) % 251) as u8).collect();
    std::fs::write(&big, &payload).unwrap();
    let b3 = blake3::hash(&payload).to_hex().to_string();
    let stop = AtomicBool::new(false);
    let seen = std::sync::Mutex::new(Vec::<u64>::new());
    let prog = |n: u64| seen.lock().unwrap().push(n);
    let ctl = backend::Ctl { progress: &prog, cancel: &stop, bwlimit_bps: 0 };
    let (_refs, _stored) = tierstore::chunks::split_and_upload(&e, &big, &b3, false, &ctl).unwrap();
    let vals = seen.into_inner().unwrap();
    assert!(!vals.is_empty());
    assert!(vals.windows(2).all(|w| w[1] >= w[0]), "progress must be monotonic: {vals:?}");
    assert_eq!(*vals.last().unwrap(), payload.len() as u64);
}
