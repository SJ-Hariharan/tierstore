//! launchd user agent (macOS): install, restart after update, status with stale-build detection.
//!
//! The agent always runs a *stable* executable path (normally `~/.local/bin/tier`, written by
//! `scripts/install.sh`), never a `target/` build directory, so an update is: replace the binary,
//! then `tier service restart` (the installer does both).

use crate::engine::Engine;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const LABEL: &str = "dev.tierstore.daemon";

pub fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(std::env::var("HOME").context("HOME is not set")?))
}

pub fn plist_path(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

/// Where `scripts/install.sh` puts the binary.
pub fn stable_install_path(home: &Path) -> PathBuf {
    home.join(".local/bin/tier")
}

/// True when `p` lives in a cargo build directory (would go stale or vanish on `cargo clean`).
pub fn is_build_dir(p: &Path) -> bool {
    p.components().any(|c| c.as_os_str() == "target")
}

/// Executable the service should run: an explicit choice, else the stable install, else this
/// binary if it is not a build-directory binary.
pub fn choose_program(home: &Path, explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return std::fs::canonicalize(p).with_context(|| format!("executable {}", p.display()));
    }
    let stable = stable_install_path(home);
    if stable.is_file() {
        return Ok(stable);
    }
    let me = std::env::current_exe()?;
    if is_build_dir(&me) {
        bail!("this `tier` is a build-directory binary ({}); install a stable copy first with scripts/install.sh, or pass --exe", me.display());
    }
    Ok(me)
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

pub fn render_plist(program: &Path, log: &Path, tierstore_home: Option<&str>) -> String {
    let env = tierstore_home
        .map(|h| format!("<key>EnvironmentVariables</key><dict><key>TIERSTORE_HOME</key><string>{}</string></dict>\n", xml(h)))
        .unwrap_or_default();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{LABEL}</string>
<key>ProgramArguments</key><array><string>{}</string><string>daemon</string></array>
{env}<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
<key>ProcessType</key><string>Background</string>
<key>LowPriorityIO</key><true/>
<key>Nice</key><integer>10</integer>
<key>StandardErrorPath</key><string>{}</string>
<key>StandardOutPath</key><string>{}</string>
</dict></plist>
"#,
        xml(&program.to_string_lossy()),
        xml(&log.to_string_lossy()),
        xml(&log.to_string_lossy())
    )
}

/// The executable an installed plist points at (first ProgramArguments string).
pub fn plist_program(plist: &str) -> Option<String> {
    let after = plist.split("<key>ProgramArguments</key>").nth(1)?;
    let s = after.split("<string>").nth(1)?.split("</string>").next()?;
    Some(s.replace("&quot;", "\"").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&"))
}

fn launchctl(args: &[&str]) -> std::io::Result<std::process::Output> {
    Command::new("/bin/launchctl").args(args).output()
}

fn domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

pub fn loaded() -> bool {
    launchctl(&["print", &format!("{}/{LABEL}", domain())]).map(|o| o.status.success()).unwrap_or(false)
}

/// Version string printed by another `tier` binary, if it runs.
pub fn binary_version(p: &Path) -> Option<String> {
    let o = Command::new(p).arg("--version").output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().trim_start_matches("tier ").to_string())
}

pub fn status(e: &Engine) -> Result<Value> {
    let home = home()?;
    let plist = plist_path(&home);
    let body = std::fs::read_to_string(&plist).ok();
    let program = body.as_deref().and_then(plist_program);
    let program_version = program.as_deref().map(Path::new).filter(|p| p.is_file()).and_then(binary_version);
    let daemon = crate::status::daemon_info(e);
    let mut problems: Vec<String> = vec![];
    if let Some(p) = &program {
        let pp = Path::new(p);
        if !pp.is_file() {
            problems.push(format!("the service points at {p}, which no longer exists; run `tier service install`"));
        } else if is_build_dir(pp) {
            problems.push(format!("the service runs a build-directory binary ({p}); install with scripts/install.sh, then `tier service install`"));
        }
        if program_version.as_deref().is_some_and(|v| v != crate::VERSION) {
            problems.push(format!("the service binary is {} but this tier is {}", program_version.clone().unwrap_or_default(), crate::VERSION));
        }
    }
    if daemon["stale_build"].as_bool() == Some(true) {
        problems.push(format!("the running daemon is an older build ({}); run `tier service restart`", daemon["version"].as_str().unwrap_or("?")));
    }
    Ok(json!({
        "installed": body.is_some(),
        "plist": plist,
        "program": program,
        "program_version": program_version,
        "loaded": body.is_some() && loaded(),
        "daemon": daemon,
        "this_version": crate::VERSION,
        "problems": problems,
    }))
}

/// Write the plist for `program` and (re)load it. Replaces an older definition in place.
pub fn install(e: &Engine, program: &Path) -> Result<String> {
    let home = home()?;
    let plist = plist_path(&home);
    let log = e.data_dir.join("daemon.log");
    let th = std::env::var("TIERSTORE_HOME").ok();
    std::fs::create_dir_all(plist.parent().context("plist dir")?)?;
    crate::fsutil::write_atomic(&plist, render_plist(program, &log, th.as_deref()).as_bytes(), 0o644)?;
    let target = format!("{}/{LABEL}", domain());
    let _ = launchctl(&["bootout", &target]);
    // `bootout` returns before launchd has finished unloading the job; bootstrapping too early
    // fails with "5: Input/output error". Wait for the job to disappear, then retry briefly.
    let t0 = std::time::Instant::now();
    while t0.elapsed() < std::time::Duration::from_secs(10) && launchctl(&["print", &target]).map(|o| o.status.success()).unwrap_or(false) {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let mut o = launchctl(&["bootstrap", &domain(), &plist.to_string_lossy()])?;
    for _ in 0..5 {
        if o.status.success() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        o = launchctl(&["bootstrap", &domain(), &plist.to_string_lossy()])?;
    }
    if !o.status.success() {
        bail!("wrote {} but launchctl bootstrap failed: {}", plist.display(), String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(format!("service installed and started: {} runs {}", plist.display(), program.display()))
}

/// Restart the loaded agent so it picks up a replaced binary.
pub fn restart() -> Result<String> {
    if !plist_path(&home()?).exists() {
        bail!("the service is not installed; run `tier service install`");
    }
    let o = launchctl(&["kickstart", "-k", &format!("{}/{LABEL}", domain())])?;
    if !o.status.success() {
        bail!("launchctl kickstart failed: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok("service restarted".into())
}

pub fn uninstall() -> Result<String> {
    let plist = plist_path(&home()?);
    let _ = launchctl(&["bootout", &format!("{}/{LABEL}", domain())]);
    if plist.exists() {
        std::fs::remove_file(&plist)?;
    }
    Ok("service removed (data, configuration and cloud archives are untouched)".into())
}
