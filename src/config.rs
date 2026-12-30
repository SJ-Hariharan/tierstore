//! Configuration. Every default is non-destructive: automation off, MCP archival off,
//! pressure eviction off, quarantine grace period on.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const GIB: u64 = 1024 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub backend: BackendConfig,
    pub transfers: TransferConfig,
    pub budgets: Budgets,
    pub archive: ArchiveConfig,
    pub automation: Automation,
    pub mcp: McpConfig,
    /// Auto-approval of agent proposals (everything else waits for a person).
    pub approvals: Approvals,
    /// Extra protected glob patterns (added to the built-in list, never replacing it).
    pub protected: Vec<String>,
    /// Glob patterns excluded from scanning and every operation.
    pub exclude: Vec<String>,
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BackendConfig {
    /// "none" | "local" | "rclone" | "gdrive"
    pub kind: String,
    /// local: directory (an external disk, NAS mount, or a test dir).
    pub path: Option<String>,
    /// rclone: "remote:folder", e.g. "tierstore-gdrive:tierstore".
    pub remote: Option<String>,
    /// gdrive: top-level folder path inside Google Drive (e.g. "tierstore").
    pub gdrive_folder: Option<String>,
    /// gdrive: override path to `gdrive_auth.json` (default: `<data>/gdrive_auth.json`).
    pub gdrive_auth_path: Option<String>,
    /// rclone binary (default: found on PATH or Homebrew).
    pub rclone_bin: Option<String>,
    /// rclone config file override (default: rclone's own).
    pub rclone_config: Option<String>,
    /// Force a full read-back verification even when the provider reports a native checksum.
    pub always_readback: bool,
    /// Use one persistent rclone remote-control process.
    pub rcd: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TransferConfig {
    pub concurrency: usize,
    /// KiB/s, 0 = unlimited
    pub upload_kbps: u64,
    pub download_kbps: u64,
    pub max_attempts: u32,
    /// Assumed throughput for plan estimates until real transfers have been measured.
    pub assumed_upload_bps: u64,
    /// Background uploads wait while the Mac runs on battery.
    pub only_on_ac: bool,
    /// Background uploads wait until there has been no keyboard/mouse input for this long (0 = off).
    pub only_when_idle_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Budgets {
    /// Keep at least this much free on volumes holding managed roots (pressure eviction target).
    pub min_free_bytes: u64,
    /// Evict until free >= min_free + hysteresis, to avoid oscillation.
    pub hysteresis_bytes: u64,
    /// Max bytes of archived-and-still-local ("cached") files; 0 = unlimited.
    pub max_cache_bytes: u64,
    /// Max bytes this tool may place in the cloud; 0 = unlimited (provider capacity still checked).
    pub cloud_budget_bytes: u64,
    /// Keep at least this much free in the cloud account (from `rclone about`): an upload that
    /// would leave less is refused with a quota error. Protects mail/photos that share the quota.
    pub cloud_min_free_bytes: u64,
    /// Max bytes the managed roots may occupy locally (quarantine included until purged);
    /// 0 = off. Over it, automation archives cold files and evicts verified ones.
    pub max_managed_bytes: u64,
    /// Per-project local budgets: project path -> bytes.
    pub project_budgets: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ArchiveConfig {
    /// Files smaller than this are never proposed for archival (they reclaim little).
    pub min_size_bytes: u64,
    /// A file is "inactive" when its mtime/ctime are older than this.
    pub inactive_days: u64,
    /// Regenerable build/dependency dirs are proposed for cleanup when the project is idle this long.
    pub clean_inactive_days: u64,
    /// Evicted/cleaned data stays in a same-volume quarantine this long before purge.
    pub quarantine_hours: u64,
    /// Restored files are not automatically re-evicted for this many days.
    pub restore_cooldown_days: u64,
    /// Projects with file activity within this many days are treated as active (protected from eviction/cleaning).
    pub active_project_days: u64,
    /// Minimum size for duplicate detection hashing.
    pub dedupe_min_bytes: u64,
    /// Pack small queued files into one remote object (a bundle) instead of one upload each.
    /// Each member keeps its own hash and offset and is restored alone with a range read.
    pub bundle_small_files: bool,
    /// Files up to this size are bundled.
    pub bundle_max_file_bytes: u64,
    /// A bundle is closed at about this many bytes.
    pub bundle_target_bytes: u64,
    /// Fewer queued small files than this are uploaded one by one.
    pub bundle_min_files: u64,
    /// Smart Zstandard compression (skips incompressible formats via magic + 64 KiB trial).
    pub compress_zstd: bool,
    /// Files ≥ this size use FastCDC content-defined chunking (0 = disabled).
    pub chunk_threshold_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Automation {
    /// Master switch for rules with auto = true.
    pub enabled: bool,
    /// Evict verified, inactive archived files when free space < min_free.
    pub pressure_eviction: bool,
    /// Full reconciliation rescan interval.
    pub reconcile_hours: u64,
    /// When over budget, queue archival (with eviction) of the coldest eligible files.
    pub archive_cold_when_over_budget: bool,
    /// Automatic actions never purge quarantine sooner than this, whatever
    /// archive.quarantine_hours says. A human can still free space now (`tier reclaim`).
    pub min_grace_hours: u64,
    /// Allow automation to move idle verified reproducibles into quarantine (off by default).
    pub auto_clean_reproducible: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct McpConfig {
    /// Allow agents to queue archival (upload + verify; local copy is kept).
    pub allow_archive: bool,
    /// Allow agents to restore files (always verified, never overwrites).
    pub allow_restore: bool,
    pub max_lease_minutes: u64,
    /// Allow agents holding the `evict` scope to evict directly (still verified, quarantined,
    /// grace period). Off: eviction by agents only through approved proposals.
    pub allow_evict: bool,
    /// Allow agents holding the `regenerate` scope to execute build/reinstall recipes directly.
    /// Off: agents can inspect recipes or undo quarantine, while execution requires explicit opt-in or CLI.
    pub allow_regenerate: bool,
    /// Refuse MCP sessions without a valid agent token (TIERSTORE_AGENT_TOKEN).
    pub require_token: bool,
    /// Scopes of a session without a token.
    pub default_scopes: Vec<String>,
}

/// One auto-approval rule: a proposal is approved without a person only when every item and the
/// totals fit. Items that are protected, pinned, leased, open or not verified never qualify.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ApprovalRule {
    pub name: String,
    /// "archive" (copy only) | "archive_evict" | "evict"
    pub action: String,
    /// Globs the paths must match (empty = anywhere in the managed roots).
    pub globs: Vec<String>,
    /// Classifier categories allowed (empty = any).
    pub categories: Vec<String>,
    /// Every file must have been idle at least this long.
    pub min_idle_days: u64,
    /// Limits for one proposal (0 = no limit).
    pub max_files: u64,
    pub max_bytes: u64,
    /// Agent ids this rule applies to (empty = any agent).
    pub agents: Vec<String>,
}

impl Default for ApprovalRule {
    fn default() -> Self {
        ApprovalRule {
            name: String::new(),
            action: "archive".into(),
            globs: vec![],
            categories: vec![],
            min_idle_days: 30,
            max_files: 0,
            max_bytes: 0,
            agents: vec![],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Approvals {
    /// No rules by default: every proposal waits for a person until rules are configured.
    pub rules: Vec<ApprovalRule>,
    /// Pending proposals expire after this many hours.
    pub ttl_hours: u64,
    /// Post a macOS notification when a proposal needs a person.
    pub notify: bool,
}

impl Default for Approvals {
    fn default() -> Self {
        Approvals { rules: vec![], ttl_hours: 24, notify: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Rule {
    pub name: String,
    /// Glob matched against the absolute path (e.g. "**/Downloads/**").
    pub glob: String,
    /// Restrict to classifier categories (empty = any).
    pub categories: Vec<String>,
    pub min_size_bytes: u64,
    pub inactive_days: u64,
    /// "archive" (upload, keep local) | "archive_evict" | "clean" | "keep"
    pub action: String,
    pub auto: bool,
}

impl Default for Rule {
    fn default() -> Self {
        Rule { name: String::new(), glob: "**".into(), categories: vec![], min_size_bytes: 0, inactive_days: 0, action: "keep".into(), auto: false }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            backend: BackendConfig::default(),
            transfers: TransferConfig::default(),
            budgets: Budgets::default(),
            archive: ArchiveConfig::default(),
            automation: Automation::default(),
            mcp: McpConfig::default(),
            approvals: Approvals::default(),
            protected: vec![],
            exclude: vec![],
            rules: vec![
                Rule {
                    name: "inactive-downloads".into(),
                    glob: "**/Downloads/**".into(),
                    min_size_bytes: 50 * MIB,
                    inactive_days: 30,
                    action: "archive_evict".into(),
                    ..Default::default()
                },
                Rule {
                    name: "completed-checkpoints".into(),
                    glob: "**".into(),
                    categories: vec!["checkpoint".into(), "model_weights".into()],
                    min_size_bytes: 100 * MIB,
                    inactive_days: 7,
                    action: "archive_evict".into(),
                    ..Default::default()
                },
                Rule {
                    name: "old-experiment-outputs".into(),
                    glob: "**".into(),
                    categories: vec!["experiment_output".into()],
                    min_size_bytes: 10 * MIB,
                    inactive_days: 30,
                    action: "archive_evict".into(),
                    ..Default::default()
                },
                Rule {
                    name: "inactive-media-and-archives".into(),
                    glob: "**".into(),
                    categories: vec!["video".into(), "archive".into(), "installer".into(), "dataset".into()],
                    min_size_bytes: 100 * MIB,
                    inactive_days: 60,
                    action: "archive_evict".into(),
                    ..Default::default()
                },
                Rule {
                    name: "idle-build-artifacts".into(),
                    glob: "**".into(),
                    categories: vec!["build_artifact".into(), "node_modules".into(), "python_env".into()],
                    action: "clean".into(),
                    ..Default::default()
                },
            ],
        }
    }
}

impl Default for BackendConfig {
    fn default() -> Self {
        BackendConfig {
            kind: "none".into(),
            path: None,
            remote: None,
            gdrive_folder: None,
            gdrive_auth_path: None,
            rclone_bin: None,
            rclone_config: None,
            always_readback: false,
            rcd: true,
        }
    }
}
impl Default for TransferConfig {
    fn default() -> Self {
        TransferConfig {
            concurrency: 2,
            upload_kbps: 0,
            download_kbps: 0,
            max_attempts: 8,
            assumed_upload_bps: 5 * MIB,
            only_on_ac: false,
            only_when_idle_secs: 0,
        }
    }
}
impl Default for Budgets {
    fn default() -> Self {
        Budgets {
            min_free_bytes: 20 * GIB,
            hysteresis_bytes: 5 * GIB,
            max_cache_bytes: 0,
            cloud_budget_bytes: 0,
            cloud_min_free_bytes: 10 * GIB,
            max_managed_bytes: 0,
            project_budgets: BTreeMap::new(),
        }
    }
}
impl Default for ArchiveConfig {
    fn default() -> Self {
        ArchiveConfig {
            min_size_bytes: MIB,
            inactive_days: 30,
            clean_inactive_days: 14,
            quarantine_hours: 24,
            restore_cooldown_days: 7,
            active_project_days: 7,
            dedupe_min_bytes: MIB,
            bundle_small_files: true,
            bundle_max_file_bytes: 4 * MIB,
            bundle_target_bytes: 64 * MIB,
            bundle_min_files: 2,
            compress_zstd: true,
            chunk_threshold_bytes: 32 * MIB,
        }
    }
}
impl Default for Automation {
    fn default() -> Self {
        Automation {
            enabled: false,
            pressure_eviction: false,
            reconcile_hours: 6,
            archive_cold_when_over_budget: true,
            min_grace_hours: 24,
            auto_clean_reproducible: false,
        }
    }
}
impl Default for McpConfig {
    fn default() -> Self {
        McpConfig {
            allow_archive: false,
            allow_restore: true,
            max_lease_minutes: 24 * 60,
            allow_evict: false,
            allow_regenerate: false,
            require_token: false,
            default_scopes: ["read", "reserve", "lease", "propose", "restore", "annotate"].iter().map(|s| s.to_string()).collect(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        if !path.exists() {
            return Ok(Config::default());
        }
        let s = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let c: Config = toml::from_str(&s).with_context(|| format!("parsing {}", path.display()))?;
        c.validate()?;
        Ok(c)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let s = toml::to_string_pretty(self)?;
        crate::fsutil::write_atomic(path, s.as_bytes(), 0o600)
    }

    pub fn validate(&self) -> Result<()> {
        match self.backend.kind.as_str() {
            "none" => {}
            "local" => anyhow::ensure!(self.backend.path.is_some(), "backend.kind=local needs backend.path"),
            "gdrive" => {}
            "rclone" => {
                let r = self.backend.remote.as_deref().unwrap_or("");
                anyhow::ensure!(crate::backend::rclone::valid_remote(r), "backend.remote must look like 'name:folder' (got {r:?})");
            }
            k => anyhow::bail!("unknown backend.kind {k:?}"),
        }
        anyhow::ensure!((1..=16).contains(&self.transfers.concurrency), "transfers.concurrency must be 1..=16");
        anyhow::ensure!(self.transfers.max_attempts >= 1, "transfers.max_attempts must be >= 1");
        for s in &self.mcp.default_scopes {
            anyhow::ensure!(crate::access::SCOPES.contains(&s.as_str()), "mcp.default_scopes: unknown scope {s}");
        }
        for r in &self.approvals.rules {
            anyhow::ensure!(["archive", "archive_evict", "evict", "clean"].contains(&r.action.as_str()), "approval rule {}: bad action {}", r.name, r.action);
            for g in &r.globs {
                globset::Glob::new(g).map_err(|x| anyhow::anyhow!("approval rule {}: bad glob {g}: {x}", r.name))?;
            }
        }
        for r in &self.rules {
            anyhow::ensure!(["archive", "archive_evict", "clean", "keep"].contains(&r.action.as_str()), "rule {}: bad action {}", r.name, r.action);
            globset::Glob::new(&r.glob).with_context(|| format!("rule {}: bad glob", r.name))?;
        }
        for g in self.protected.iter().chain(self.exclude.iter()) {
            globset::Glob::new(g).with_context(|| format!("bad glob {g}"))?;
        }
        Ok(())
    }

    /// Apply a partial JSON object (used by the UI and `tier policy set`). Unknown keys are errors.
    pub fn merge_json(&self, patch: &serde_json::Value) -> Result<Config> {
        let mut base = serde_json::to_value(self)?;
        merge(&mut base, patch)?;
        let c: Config = serde_json::from_value(base)?;
        c.validate()?;
        Ok(c)
    }
}

fn merge(base: &mut serde_json::Value, patch: &serde_json::Value) -> Result<()> {
    match (base, patch) {
        (serde_json::Value::Object(b), serde_json::Value::Object(p)) => {
            for (k, v) in p {
                match b.get_mut(k) {
                    Some(slot) if slot.is_object() && v.is_object() => merge(slot, v)?,
                    Some(slot) => *slot = v.clone(),
                    None => anyhow::bail!("unknown config key {k:?}"),
                }
            }
            Ok(())
        }
        _ => anyhow::bail!("config patch must be an object"),
    }
}

/// Data directory: $TIERSTORE_HOME, else ~/Library/Application Support/tierstore (macOS),
/// else $XDG_DATA_HOME/tierstore or ~/.local/share/tierstore.
pub fn data_dir() -> PathBuf {
    if let Ok(h) = std::env::var("TIERSTORE_HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    if cfg!(target_os = "macos") {
        PathBuf::from(home).join("Library/Application Support").join(crate::brand::ID)
    } else if let Ok(x) = std::env::var("XDG_DATA_HOME") {
        PathBuf::from(x).join(crate::brand::ID)
    } else {
        PathBuf::from(home).join(".local/share").join(crate::brand::ID)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defaults_are_safe() {
        let c = Config::default();
        assert!(!c.automation.enabled);
        assert!(!c.automation.pressure_eviction);
        assert!(!c.mcp.allow_archive);
        assert!(c.rules.iter().all(|r| !r.auto));
        c.validate().unwrap();
        let s = toml::to_string_pretty(&c).unwrap();
        assert_eq!(toml::from_str::<Config>(&s).unwrap(), c);
    }
    #[test]
    fn merge_rejects_unknown() {
        let c = Config::default();
        assert!(c.merge_json(&serde_json::json!({"nope": 1})).is_err());
        let c2 = c.merge_json(&serde_json::json!({"transfers": {"concurrency": 4}})).unwrap();
        assert_eq!(c2.transfers.concurrency, 4);
        assert!(c.merge_json(&serde_json::json!({"transfers": {"concurrency": 0}})).is_err());
    }
}
