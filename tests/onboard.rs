//! `tier integrate` / `tier doctor` against a temporary HOME holding realistic client configs:
//! dry run writes nothing; apply merges only our entry (comments, order, other servers and keys
//! untouched), backs up, masks tokens in diffs, is idempotent, removes cleanly; doctor speaks MCP
//! to the configured command and proves the token identity. Never touches the real HOME.

mod common;
use common::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

struct H {
    t: T,
    home: PathBuf,
}

impl H {
    fn new() -> H {
        let t = T::new();
        let home = t.base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        H { t, home }
    }
    fn tier(&self, args: &[&str]) -> (bool, String, String) {
        let o = self.t.cmd().env("HOME", &self.home).env_remove("CODEX_HOME").args(args).output().unwrap();
        (o.status.success(), String::from_utf8_lossy(&o.stdout).into(), String::from_utf8_lossy(&o.stderr).into())
    }
    fn json(&self, args: &[&str]) -> Value {
        let mut a = vec!["--json"];
        a.extend_from_slice(args);
        let (ok, out, err) = self.tier(&a);
        assert!(ok, "tier {args:?} failed: {err}{out}");
        serde_json::from_str(&out).unwrap_or_else(|_| panic!("not json: {out}"))
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.home.join(rel)
    }
    fn put(&self, rel: &str, s: &str) {
        let p = self.p(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }
    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.p(rel)).unwrap()
    }
}

const CLAUDE_JSON: &str = r#"{
  "numStartups": 42,
  "projects": {
    "/Users/x/proj": {"allowedTools": [], "mcpServers": {}}
  },
  "mcpServers": {
    "other": {
      "type": "stdio",
      "command": "/usr/local/bin/other",
      "args": ["serve"]
    }
  },
  "zLast": "keep \"escaped\" } braces"
}
"#;

fn no_tokens_in(s: &str) {
    // A real token is tsk_ + 48 hex chars; masked ones are tsk_xxxx…yyyy.
    let bad = s.match_indices("tsk_").any(|(i, _)| s[i + 4..].chars().take(48).filter(|c| c.is_ascii_hexdigit()).count() == 48);
    assert!(!bad, "a full token was shown: {s}");
}

#[test]
fn on01_claude_code_dry_run_apply_idempotent_check() {
    let h = H::new();
    h.put(".claude.json", CLAUDE_JSON);
    // Dry run: shows a diff, writes nothing.
    let (ok, out, err) = h.tier(&["integrate", "claude-code"]);
    assert!(ok, "{err}");
    assert!(out.contains("+     \"tierstore\": {") || out.contains("\"tierstore\""), "{out}");
    assert!(out.contains("dry run"));
    assert_eq!(h.read(".claude.json"), CLAUDE_JSON);
    assert!(!h.p(".claude/skills/tierstore/SKILL.md").exists());
    // Apply.
    let (ok, out, err) = h.tier(&["integrate", "claude-code", "--apply"]);
    assert!(ok, "{err}");
    no_tokens_in(&out);
    let after = h.read(".claude.json");
    no_tokens_in(&out);
    let v: Value = serde_json::from_str(&after).unwrap();
    let before: Value = serde_json::from_str(CLAUDE_JSON).unwrap();
    assert_eq!(v["mcpServers"]["other"], before["mcpServers"]["other"]);
    assert_eq!(v["projects"], before["projects"]);
    assert_eq!(v["zLast"], before["zLast"]);
    assert_eq!(v["mcpServers"]["tierstore"]["type"], "stdio");
    assert_eq!(v["mcpServers"]["tierstore"]["args"], json!(["mcp"]));
    let tok = v["mcpServers"]["tierstore"]["env"]["TIERSTORE_AGENT_TOKEN"].as_str().unwrap().to_string();
    assert!(tok.starts_with("tsk_") && tok.len() == 52);
    // Text outside our entry is untouched (key order, formatting).
    assert!(after.starts_with("{\n  \"numStartups\": 42,\n  \"projects\""));
    assert!(after.ends_with("  \"zLast\": \"keep \\\"escaped\\\" } braces\"\n}\n"));
    // Backup of the original, private.
    let backups: Vec<_> = std::fs::read_dir(h.t.data.join("integrations/backups")).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(std::fs::read_to_string(&backups[0]).unwrap(), CLAUDE_JSON);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&backups[0]).unwrap().permissions().mode() & 0o777, 0o600);
    let skill = h.read(".claude/skills/tierstore/SKILL.md");
    assert!(skill.starts_with("---\nname: tierstore\ndescription: "));
    assert!(skill.contains("ensure_local") && skill.contains("never") || skill.contains("Never"));
    // Idempotent: same token kept, nothing rewritten.
    let r = h.json(&["integrate", "claude-code", "--apply"]);
    assert_eq!(r[0]["token"], "keep");
    assert!(r[0]["changes"].as_array().unwrap().iter().all(|c| c["action"] == "unchanged"), "{r}");
    assert_eq!(h.read(".claude.json"), after);
    // End-to-end check: launches the configured command, MCP handshake, identity from the token.
    let c = h.json(&["integrate", "claude-code", "--check"]);
    assert_eq!(c[0]["ok"], true, "{c}");
    assert_eq!(c[0]["handshake"]["actor"], "agent:claude-code");
    assert!(c[0]["handshake"]["tools"].as_u64().unwrap() >= 30);
    // The token's scopes are the defaults (no archive/evict).
    let agents = h.json(&["agents", "list"]);
    let a = agents.as_array().unwrap().iter().find(|a| a["id"] == "claude-code").unwrap().clone();
    assert_eq!(a["scopes"], json!(["read", "reserve", "lease", "propose", "restore", "annotate"]));
}

