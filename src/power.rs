//! When background uploads may run: `transfers.only_on_ac` and `transfers.only_when_idle_secs`.
//! Applies to background uploads (daemon, MCP drain). An explicit `tier archive --wait` or a restore
//! is a person or agent asking for it now and is never deferred.

use crate::engine::Engine;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sensors {
    /// None when it cannot be read (treated as "on AC": a desktop Mac or a failed probe never blocks forever).
    pub on_ac: Option<bool>,
    pub idle_secs: Option<u64>,
}

/// Why uploads are deferred right now, or None if they may run.
pub fn deferred_reason(only_on_ac: bool, only_when_idle_secs: u64, s: Sensors) -> Option<String> {
    if only_on_ac && s.on_ac == Some(false) {
        return Some("on battery (transfers.only_on_ac)".into());
    }
    if only_when_idle_secs > 0 {
        if let Some(idle) = s.idle_secs {
            if idle < only_when_idle_secs {
                return Some(format!("in use: idle {idle} s < {only_when_idle_secs} s (transfers.only_when_idle_secs)"));
            }
        }
    }
    None
}

pub fn parse_pmset(out: &str) -> Option<bool> {
    let l = out.lines().next()?;
    if l.contains("'AC Power'") {
        Some(true)
    } else if l.contains("'Battery Power'") {
        Some(false)
    } else {
        None
    }
}

pub fn parse_hid_idle_ns(out: &str) -> Option<u64> {
    let l = out.lines().find(|l| l.contains("\"HIDIdleTime\""))?;
    l.split('=').nth(1)?.trim().parse::<u64>().ok()
}

static CACHE: Mutex<Option<(Instant, Sensors)>> = Mutex::new(None);

pub fn read_sensors() -> Sensors {
    if let Ok(g) = CACHE.lock() {
        if let Some((at, s)) = *g {
            if at.elapsed() < Duration::from_secs(10) {
                return s;
            }
        }
    }
    let run = |bin: &str, args: &[&str]| Command::new(bin).args(args).output().ok().map(|o| String::from_utf8_lossy(&o.stdout).to_string());
    let on_ac = run("/usr/bin/pmset", &["-g", "ps"]).and_then(|o| parse_pmset(&o));
    let idle_secs =
        run("/usr/sbin/ioreg", &["-c", "IOHIDSystem", "-d", "4", "-r", "-k", "HIDIdleTime"]).and_then(|o| parse_hid_idle_ns(&o)).map(|ns| ns / 1_000_000_000);
    let s = Sensors { on_ac, idle_secs };
    if let Ok(mut g) = CACHE.lock() {
        *g = Some((Instant::now(), s));
    }
    s
}

/// None = background uploads may run now.
pub fn upload_deferred(e: &Engine) -> Option<String> {
    let t = &e.cfg.transfers;
    if !t.only_on_ac && t.only_when_idle_secs == 0 {
        return None;
    }
    deferred_reason(t.only_on_ac, t.only_when_idle_secs, read_sensors())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gating() {
        let s = |ac, idle| Sensors { on_ac: ac, idle_secs: idle };
        assert_eq!(deferred_reason(false, 0, s(Some(false), Some(0))), None);
        assert!(deferred_reason(true, 0, s(Some(false), None)).unwrap().contains("battery"));
        assert_eq!(deferred_reason(true, 0, s(Some(true), None)), None);
        assert_eq!(deferred_reason(true, 0, s(None, None)), None, "unknown power never blocks");
        assert!(deferred_reason(false, 300, s(None, Some(12))).unwrap().contains("idle 12 s"));
        assert_eq!(deferred_reason(false, 300, s(None, Some(301))), None);
        assert_eq!(deferred_reason(false, 300, s(None, None)), None);
    }
    #[test]
    fn parsers() {
        assert_eq!(parse_pmset("Now drawing from 'AC Power'\n -InternalBattery-0 ..."), Some(true));
        assert_eq!(parse_pmset("Now drawing from 'Battery Power'\n"), Some(false));
        assert_eq!(parse_pmset("garbage"), None);
        assert_eq!(parse_hid_idle_ns("  |   \"HIDIdleTime\" = 14424703541\n"), Some(14424703541));
        assert_eq!(parse_hid_idle_ns("nothing"), None);
    }
}
