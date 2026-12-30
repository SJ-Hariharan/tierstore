//! Integration tests for the native Rust Google Drive API v3 backend (`GDriveBackend`)
//! using an in-process `tiny_http` mock of Drive v3 + OAuth2 token refresh.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use tempfile::TempDir;
use tierstore::backend::gdrive::{GDriveAuth, GDriveBackend, GDriveOptions};
use tierstore::backend::{self, Backend, ErrKind};

#[derive(Clone)]
struct MockFile {
    id: String,
    name: String,
    parent: String,
    mime: String,
    bytes: Vec<u8>,
}

struct MockState {
    next_id: usize,
    files: HashMap<String, MockFile>,
    sessions: HashMap<String, (String, String, Vec<u8>)>, // session_id -> (name, parent, data)
    force_401_once: bool,
    force_403_quota: bool,
    force_429_once: bool,
    token_refreshes: usize,
    list_calls: usize,
}

impl MockState {
    fn new() -> Self {
        Self {
            next_id: 1,
            files: HashMap::new(),
            sessions: HashMap::new(),
            force_401_once: false,
            force_403_quota: false,
            force_429_once: false,
            token_refreshes: 0,
            list_calls: 0,
        }
    }

    fn alloc_id(&mut self, prefix: &str) -> String {
        let id = format!("{prefix}_{}", self.next_id);
        self.next_id += 1;
        id
    }
}

fn md5_hex(data: &[u8]) -> String {
    use md5::{Digest, Md5};
    hex::encode(Md5::digest(data))
}

