//! Contract tests for the persistent `rclone rcd` backend, against the REAL rclone binary and a
//! local-type rclone remote in a temp dir (no network, no credentials). Unix-socket servers may
//! be blocked inside some sandboxes: run `cargo test --test rcd_contract` in a normal shell.

mod common;
use common::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use tierstore::backend::rcd::RcdBackend;
use tierstore::backend::{kind_of, noop_ctl, Backend, Ctl, ErrKind};
use tierstore::config::BackendConfig;

fn rclone() -> Option<String> {
    tierstore::backend::rclone::find_rclone(None)
}

struct R {
    _d: tempfile::TempDir,
    base: PathBuf,
    cloud: PathBuf,
    cfg: BackendConfig,
}

fn setup() -> Option<R> {
    let bin = rclone()?;
    let d = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(d.path()).unwrap();
    let cloud = base.join("cloud");
    std::fs::create_dir_all(&cloud).unwrap();
    let conf = base.join("rclone.conf");
    std::fs::write(&conf, "[t]\ntype = local\n").unwrap();
    let cfg = BackendConfig {
        kind: "rclone".into(),
        remote: Some(format!("t:{}", cloud.display())),
        rclone_bin: Some(bin),
        rclone_config: Some(conf.to_string_lossy().into()),
        rcd: true,
        ..Default::default()
    };
    Some(R { _d: d, base, cloud, cfg })
}

fn backend(r: &R, up_kbps: u64) -> RcdBackend {
    RcdBackend::new(&r.cfg, &r.base.join("run"), up_kbps, 0).unwrap()
}

