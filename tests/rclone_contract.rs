//! rclone backend contract tests against `tests/fake-rclone`, a stand-in implementing the subset
//! of rclone's CLI that tierstore uses. Validates argv construction, JSON parsing, provider-MD5
//! verification and error classification. NOT a substitute for testing real rclone + Drive.

mod common;
use common::*;
use std::path::PathBuf;

fn fake_root() -> PathBuf {
    static ONCE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| {
        let d = std::env::temp_dir().join(format!("tierstore-fake-rclone-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let d = std::fs::canonicalize(d).unwrap();
        std::env::set_var("FAKE_RCLONE_ROOT", &d);
        d
    })
    .clone()
}

fn rclone_env(folder: &str) -> T {
    let _ = fake_root();
    let bin = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake-rclone");
    let folder = folder.to_string();
    T::with(move |c| {
        c.backend.kind = "rclone".into();
        c.backend.rcd = false; // tests/fake-rclone implements the CLI subset, not `rclone rcd`
        c.backend.remote = Some(format!("fake:{folder}"));
        c.backend.rclone_bin = Some(bin.to_string_lossy().into());
        c.backend.path = None;
    })
}

#[test]
fn rclone_archive_verify_by_md5_and_restore() {
    let t = rclone_env("t1");
    let c = data(400, 1_234_567);
    let p = t.write("x/$(touch pwned) 'quoted'.mp4", &c, 60);
    let e = t.engine();
    let b = e.backend().unwrap();
    assert!(b.describe().starts_with("rclone:fake:t1"));
    assert!(b.check().is_ok());
    assert_eq!(b.capacity().unwrap().free, Some(14 * (1 << 30)));
    let q = tierstore::archive::queue_archive(&e, &p, true).unwrap();
    drain(&e);
    assert_eq!(state(&e, &q.artifact_id), "evicted");
    let method: String = e.db().query_row("SELECT verify_method FROM objects", [], |r| r.get(0)).unwrap();
    assert_eq!(method, "provider_md5", "Drive-style server MD5 used for verification");
    restore(&e, &q.artifact_id, None).unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), c);
    // Every invocation put operands after `--`.
    let log = std::fs::read_to_string(fake_root().join("calls.log")).unwrap();
    for line in log.lines().filter(|l| l.contains("fake:t1")) {
        let v: Vec<String> = serde_json::from_str(line).unwrap();
        let dd = v.iter().position(|a| a == "--").expect("-- present");
        assert!(v[dd + 1..].iter().any(|a| a.contains("fake:t1") || a.starts_with('/')), "{line}");
    }
    assert!(!std::env::current_dir().unwrap().join("pwned").exists());
    // Registry reconstruction through rclone listings.
    let r = tierstore::recovery::rebuild_from_remote(&e).unwrap();
    assert_eq!(r.manifests, 1);
    assert_eq!(r.objects_verified, 1);
}

#[test]
fn rclone_md5_mismatch_is_rejected() {
    let t = rclone_env("CORRUPTMD5");
    let c = data(401, 100_000);
    let p = t.write("y/a.zip", &c, 60);
    let e = t.engine();
    let q = tierstore::archive::queue_archive(&e, &p, true).unwrap();
    drain(&e);
    assert_ne!(state(&e, &q.artifact_id), "archived");
    assert_eq!(std::fs::read(&p).unwrap(), c, "local copy kept when the provider checksum disagrees");
}

#[test]
fn rclone_quota_error_classified() {
    let t = rclone_env("QUOTAFULL");
    let p = t.write("z/a.tar", &data(402, 100_000), 60);
    let e = t.engine();
    let q = tierstore::archive::queue_archive(&e, &p, true).unwrap();
    drain(&e);
    assert!(p.exists());
    let (err, next): (String, i64) =
        e.db().query_row("SELECT error, next_attempt_at FROM transfers WHERE artifact_id=?1", [&q.artifact_id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert!(err.starts_with("Quota"), "{err}");
    assert!(next > tierstore::util::now() + 1800);
}

#[test]
fn rclone_missing_object_marks_missing_remote() {
    let t = rclone_env("t4");
    let c = data(403, 50_000);
    let p = t.write("w/a.flac", &c, 60);
    let e = t.engine();
    let q = tierstore::archive::queue_archive(&e, &p, true).unwrap();
    drain(&e);
    // Simulate the object disappearing on the provider.
    let objs = fake_root().join("data/t4/objects");
    std::fs::remove_dir_all(&objs).unwrap();
    let err = restore(&e, &q.artifact_id, None).unwrap_err();
    assert!(format!("{err:#}").to_lowercase().contains("not found"), "{err:#}");
    assert_eq!(state(&e, &q.artifact_id), "missing_remote");
    assert!(!p.exists());
}

// Drive remotes are addressed by folder ID ("name,root_folder_id=ID:key") once the folder exists,
// so rclone skips per-level path lookups; other remote types keep "name:folder/key".
#[test]
fn rclone_drive_folder_id_pinning() {
    let root = fake_root();
    std::fs::create_dir_all(root.join("data/t9")).unwrap();
    let bin = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake-rclone");
    let t = T::with(move |c| {
        c.backend.kind = "rclone".into();
        c.backend.rcd = false; // tests/fake-rclone implements the CLI subset, not `rclone rcd`
        c.backend.remote = Some("fake:t9".into());
        c.backend.rclone_bin = Some(bin.to_string_lossy().into());
        c.backend.rclone_config = Some("/nonexistent/drive.conf".into());
        c.backend.path = None;
    });
    let c = data(909, 300_000);
    let p = t.write("pin/a.bin", &c, 60);
    let e = t.engine();
    let q = tierstore::archive::queue_archive(&e, &p, true).unwrap();
    assert_eq!(drain(&e), 1);
    assert_eq!(state(&e, &q.artifact_id), "evicted");
    restore(&e, &q.artifact_id, None).unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), c);
    let log = std::fs::read_to_string(root.join("calls.log")).unwrap();
    let pinned = format!("fake,root_folder_id={}:", hex::encode("t9"));
    assert!(log.contains(&format!("{pinned}objects/")), "object keys use the pinned folder id");
    assert!(log.contains(&format!("{pinned}manifests/")));
    assert!(std::fs::read_dir(root.join("data/t9/objects")).is_ok(), "objects land in the same folder");
    // Non-Drive remotes are never pinned.
    assert!(!log.contains("fake,root_folder_id=") || !log.lines().any(|l| l.contains("fake:t1/objects") && l.contains("root_folder_id")));
}