fn start_mock() -> (String, Arc<Mutex<MockState>>, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let srv = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = srv.server_addr().to_ip().unwrap();
    let base = format!("http://{addr}");
    let st = Arc::new(Mutex::new(MockState::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let st_c = st.clone();
    let stop_c = stop.clone();
    let base_c = base.clone();

    let h = thread::spawn(move || {
        while !stop_c.load(Ordering::Relaxed) {
            let Ok(Some(mut req)) = srv.recv_timeout(std::time::Duration::from_millis(50)) else { continue };
            let method = req.method().as_str().to_string();
            let raw_url = req.url().to_string();
            let (path, query) = raw_url.split_once('?').unwrap_or((raw_url.as_str(), ""));
            let mut body = Vec::new();
            let _ = req.as_reader().read_to_end(&mut body);

            if path == "/token" && method == "POST" {
                let mut g = st_c.lock().unwrap();
                g.token_refreshes += 1;
                let json = serde_json::json!({"access_token": "tok_refreshed", "expires_in": 3600});
                let _ = req.respond(tiny_http::Response::from_string(json.to_string()).with_status_code(200));
                continue;
            }

            // Simulate transient 429 or 401 or 403 quota when armed.
            {
                let mut g = st_c.lock().unwrap();
                if g.force_403_quota && path.starts_with("/drive/v3/files") {
                    g.force_403_quota = false;
                    let msg = serde_json::json!({"error": {"errors": [{"reason": "dailyLimitExceeded"}], "message": "User quota exceeded"}});
                    let _ = req.respond(tiny_http::Response::from_string(msg.to_string()).with_status_code(403));
                    continue;
                }
                if g.force_429_once && path.starts_with("/drive/v3/files") {
                    g.force_429_once = false;
                    let _ = req.respond(tiny_http::Response::from_string("rate limited").with_status_code(429));
                    continue;
                }
                if g.force_401_once && path.starts_with("/drive/v3/") {
                    g.force_401_once = false;
                    let _ = req.respond(tiny_http::Response::from_string("unauthorized").with_status_code(401));
                    continue;
                }
            }

            if path == "/drive/v3/about" && method == "GET" {
                let resp = serde_json::json!({"storageQuota": {"limit": "5000000000000", "usage": "1000000000000"}});
                let _ = req.respond(tiny_http::Response::from_string(resp.to_string()).with_status_code(200));
                continue;
            }

            if path == "/drive/v3/files" && method == "GET" {
                let mut g = st_c.lock().unwrap();
                g.list_calls += 1;
                let q = query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == "q").map(|(_, v)| pct_dec(v)).unwrap_or_default();
                let files: Vec<serde_json::Value> = g
                    .files
                    .values()
                    .filter(|f| {
                        let name_ok = !q.contains("name = '") || q.contains(&format!("name = '{}'", f.name));
                        let parent_ok = !q.contains(" in parents") || q.contains(&format!("'{}' in parents", f.parent));
                        name_ok && parent_ok
                    })
                    .map(|f| {
                        serde_json::json!({
                            "id": f.id,
                            "name": f.name,
                            "mimeType": f.mime,
                            "size": f.bytes.len().to_string(),
                            "md5Checksum": md5_hex(&f.bytes),
                        })
                    })
                    .collect();
                let resp = serde_json::json!({"files": files});
                let _ = req.respond(tiny_http::Response::from_string(resp.to_string()).with_status_code(200));
                continue;
            }

            if path == "/drive/v3/files" && method == "POST" {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let name = v["name"].as_str().unwrap_or("").to_string();
                let parent = v["parents"][0].as_str().unwrap_or("root").to_string();
                let mime = v["mimeType"].as_str().unwrap_or("application/octet-stream").to_string();
                let mut g = st_c.lock().unwrap();
                let id = g.alloc_id("node");
                g.files.insert(id.clone(), MockFile { id: id.clone(), name: name.clone(), parent, mime: mime.clone(), bytes: vec![] });
                let resp = serde_json::json!({"id": id, "name": name, "mimeType": mime});
                let _ = req.respond(tiny_http::Response::from_string(resp.to_string()).with_status_code(200));
                continue;
            }

            if path == "/upload/drive/v3/files" && method == "POST" {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let name = v["name"].as_str().unwrap_or("").to_string();
                let parent = v["parents"][0].as_str().unwrap_or("root").to_string();
                let mut g = st_c.lock().unwrap();
                let sid = g.alloc_id("sess");
                g.sessions.insert(sid.clone(), (name, parent, vec![]));
                let loc = format!("{base_c}/upload/session/{sid}");
                let hdr = tiny_http::Header::from_bytes("Location", loc).unwrap();
                let _ = req.respond(tiny_http::Response::from_string("").with_status_code(200).with_header(hdr));
                continue;
            }

            if let Some(sid) = path.strip_prefix("/upload/session/") {
                if method == "PUT" {
                    let cr = req.headers().iter().find(|h| h.field.equiv("Content-Range")).map(|h| h.value.as_str().to_string()).unwrap_or_default();
                    let mut g = st_c.lock().unwrap();
                    let Some((name, parent, buf)) = g.sessions.get_mut(sid) else {
                        let _ = req.respond(tiny_http::Response::from_string("gone").with_status_code(404));
                        continue;
                    };
                    if cr.starts_with("bytes */") {
                        let rng = if buf.is_empty() { String::new() } else { format!("bytes=0-{}", buf.len() - 1) };
                        let mut resp = tiny_http::Response::from_string("").with_status_code(308);
                        if !rng.is_empty() {
                            resp = resp.with_header(tiny_http::Header::from_bytes("Range", rng).unwrap());
                        }
                        let _ = req.respond(resp);
                        continue;
                    }
                    let (name, parent) = (name.clone(), parent.clone());
                    let total: usize = cr.rsplit_once('/').and_then(|(_, t)| t.parse().ok()).unwrap_or(body.len());
                    buf.extend_from_slice(&body);
                    if buf.len() < total {
                        let rng = format!("bytes=0-{}", buf.len() - 1);
                        let resp = tiny_http::Response::from_string("").with_status_code(308).with_header(tiny_http::Header::from_bytes("Range", rng).unwrap());
                        let _ = req.respond(resp);
                    } else {
                        let final_bytes = std::mem::take(buf);
                        g.sessions.remove(sid);
                        let id = g.alloc_id("file");
                        let md5 = md5_hex(&final_bytes);
                        let sz = final_bytes.len();
                        g.files.insert(
                            id.clone(),
                            MockFile { id: id.clone(), name: name.clone(), parent, mime: "application/octet-stream".into(), bytes: final_bytes },
                        );
                        let resp = serde_json::json!({"id": id, "name": name, "size": sz.to_string(), "md5Checksum": md5});
                        let _ = req.respond(tiny_http::Response::from_string(resp.to_string()).with_status_code(200));
                    }
                    continue;
                }
            }

            if let Some(fid) = path.strip_prefix("/drive/v3/files/") {
                if method == "GET" && !query.contains("alt=media") {
                    let g = st_c.lock().unwrap();
                    let Some(f) = g.files.get(fid) else {
                        let _ = req.respond(tiny_http::Response::from_string("not found").with_status_code(404));
                        continue;
                    };
                    let resp = serde_json::json!({"id": f.id, "size": f.bytes.len().to_string(), "md5Checksum": md5_hex(&f.bytes), "trashed": false});
                    let _ = req.respond(tiny_http::Response::from_string(resp.to_string()).with_status_code(200));
                    continue;
                }
                if method == "GET" && query.contains("alt=media") {
                    let g = st_c.lock().unwrap();
                    let Some(f) = g.files.get(fid) else {
                        let _ = req.respond(tiny_http::Response::from_string("not found").with_status_code(404));
                        continue;
                    };
                    let range_hdr = req.headers().iter().find(|h| h.field.equiv("Range")).map(|h| h.value.as_str().to_string());
                    let slice = if let Some(rh) = range_hdr {
                        let r = rh.trim_start_matches("bytes=");
                        let (s, e) = r.split_once('-').unwrap();
                        let s: usize = s.parse().unwrap();
                        let e: usize = e.parse().unwrap();
                        f.bytes[s..=e.min(f.bytes.len().saturating_sub(1))].to_vec()
                    } else {
                        f.bytes.clone()
                    };
                    let _ = req.respond(tiny_http::Response::from_data(slice).with_status_code(200));
                    continue;
                }
                if method == "PATCH" {
                    let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                    let mut g = st_c.lock().unwrap();
                    let Some(f) = g.files.get_mut(fid) else {
                        let _ = req.respond(tiny_http::Response::from_string("not found").with_status_code(404));
                        continue;
                    };
                    if let Some(new_name) = v["name"].as_str() {
                        f.name = new_name.to_string();
                    }
                    if let Some(add_p) = query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == "addParents").map(|(_, v)| pct_dec(v)) {
                        f.parent = add_p;
                    }
                    let resp = serde_json::json!({"id": f.id, "size": f.bytes.len().to_string(), "md5Checksum": md5_hex(&f.bytes)});
                    let _ = req.respond(tiny_http::Response::from_string(resp.to_string()).with_status_code(200));
                    continue;
                }
                if method == "DELETE" {
                    let mut g = st_c.lock().unwrap();
                    g.files.remove(fid);
                    let _ = req.respond(tiny_http::Response::from_string("").with_status_code(204));
                    continue;
                }
            }

            let _ = req.respond(tiny_http::Response::from_string("unhandled").with_status_code(404));
        }
    });
    (base, st, stop, h)
}