#[test]
fn on02_codex_toml_comments_preserved_block_replaced_and_removed() {
    let h = H::new();
    let cfg = "# my settings\nmodel = \"gpt-6\"  # inline comment\n\n[mcp_servers.other]\ncommand = \"/bin/other\"\nargs = [\"x\"]\n\n[profiles.fast]\nmodel_reasoning_effort = \"low\"\n";
    h.put(".codex/config.toml", cfg);
    h.put(".codex/AGENTS.md", "# Mine\n\nAlways run tests.\n");
    let r = h.json(&["integrate", "codex", "--apply"]);
    assert_eq!(r[0]["applied"], true, "{r}");
    let after = h.read(".codex/config.toml");
    assert!(after.starts_with("# my settings\nmodel = \"gpt-6\"  # inline comment\n"), "{after}");
    assert!(after.contains("[mcp_servers.other]\ncommand = \"/bin/other\""));
    assert!(after.contains("[profiles.fast]"));
    let t: toml::Table = after.parse().unwrap();
    let e = &t["mcp_servers"]["tierstore"];
    assert_eq!(e["args"].as_array().unwrap()[0].as_str(), Some("mcp"));
    assert_eq!(e["tool_timeout_sec"].as_integer(), Some(900));
    assert!(e["env"]["TIERSTORE_AGENT_TOKEN"].as_str().unwrap().starts_with("tsk_"));
    let md = h.read(".codex/AGENTS.md");
    assert!(md.starts_with("# Mine\n\nAlways run tests.\n\n<!-- tierstore:begin"));
    assert_eq!(md.matches("tierstore:begin").count(), 1);
    // A changed block is replaced in place, not duplicated.
    let edited = md.replace("Use the `tierstore` MCP tools.", "OLD TEXT");
    std::fs::write(h.p(".codex/AGENTS.md"), format!("{edited}\nMy footer.\n")).unwrap();
    h.json(&["integrate", "codex", "--apply"]);
    let md2 = h.read(".codex/AGENTS.md");
    assert_eq!(md2.matches("tierstore:begin").count(), 1);
    assert!(!md2.contains("OLD TEXT") && md2.ends_with("\nMy footer.\n"), "{md2}");
    assert_eq!(h.json(&["integrate", "codex", "--check"])[0]["ok"], true);
    // Remove: entry and block gone, user content intact, token revoked.
    let r = h.json(&["integrate", "codex", "--remove", "--apply"]);
    assert_eq!(r[0]["token"], "revoked");
    let t: toml::Table = h.read(".codex/config.toml").parse().unwrap();
    assert!(t["mcp_servers"].get("tierstore").is_none());
    assert!(t["mcp_servers"].get("other").is_some());
    let md3 = h.read(".codex/AGENTS.md");
    assert_eq!(md3, "# Mine\n\nAlways run tests.\n\nMy footer.\n");
    let agents = h.json(&["agents", "list"]);
    assert!(agents.as_array().unwrap().iter().any(|a| a["id"] == "codex" && !a["revoked_at"].is_null()));
}

#[test]
fn on03_antigravity_from_nothing_and_doctor() {
    let h = H::new();
    let r = h.json(&["integrate", "antigravity", "--apply"]);
    assert_eq!(r[0]["changes"][0]["action"], "create", "{r}");
    let v: Value = serde_json::from_str(&h.read(".gemini/config/mcp_config.json")).unwrap();
    assert_eq!(v["mcpServers"]["tierstore"]["timeoutSeconds"], 900);
    assert!(h.read(".gemini/AGENTS.md").contains("ensure_local"));
    let d = h.json(&["doctor", "--home", h.home.to_str().unwrap()]);
    let ints = d["integrations"].as_array().unwrap();
    let ag = ints.iter().find(|i| i["client"] == "antigravity").unwrap();
    assert_eq!(ag["ok"], true, "{ag}");
    assert_eq!(ag["handshake"]["actor"], "agent:antigravity");
    let cc = ints.iter().find(|i| i["client"] == "claude-code").unwrap();
    assert_eq!(cc["entry"], false);
}