fn src(r: &R, name: &str, bytes: &[u8]) -> PathBuf {
    let p = r.base.join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

fn b3(b: &[u8]) -> String {
    blake3::hash(b).to_hex().to_string()
}

fn md5hex(b: &[u8]) -> String {
    use md5::Digest;
    hex::encode(md5::Md5::digest(b))
}

macro_rules! need_rclone {
    () => {
        match setup() {
            Some(r) => r,
            None => {
                eprintln!("skipping: rclone not installed");
                return;
            }
        }
    };
}

#[test]
fn rcd_contract_full_api() {
    let r = need_rclone!();
    let b = backend(&r, 0);
    let cancel = AtomicBool::new(false);
    let ctl = noop_ctl(&cancel);
    let body = data(1, 300_000);
    let s = src(&r, "a.bin", &body);

    b.check().unwrap();
    assert!(b.stat("objects/aa/missing").unwrap().is_none(), "missing object is None");
    b.put_file(&s, "staging/t1", &ctl).unwrap();
    let st = b.stat("staging/t1").unwrap().unwrap();
    assert_eq!(st.size, body.len() as u64);
    assert_eq!(st.md5.as_deref(), Some(md5hex(&body).as_str()), "provider md5");
    assert!(b.caps().server_md5);

    b.rename("staging/t1", "objects/ab/obj").unwrap();
    assert!(b.stat("staging/t1").unwrap().is_none());
    let mut out = std::fs::File::create(r.base.join("got")).unwrap();
    let (h, n) = b.get_file("objects/ab/obj", &mut out, &ctl).unwrap();
    assert_eq!((h.as_str(), n), (b3(&body).as_str(), body.len() as u64));
    assert_eq!(std::fs::read(r.base.join("got")).unwrap(), body);
    assert_eq!(b.read_b3("objects/ab/obj", &ctl).unwrap(), (b3(&body), body.len() as u64));

    let mut mid = vec![];
    let (h, n) = b.get_range("objects/ab/obj", 12_345, 4_096, &mut mid, &ctl).unwrap();
    assert_eq!(n, 4_096);
    assert_eq!(mid, &body[12_345..12_345 + 4_096]);
    assert_eq!(h, b3(&mid));
    let mut tail = vec![];
    b.get_range("objects/ab/obj", body.len() as u64 - 10, 10, &mut tail, &ctl).unwrap();
    assert_eq!(tail, &body[body.len() - 10..]);

    b.put_bytes("manifests/x.json", b"{\"a\":1}").unwrap();
    assert_eq!(b.get_bytes("manifests/x.json").unwrap(), b"{\"a\":1}");
    let mut l = b.list("manifests").unwrap();
    l.sort();
    assert_eq!(l, vec!["manifests/x.json"]);
    assert!(b.list("nothing-here").unwrap().is_empty());

    assert!(b.delete("objects/ab/obj").is_err(), "only staging/ may be deleted");
    assert!(r.cloud.join("objects/ab/obj").exists());
    b.put_bytes("staging/zz", b"x").unwrap();
    b.delete("staging/zz").unwrap();
    b.delete("staging/zz").unwrap(); // not found = ok
    let e = b.get_bytes("staging/zz").unwrap_err();
    assert_eq!(kind_of(&e), Some(ErrKind::NotFound), "{e:#}");
    let e = b.read_b3("objects/no/such", &ctl).unwrap_err();
    assert_eq!(kind_of(&e), Some(ErrKind::NotFound), "{e:#}");
    let cap = b.capacity().unwrap();
    assert!(cap.total.unwrap_or(0) > 0);
    assert!(b.put_file(Path::new("relative/path"), "staging/r", &ctl).is_err());
    assert!(b.stat("../escape").is_err(), "invalid keys refused");
}

#[test]
fn rcd_parallel_uploads_share_one_server() {
    let r = need_rclone!();
    let b = backend(&r, 0);
    let files: Vec<(PathBuf, Vec<u8>)> = (0..8).map(|i| (src(&r, &format!("p{i}"), &data(100 + i, 50_000)), data(100 + i, 50_000))).collect();
    let pid0 = {
        let cancel = AtomicBool::new(false);
        b.check().unwrap();
        let _ = cancel;
        b.child_pid().unwrap()
    };
    std::thread::scope(|s| {
        for (i, (p, _)) in files.iter().enumerate() {
            let b = &b;
            s.spawn(move || {
                let cancel = AtomicBool::new(false);
                b.put_file(p, &format!("staging/par{i}"), &noop_ctl(&cancel)).unwrap();
            });
        }
    });
    for (i, (_, body)) in files.iter().enumerate() {
        assert_eq!(std::fs::read(r.cloud.join(format!("staging/par{i}"))).unwrap(), *body);
    }
    assert_eq!(b.child_pid().unwrap(), pid0, "one server for all calls");
}

#[test]
fn rcd_cancel_mid_upload() {
    let mut r = need_rclone!();
    // local → local copies are server-side in rclone (no bandwidth accounting), so upload through
    // a crypt remote layered on the temp dir: a real streamed transfer that the limit throttles.
    let pw = std::process::Command::new(r.cfg.rclone_bin.as_ref().unwrap()).args(["obscure", "test-only-password"]).output().unwrap();
    let pw = String::from_utf8(pw.stdout).unwrap();
    let conf = r.cfg.rclone_config.clone().unwrap();
    std::fs::write(&conf, format!("[t]\ntype = local\n\n[c]\ntype = crypt\nremote = t:{}\npassword = {}\n", r.cloud.display(), pw.trim())).unwrap();
    r.cfg.remote = Some("c:enc".into());
    // Both directions limited: for a local-disk destination rclone may account the bytes as Rx.
    let b = RcdBackend::new(&r.cfg, &r.base.join("run"), 64, 64).unwrap(); // a 2 MiB upload takes ~30 s
    let s = src(&r, "slow.bin", &data(2, 2 << 20));
    let cancel = AtomicBool::new(false);
    let seen = std::sync::atomic::AtomicU64::new(0);
    let prog = |n: u64| seen.store(n, std::sync::atomic::Ordering::Relaxed);
    let ctl = Ctl { progress: &prog, cancel: &cancel, bwlimit_bps: 0 };
    let t0 = Instant::now();
    std::thread::scope(|sc| {
        sc.spawn(|| {
            std::thread::sleep(Duration::from_millis(1500));
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let e = b.put_file(&s, "staging/slow", &ctl).unwrap_err();
        assert_eq!(kind_of(&e), Some(ErrKind::Cancelled), "{e:#}");
    });
    assert!(t0.elapsed() < Duration::from_secs(10), "cancel took {:?}", t0.elapsed());
    let cancel2 = AtomicBool::new(false);
    assert!(b.stat("staging/slow").unwrap().is_none(), "no object at the key after cancel");
    let _ = cancel2;
}

#[test]
fn rcd_restarts_after_child_crash_and_cleans_up_on_drop() {
    let r = need_rclone!();
    let b = backend(&r, 0);
    b.check().unwrap();
    let pid = b.child_pid().unwrap();
    let run = b.run_dir().to_path_buf();
    let tag = b.tag().to_string();
    let mine = move || std::fs::read_dir(&run).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains(&tag)).count();
    assert_eq!(mine(), 2, "socket + pidfile");
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    std::thread::sleep(Duration::from_millis(200));
    let s = src(&r, "after.bin", b"after crash");
    let cancel = AtomicBool::new(false);
    b.put_file(&s, "staging/after", &noop_ctl(&cancel)).unwrap();
    let pid2 = b.child_pid().unwrap();
    assert_ne!(pid, pid2, "a new server was started");
    drop(b);
    assert_eq!(mine(), 0, "socket and pidfile removed on drop");
    assert!(!tierstore::fsutil::pid_alive(pid2 as i64), "child killed on drop");
}

#[test]
fn rcd_kills_orphans_of_dead_owners() {
    let r = need_rclone!();
    let b = backend(&r, 0); // not started yet: the orphan sweep runs at first start
    let run = b.run_dir().to_path_buf();
    std::fs::create_dir_all(&run).unwrap();
    // An rcd whose owner died: spawn one ourselves and write a pidfile naming a dead owner pid.
    let sock = run.join("rcd-999999-0.sock");
    #[allow(clippy::zombie_processes)] // waited on below via try_wait
    let mut orphan = std::process::Command::new(r.cfg.rclone_bin.as_ref().unwrap())
        .args(["--config", r.cfg.rclone_config.as_ref().unwrap(), "rcd", "--rc-no-auth", "--rc-addr"])
        .arg(format!("unix://{}", sock.display()))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    let dead_owner = 999_999; // far above macOS's pid range
    std::fs::write(run.join("rcd-999999-0.pid"), format!("{dead_owner} {} {}\n", orphan.id(), sock.display())).unwrap();
    // An unrelated live process recorded under a dead owner must NOT be killed.
    let mut bystander = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
    std::fs::write(run.join("rcd-999998-0.pid"), format!("{dead_owner} {} {}\n", bystander.id(), run.join("rcd-999998-0.sock").display())).unwrap();

    b.check().unwrap(); // first start runs the orphan sweep
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut gone = false;
    while Instant::now() < deadline {
        if orphan.try_wait().unwrap().is_some() {
            gone = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(gone, "orphaned rcd was not stopped");
    assert!(bystander.try_wait().unwrap().is_none(), "unrelated process was killed");
    let _ = bystander.kill();
    let _ = bystander.wait();
    assert!(!run.join("rcd-999999-0.pid").exists());
}

#[test]
fn rcd_engine_roundtrip_archive_evict_restore() {
    // The whole state machine through the rcd backend (provider MD5 verification path).
    let Some(r) = setup() else { return };
    let cfg = r.cfg.clone();
    let t = T::with(move |c| c.backend = cfg.clone());
    let p = t.write("models/m.bin", &data(7, 400_000), 90);
    let e = t.engine();
    assert!(e.backend().unwrap().describe().starts_with("rclone:t:"));
    let o = tierstore::archive::queue_archive(&e, &p, true).unwrap();
    drain(&e);
    assert_eq!(state(&e, &o.artifact_id), "evicted");
    let method: String = e.db().query_row("SELECT verify_method FROM objects", [], |x| x.get(0)).unwrap();
    assert_eq!(method, "provider_md5");
    assert!(!p.exists());
    let rr = restore(&e, &o.artifact_id, None).unwrap();
    assert_eq!(rr.method, "download");
    assert_eq!(std::fs::read(&p).unwrap(), data(7, 400_000));
    let staging: Vec<_> = std::fs::read_dir(r.cloud.join("staging")).map(|d| d.flatten().collect()).unwrap_or_default();
    assert!(staging.is_empty(), "staging left behind");
}

#[test]
fn rcd_engine_bundle_members_restore_by_range() {
    // Small files packed into one bundle through the rc server; each member restored alone with
    // an HTTP range read and verified (provider MD5 for the bundle, BLAKE3 for the member).
    let Some(r) = setup() else { return };
    let cfg = r.cfg.clone();
    let t = T::with(move |c| {
        c.backend = cfg.clone();
        c.archive.bundle_small_files = true;
        c.archive.bundle_max_file_bytes = 64 * 1024;
    });
    let files: Vec<(PathBuf, Vec<u8>)> =
        (0..6).map(|i| (t.write(&format!("n/{i}.txt"), &data(30 + i, 5_000 + 3_000 * i as usize), 90), data(30 + i, 5_000 + 3_000 * i as usize))).collect();
    let e = t.engine();
    let ids: Vec<String> = files.iter().map(|(p, _)| tierstore::archive::queue_archive(&e, p, true).unwrap().artifact_id).collect();
    assert_eq!(drain(&e), 6);
    let n_obj: i64 = e.db().query_row("SELECT COUNT(*) FROM objects", [], |x| x.get(0)).unwrap();
    assert_eq!(n_obj, 1, "one bundle object");
    for id in &ids {
        assert_eq!(state(&e, id), "evicted");
    }
    for (i, id) in ids.iter().enumerate().rev() {
        restore(&e, id, None).unwrap();
        assert_eq!(std::fs::read(&files[i].0).unwrap(), files[i].1);
        assert_eq!(tierstore::archive::verify_artifact(&e, id).unwrap(), "readback_blake3_range");
    }
}