fn pct_dec(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&String::from_utf8_lossy(&bytes[i + 1..i + 3]), 16) {
                out.push(v);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn make_backend(tmp: &TempDir, base: &str) -> GDriveBackend {
    let auth_path = tmp.path().join("gdrive_auth.json");
    let auth = GDriveAuth {
        client_id: "cid".into(),
        client_secret: "csec".into(),
        access_token: "tok_initial".into(),
        refresh_token: "rtok".into(),
        expiry: Some(tierstore::util::now() + 3600),
        token_url: format!("{base}/token"),
    };
    auth.save(&auth_path).unwrap();
    let opts = GDriveOptions {
        folder: "tierstore-test".into(),
        auth_path,
        db_path: Some(tmp.path().join("state.db")),
        lock_dir: tmp.path().join("locks"),
        api_base: format!("{base}/drive/v3"),
        upload_base: format!("{base}/upload/drive/v3"),
        token_url: format!("{base}/token"),
    };
    GDriveBackend::new(opts).unwrap()
}

#[test]
fn gdrive_native_full_flow_and_resilience() {
    let tmp = TempDir::new().unwrap();
    let (base, st, stop, handle) = start_mock();
    let b = make_backend(&tmp, &base);

    // 1. Check & capacity
    b.check().unwrap();
    let cap = b.capacity().unwrap();
    assert_eq!(cap.total, Some(5_000_000_000_000));
    assert_eq!(cap.free, Some(4_000_000_000_000));

    // 2. Resumable upload (>8 MiB triggers 308 intermediate chunk) + server-side PATCH rename + Range download
    let src = tmp.path().join("big.bin");
    let payload: Vec<u8> = (0..(9 * 1024 * 1024)).map(|i| ((i * 31 + 7) % 251) as u8).collect();
    std::fs::write(&src, &payload).unwrap();
    let cancel = AtomicBool::new(false);
    let ctl = backend::noop_ctl(&cancel);
    let uri_seen = AtomicUsize::new(0);
    let stat = b
        .put_file_resumable(
            &src,
            "staging/big1",
            None,
            &|u| {
                if u.is_some() {
                    uri_seen.fetch_add(1, Ordering::Relaxed);
                }
            },
            &ctl,
        )
        .unwrap();
    assert_eq!(uri_seen.load(Ordering::Relaxed), 1);
    assert_eq!(stat.size, payload.len() as u64);
    assert_eq!(stat.md5.as_deref(), Some(md5_hex(&payload).as_str()));

    b.rename("staging/big1", "objects/ab/bigobj").unwrap();
    let mut range_buf = Vec::new();
    let (_rb3, rn) = b.get_range("objects/ab/bigobj", 100, 500, &mut range_buf, &ctl).unwrap();
    assert_eq!(rn, 500);
    assert_eq!(range_buf, payload[100..600]);

    // 3. Delete guard refuses non-staging objects
    assert!(b.delete("objects/ab/bigobj").is_err());

    // 4. Node cache avoids redundant folder-walk list calls on repeated stat
    let lists_before = st.lock().unwrap().list_calls;
    let s1 = b.stat("objects/ab/bigobj").unwrap().unwrap();
    assert_eq!(s1.size, payload.len() as u64);
    let lists_after = st.lock().unwrap().list_calls;
    assert_eq!(lists_after, lists_before, "cached node should avoid extra Drive list call");

    // 5. 401 triggers silent token refresh and persists 0600 file
    st.lock().unwrap().force_401_once = true;
    let _ = b.capacity().unwrap();
    assert_eq!(st.lock().unwrap().token_refreshes, 1);
    let mode = std::fs::metadata(tmp.path().join("gdrive_auth.json")).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // 6. 429 retries transparently
    st.lock().unwrap().force_429_once = true;
    let _ = b.capacity().unwrap();

    // 7. 403 quota maps to ErrKind::Quota
    st.lock().unwrap().force_403_quota = true;
    let err = b.stat("objects/zz/nonexistent").unwrap_err();
    assert_eq!(backend::kind_of(&err), Some(ErrKind::Quota));

    // 8. staging/ delete succeeds
    b.put_bytes("staging/temp1", b"hello").unwrap();
    b.delete("staging/temp1").unwrap();
    assert!(b.stat("staging/temp1").unwrap().is_none());

    // 9. rclone.conf import produces 0600 auth file without leaking tokens
    let rconf = tmp.path().join("rclone.conf");
    std::fs::write(
        &rconf,
        "[my-drive]\ntype = drive\nclient_id = test-cid\nclient_secret = test-csec\ntoken = {\"access_token\":\"a\",\"refresh_token\":\"r\",\"expiry\":\"2030-01-01T00:00:00Z\"}\n",
    )
    .unwrap();
    let out_auth = tmp.path().join("imported_auth.json");
    let imported = GDriveAuth::import_from_rclone_conf(&rconf, "my-drive", &out_auth).unwrap();
    assert_eq!(imported.client_id, "test-cid");
    assert_eq!(imported.refresh_token, "r");
    let imode = std::fs::metadata(&out_auth).unwrap().permissions().mode() & 0o777;
    assert_eq!(imode, 0o600);

    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
}

/// Optional live Google Drive API v3 benchmark (run with `cargo test --test gdrive_native -- --ignored --nocapture`).
/// Imports `[tierstore-gdrive]` from `~/.config/rclone/rclone.conf` into a throwaway temp dir and
/// uploads/verifies/evicts/restores synthetic files inside `tierstore-test-v2-bench`.
#[test]
#[ignore]
fn live_gdrive_v2_benchmark() {
    use std::time::Instant;
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from).expect("HOME");
    let rconf = home.join(".config/rclone/rclone.conf");
    if !rconf.is_file() {
        eprintln!("skip: no rclone.conf found");
        return;
    }
    let tmp = TempDir::new().unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    let data = base.join("data");
    let root = base.join("root");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let auth_path = data.join("gdrive_auth.json");
    let t_auth = Instant::now();
    GDriveAuth::import_from_rclone_conf(&rconf, "tierstore-gdrive", &auth_path).unwrap();
    eprintln!("auth_import_ms={:.1}", t_auth.elapsed().as_secs_f64() * 1000.0);

    let mut e = tierstore::Engine::open_at(&data, "test").unwrap();
    let mut cfg = e.cfg.clone();
    cfg.backend = tierstore::config::BackendConfig {
        kind: "gdrive".into(),
        gdrive_folder: Some("tierstore-test-v2-bench".into()),
        gdrive_auth_path: Some(auth_path.to_string_lossy().into()),
        ..Default::default()
    };
    cfg.archive.bundle_small_files = false;
    cfg.archive.min_size_bytes = 1024;
    cfg.archive.quarantine_hours = 0;
    cfg.archive.compress_zstd = true;
    cfg.budgets.cloud_min_free_bytes = 0;
    cfg.budgets.min_free_bytes = 0;
    e.set_config(cfg).unwrap();
    e.add_root(&root, false).unwrap();

    let b = e.backend().unwrap();
    let t_chk = Instant::now();
    b.check().unwrap();
    eprintln!("drive_check_ms={:.1}", t_chk.elapsed().as_secs_f64() * 1000.0);
    let t_cap = Instant::now();
    let cap = tierstore::status::refresh_cloud_status(&e);
    eprintln!("drive_capacity_ms={:.1} free={:?}", t_cap.elapsed().as_secs_f64() * 1000.0, cap["free"]);

    let mut status_ms = Vec::new();
    for _ in 0..3 {
        let t0 = Instant::now();
        let _ = tierstore::status::status_json(&e).unwrap();
        status_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    eprintln!("status_latency_ms={status_ms:?}");

    // 2 MiB compressible JSONL + 1 MiB incompressible binary
    let line = "{\"ts\":1735570000,\"level\":\"INFO\",\"msg\":\"tierstore v2 native drive zstd benchmark record\"}\n";
    let comp_p = root.join("bench_logs.jsonl");
    let comp_data = line.repeat((2 * 1024 * 1024) / line.len());
    std::fs::write(&comp_p, comp_data.as_bytes()).unwrap();
    let rand_p = root.join("bench_rand.bin");
    let mut rand_data = vec![0u8; 1024 * 1024];
    getrandom::getrandom(&mut rand_data).unwrap();
    std::fs::write(&rand_p, &rand_data).unwrap();

    let q1 = tierstore::archive::queue_archive(&e, &comp_p, false).unwrap();
    let q2 = tierstore::archive::queue_archive(&e, &rand_p, false).unwrap();
    let stop = AtomicBool::new(false);
    let t_up = Instant::now();
    tierstore::transfer::drain_parallel(&e, 2, &stop).unwrap();
    eprintln!("upload_both_ms={:.1} raw_total_bytes={}", t_up.elapsed().as_secs_f64() * 1000.0, comp_data.len() + rand_data.len());

    {
        let db = e.db();
        let mut st = db
            .prepare("SELECT a.name, o.size, o.compression, o.stored_size, o.verify_method FROM artifacts a JOIN objects o ON a.content_id=o.content_id ORDER BY a.name")
            .unwrap();
        for row in st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?)))
            .unwrap()
        {
            let (n, sz, c, ssz, m) = row.unwrap();
            eprintln!("obj name={n} raw={sz} compression={c} stored={ssz} verify={m}");
        }
    }

    tierstore::archive::evict(&e, &q1.artifact_id).unwrap();
    tierstore::archive::evict(&e, &q2.artifact_id).unwrap();
    assert!(!comp_p.exists() && !rand_p.exists());

    let ctl = backend::noop_ctl(&stop);
    let t_r1 = Instant::now();
    tierstore::restore::restore(&e, &q1.artifact_id, &tierstore::restore::Opts { dest: None, lease_minutes: 0, ctl: &ctl }).unwrap();
    eprintln!("restore_comp_ms={:.1}", t_r1.elapsed().as_secs_f64() * 1000.0);
    let t_r2 = Instant::now();
    tierstore::restore::restore(&e, &q2.artifact_id, &tierstore::restore::Opts { dest: None, lease_minutes: 0, ctl: &ctl }).unwrap();
    eprintln!("restore_rand_ms={:.1}", t_r2.elapsed().as_secs_f64() * 1000.0);

    assert_eq!(std::fs::read(&comp_p).unwrap(), comp_data.as_bytes());
    assert_eq!(std::fs::read(&rand_p).unwrap(), rand_data);
    eprintln!("live_gdrive_v2_benchmark=OK");
}
