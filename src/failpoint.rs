//! Crash injection for the crash-matrix tests.
//!
//! A failpoint sits after every durable step (database update, local rename/unlink, remote
//! write) of archive, evict, purge, restore and clean. When armed it ends the process on the
//! spot (`_exit`: no destructors, no cleanup, no error handling), which is what a power cut or
//! `kill -9` does to tierstore. The test then runs recovery in a fresh process and checks the
//! invariant: *if local bytes are gone, a verified remote copy exists and the registry can
//! restore it*.
//!
//! Armed only when `TIERSTORE_ALLOW_FAULTS=1` and `TIERSTORE_FAILPOINTS=<name>` names a point
//! (`<name>=error` returns an error instead of exiting). `TIERSTORE_FAILPOINT_TRACE=<file>`
//! appends every point reached to that file, so the tests can prove each point is exercised.
//! Without those variables every call is a cheap no-op.

use anyhow::Result;
use std::io::Write;
use std::sync::OnceLock;

/// Every failpoint, in the order an operation reaches them. The crash-matrix test fails if a
/// point in this list is never reached by any scenario, or if code reaches a point not listed.
pub const ALL: &[&str] = &[
    // upload (archive) — src/archive.rs process_upload, src/transfer.rs run_one
    "upload.after_state_uploading",
    "upload.after_staging_put",
    "upload.after_promote",
    "upload.after_record_object",
    "upload.after_remote_verified",
    "upload.after_manifest_put",
    "upload.after_archived",
    "transfer.after_done",
    // evict — src/archive.rs evict
    "evict.after_state_evicting",
    "evict.after_rename",
    "evict.after_state_quarantined",
    // purge — src/archive.rs purge_artifact
    "purge.before_unlink",
    "purge.after_unlink",
    "purge.after_state_evicted",
    // restore — src/restore.rs
    "restore.after_rows",
    "restore.after_download",
    "restore.after_rename",
    "restore.after_mark_restored",
    "restore.quarantine.after_rename",
    "restore.local_copy.after_rename",
    // regenerable-directory cleanup — src/archive.rs clean_dir / undo_clean
    "clean.after_insert",
    "clean.after_rename",
    "clean.undo.after_rename",
    "bundle.after_rows",
    "bundle.after_staging_put",
    "bundle.after_promote",
    "bundle.after_record_object",
    "bundle.after_manifest_put",
    "bundle.after_archived",
];

/// Exit status of a process that crashed at an armed failpoint.
pub const CRASH_EXIT: i32 = 86;

struct Armed {
    name: Option<String>,
    error: bool,
    trace: Option<std::path::PathBuf>,
}

fn armed() -> &'static Armed {
    static A: OnceLock<Armed> = OnceLock::new();
    A.get_or_init(|| {
        if std::env::var("TIERSTORE_ALLOW_FAULTS").as_deref() != Ok("1") {
            return Armed { name: None, error: false, trace: None };
        }
        let spec = std::env::var("TIERSTORE_FAILPOINTS").unwrap_or_default();
        let (name, error) = match spec.split_once('=') {
            Some((n, mode)) => (n.trim().to_string(), mode.trim() == "error"),
            None => (spec.trim().to_string(), false),
        };
        Armed { name: (!name.is_empty()).then_some(name), error, trace: std::env::var_os("TIERSTORE_FAILPOINT_TRACE").map(std::path::PathBuf::from) }
    })
}

/// Mark a durable step. Aborts the process (or returns an error) when this point is armed.
#[inline]
pub fn hit(name: &'static str) -> Result<()> {
    let a = armed();
    if a.name.is_none() && a.trace.is_none() {
        return Ok(());
    }
    debug_assert!(ALL.contains(&name), "failpoint {name} missing from failpoint::ALL");
    if let Some(t) = &a.trace {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(t) {
            // One write per line: O_APPEND keeps a single small write whole even when parallel
            // transfer threads trace at the same time (writeln! may split name and newline).
            let _ = f.write_all(format!("{name}\n").as_bytes());
        }
    }
    if a.name.as_deref() == Some(name) {
        if a.error {
            anyhow::bail!("failpoint {name} (injected error)");
        }
        // `_exit`: no destructors, no atexit, no buffered-output flush, no error handling —
        // the same as `kill -9` for everything tierstore relies on (SQLite commits are already
        // durable with synchronous=FULL). Unlike `abort`, it does not trigger a crash report.
        unsafe { libc::_exit(CRASH_EXIT) }
    }
    Ok(())
}