#[test]
fn on04_edge_cases_and_refusals() {
    let h = H::new();
    // Compact one-line JSON with an empty mcpServers object.
    h.put(".gemini/config/mcp_config.json", r#"{"mcpServers":{},"x":1}"#);
    h.json(&["integrate", "antigravity", "--apply", "--no-instructions"]);
    let v: Value = serde_json::from_str(&h.read(".gemini/config/mcp_config.json")).unwrap();
    assert_eq!(v["x"], 1);
    assert!(v["mcpServers"]["tierstore"].is_object());
    assert!(!h.p(".gemini/AGENTS.md").exists(), "--no-instructions");
    h.json(&["integrate", "antigravity", "--remove", "--apply"]);
    let v: Value = serde_json::from_str(&h.read(".gemini/config/mcp_config.json")).unwrap();
    assert_eq!(v, json!({"mcpServers": {}, "x": 1}));
    // Broken JSON: refused, untouched.
    h.put(".claude.json", "{ \"a\": 1, ");
    let (ok, _, err) = h.tier(&["integrate", "claude-code", "--apply"]);
    assert!(!ok && err.contains("JSON") || err.contains("malformed") || err.contains("unexpected"), "{err}");
    assert_eq!(h.read(".claude.json"), "{ \"a\": 1, ");
    // A user-written skill of the same name is not overwritten.
    h.put(".claude.json", "{}");
    h.put(".claude/skills/tierstore/SKILL.md", "my own skill");
    let (ok, _, err) = h.tier(&["integrate", "claude-code", "--apply"]);
    assert!(!ok && err.contains("not written by"), "{err}");
    assert_eq!(h.read(".claude/skills/tierstore/SKILL.md"), "my own skill");
    // --no-token: tokenless entry, default scopes at runtime.
    std::fs::remove_file(h.p(".claude/skills/tierstore/SKILL.md")).unwrap();
    h.json(&["integrate", "claude-code", "--apply", "--no-token"]);
    let v: Value = serde_json::from_str(&h.read(".claude.json")).unwrap();
    assert!(v["mcpServers"]["tierstore"].get("env").is_none());
    let c = h.json(&["integrate", "claude-code", "--check"]);
    assert_eq!(c[0]["handshake"]["actor"], "mcp:tierstore-doctor", "{c}");
    // A revoked token in the config fails the check (fail closed), and re-integrating issues a new one.
    h.json(&["integrate", "claude-code", "--apply"]);
    h.json(&["agents", "revoke", "claude-code"]);
    let c = h.json(&["integrate", "claude-code", "--check"]);
    assert_eq!(c[0]["ok"], false);
    assert_eq!(c[0]["handshake"]["identity_ok"], false);
    let r = h.json(&["integrate", "claude-code", "--apply"]);
    assert_eq!(r[0]["token"], "new");
    assert_eq!(h.json(&["integrate", "claude-code", "--check"])[0]["ok"], true);
    let _ = Path::new("");
}

#[test]
fn on05_claude_hook_and_generic_client() {
    let h = H::new();
    h.put(".claude.json", "{}");
    h.put(
        ".claude/settings.json",
        "{\"theme\": \"dark\", \"hooks\": {\"SessionStart\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"echo hi\"}]}]}}\n",
    );
    let r = h.json(&["integrate", "claude-code", "--hook", "--apply"]);
    assert_eq!(r[0]["applied"], true, "{r}");
    let settings: Value = serde_json::from_str(&h.read(".claude/settings.json")).unwrap();
    assert_eq!(settings["theme"], "dark");
    let ss = settings["hooks"]["SessionStart"].as_array().unwrap();
    assert_eq!(ss.len(), 2, "{settings}");
    // Remove removes our hook while keeping existing ones.
    h.json(&["integrate", "claude-code", "--remove", "--apply"]);
    let settings2: Value = serde_json::from_str(&h.read(".claude/settings.json")).unwrap();
    assert_eq!(settings2["theme"], "dark");
    assert_eq!(settings2["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
    // Generic / Neon client integration snippet
    let g = h.json(&["integrate", "generic", "--apply"]);
    assert_eq!(g[0]["client"], "generic");
    assert_eq!(g[0]["token"], "new");
    assert!(g[0]["notes"][0].as_str().unwrap().contains("mcpServers"));
}
