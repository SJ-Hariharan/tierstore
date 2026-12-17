//! Path safety: managed-root containment, untrusted-path validation, protected-file rules.
//!
//! Every path that reaches a mutating operation goes through `Guard::check_*`. Agent- or
//! UI-supplied strings are untrusted and validated with `parse_untrusted` first.

use anyhow::{bail, Context, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use std::path::{Component, Path, PathBuf};

/// Built-in protected patterns. Cannot be disabled by configuration.
pub const PROTECTED: &[&str] = &[
    "**/.ssh/**",
    "**/.gnupg/**",
    "**/.aws/**",
    "**/.azure/**",
    "**/.kube/**",
    "**/.docker/config.json",
    "**/.config/gcloud/**",
    "**/.config/gh/**",
    "**/.config/rclone/**",
    "**/.netrc",
    "**/.npmrc",
    "**/.pypirc",
    "**/.git-credentials",
    "**/.env",
    "**/.env.*",
    "**/*.env",
    "**/id_rsa*",
    "**/id_dsa*",
    "**/id_ecdsa*",
    "**/id_ed25519*",
    "**/*.pem",
    "**/*.key",
    "**/*.p12",
    "**/*.pfx",
    "**/*.jks",
    "**/*.keystore",
    "**/*.kdbx",
    "**/*.1pif",
    "**/*.1pux",
    "**/*.keychain",
    "**/*.keychain-db",
    "**/Keychains/**",
    "**/.password-store/**",
    "**/credentials",
    "**/credentials.json",
    "**/*credentials*.json",
    "**/service-account*.json",
    "**/secrets.*",
    "**/*.secret",
    "**/token.json",
    "**/Cookies",
    "**/Cookies-journal",
    "**/Login Data",
    "**/Login Data-journal",
    "**/Web Data",
    "**/Local State",
    "**/Library/Application Support/Google/Chrome/**",
    "**/Library/Application Support/Firefox/**",
    "**/Library/Application Support/BraveSoftware/**",
    "**/Library/Application Support/Microsoft Edge/**",
    "**/Library/Safari/**",
    "**/Library/Keychains/**",
    "**/Library/Mail/**",
    "**/Library/Messages/**",
    "**/.claude.json",
    "**/.claude/.credentials.json",
    "**/.claude/settings*.json",
    "**/.codex/auth.json",
    "**/.codex/config.toml",
    "**/.gemini/**",
    "**/.git",
    "**/.git/**",
    "**/.tierstore",
    "**/.tierstore/**",
    "**/.tierstore-partial-*",
    // Media and app libraries: databases whose internals must never be moved piecemeal.
    "**/*.photoslibrary",
    "**/*.photoslibrary/**",
    "**/*.photolibrary/**",
    "**/*.musiclibrary/**",
    "**/*.tvlibrary/**",
    "**/*.imovielibrary/**",
    "**/*.fcpbundle/**",
    "**/*.logicx/**",
    // Applications and system locations.
    "**/*.app",
    "**/*.app/**",
    "/System/**",
    "/Library/**",
    "/Applications/**",
    "/usr/**",
    "/bin/**",
    "/sbin/**",
    "/private/etc/**",
];

/// Directories that may never be added as managed roots (they or their ancestors).
const FORBIDDEN_ROOTS: &[&str] =
    &["/", "/System", "/Library", "/usr", "/bin", "/sbin", "/etc", "/var", "/private", "/opt", "/Applications", "/Volumes", "/dev", "/cores", "/tmp"];

pub struct Guard {
    roots: Vec<PathBuf>,
    protected: GlobSet,
    exclude: GlobSet,
    data_dir: PathBuf,
}

fn build(globs: &[String]) -> Result<GlobSet> {
    let mut b = GlobSetBuilder::new();
    for g in globs {
        b.add(Glob::new(g).with_context(|| format!("bad glob {g}"))?);
    }
    Ok(b.build()?)
}

impl Guard {
    pub fn new(roots: Vec<PathBuf>, extra_protected: &[String], exclude: &[String], data_dir: PathBuf) -> Result<Guard> {
        let mut p: Vec<String> = PROTECTED.iter().map(|s| s.to_string()).collect();
        // The user's ~/Library is protected as a whole (application state, mail, photos,
        // keychains). Its known caches are only ever *suggested* (see policy::cache_suggestions).
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from).and_then(|h| std::fs::canonicalize(h).ok()) {
            let lib = home.join("Library");
            p.push(globset::escape(&lib.to_string_lossy()).to_string());
            p.push(format!("{}/**", globset::escape(&lib.to_string_lossy())));
        }
        p.extend(extra_protected.iter().cloned());
        Ok(Guard { roots, protected: build(&p)?, exclude: build(exclude)?, data_dir })
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub fn is_protected(&self, p: &Path) -> bool {
        self.protected.is_match(p) || p.starts_with(&self.data_dir)
    }

    pub fn is_excluded(&self, p: &Path) -> bool {
        self.exclude.is_match(p)
    }

    /// The managed root containing `p` (component-wise prefix match on canonical paths).
    pub fn root_of(&self, p: &Path) -> Option<&PathBuf> {
        self.roots.iter().filter(|r| p.starts_with(r)).max_by_key(|r| r.components().count())
    }

    /// For an existing path that will be read or mutated: canonicalise the parent, re-attach the
    /// final component (so a symlink at the final component is detected, not followed), and
    /// require it to be inside a managed root, not protected and not excluded.
    pub fn check_existing(&self, p: &Path) -> Result<(PathBuf, PathBuf)> {
        let abs = absolute_lexical(p)?;
        let name = abs.file_name().context("path has no file name")?.to_owned();
        let parent = abs.parent().context("path has no parent")?;
        let cparent = std::fs::canonicalize(parent).with_context(|| format!("resolve {}", parent.display()))?;
        let full = cparent.join(name);
        let root = self.root_of(&full).with_context(|| format!("outside managed roots: {}", full.display()))?.clone();
        if full == root {
            bail!("refusing to operate on a managed root itself");
        }
        if self.is_protected(&full) {
            bail!("protected path: {}", full.display());
        }
        if self.is_excluded(&full) {
            bail!("excluded path: {}", full.display());
        }
        Ok((full, root))
    }

    /// For a destination that may not exist yet (restore target). The nearest existing ancestor
    /// is canonicalised (so symlinked ancestors are resolved and checked), the remaining
    /// components must be plain names, and the result must be inside a managed root.
    pub fn check_destination(&self, p: &Path) -> Result<(PathBuf, PathBuf)> {
        let abs = absolute_lexical(p)?;
        let mut existing = abs.clone();
        let mut rest: Vec<std::ffi::OsString> = vec![];
        loop {
            match std::fs::symlink_metadata(&existing) {
                Ok(_) => break,
                Err(_) => {
                    let name = existing.file_name().context("no existing ancestor")?.to_owned();
                    rest.push(name);
                    existing = existing.parent().context("no existing ancestor")?.to_path_buf();
                }
            }
        }
        // If the final component itself exists, check it without following.
        let full = if rest.is_empty() {
            let name = abs.file_name().context("no file name")?.to_owned();
            std::fs::canonicalize(abs.parent().context("no parent")?)?.join(name)
        } else {
            let mut base = std::fs::canonicalize(&existing)?;
            for c in rest.iter().rev() {
                base.push(c);
            }
            base
        };
        let root = self.root_of(&full).with_context(|| format!("destination outside managed roots: {}", full.display()))?.clone();
        if full == root {
            bail!("destination is a managed root");
        }
        if self.is_protected(&full) {
            bail!("protected destination: {}", full.display());
        }
        if self.is_excluded(&full) {
            bail!("excluded destination: {}", full.display());
        }
        Ok((full, root))
    }
}

/// Make absolute and normalise lexically; reject `..` (we never resolve parent traversal of
/// untrusted input lexically, because `a/link/..` differs from `a`).
pub fn absolute_lexical(p: &Path) -> Result<PathBuf> {
    let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir()?.join(p) };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::Normal(s) => out.push(s),
            Component::ParentDir => bail!("'..' is not allowed in paths: {}", p.display()),
            Component::Prefix(_) => bail!("unsupported path prefix"),
        }
    }
    Ok(out)
}

/// Validate an untrusted path string (from MCP/UI): absolute, no NUL/control characters,
/// no `..`, bounded length.
pub fn parse_untrusted(s: &str) -> Result<PathBuf> {
    if s.is_empty() || s.len() > 4096 {
        bail!("invalid path length");
    }
    if s.chars().any(|c| c.is_control()) {
        bail!("path contains control characters");
    }
    let p = Path::new(s);
    if !p.is_absolute() {
        bail!("path must be absolute");
    }
    absolute_lexical(p)
}

/// Canonicalise and validate a directory proposed as a managed root.
pub fn validate_root(p: &Path, allow_home: bool) -> Result<PathBuf> {
    let c = std::fs::canonicalize(p).with_context(|| format!("resolve {}", p.display()))?;
    let m = std::fs::metadata(&c)?;
    if !m.is_dir() {
        bail!("not a directory: {}", c.display());
    }
    for f in FORBIDDEN_ROOTS {
        if c == Path::new(f) {
            bail!("refusing system directory as a managed root: {}", c.display());
        }
    }
    for sys in ["/System", "/usr", "/bin", "/sbin", "/etc", "/Library", "/Applications"] {
        if c.starts_with(sys) {
            bail!("refusing system directory as a managed root: {}", c.display());
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if let Ok(h) = std::fs::canonicalize(&home) {
            if c == h && !allow_home {
                bail!("refusing the whole home directory; add specific folders (or pass --allow-home)");
            }
            if c == h.join("Library") || c.starts_with(h.join("Library/Keychains")) {
                bail!("refusing ~/Library as a managed root");
            }
        }
    }
    Ok(c)
}

/// Remote object keys we generate are restricted to a safe alphabet; reject anything else.
pub fn valid_key(k: &str) -> bool {
    !k.is_empty()
        && k.len() < 512
        && !k.starts_with('/')
        && !k.contains("..")
        && k.split('/').all(|seg| !seg.is_empty() && seg != ".")
        && k.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted() {
        assert!(parse_untrusted("relative/x").is_err());
        assert!(parse_untrusted("/a/../b").is_err());
        assert!(parse_untrusted("/a/b\u{0}").is_err());
        assert!(parse_untrusted("/a/b\nc").is_err());
        assert_eq!(parse_untrusted("/a/./b").unwrap(), PathBuf::from("/a/b"));
        assert!(parse_untrusted("/a/$(rm -rf ~)/b; echo").is_ok()); // just a name; never shell-interpreted
    }

    #[test]
    fn protected() {
        let g = Guard::new(vec![], &[], &[], PathBuf::from("/nonexistent-data")).unwrap();
        for p in ["/u/.ssh/id_ed25519", "/u/p/.env", "/u/p/.env.local", "/u/x.pem", "/u/.codex/auth.json", "/u/r/.git/config", "/u/a/.tierstore/q/x"] {
            assert!(g.is_protected(Path::new(p)), "{p}");
        }
        for p in ["/u/Downloads/movie.mp4", "/u/p/src/main.rs", "/u/environment.txt"] {
            assert!(!g.is_protected(Path::new(p)), "{p}");
        }
    }

    #[test]
    fn keys() {
        assert!(valid_key("objects/ab/abcdef"));
        assert!(!valid_key("../x"));
        assert!(!valid_key("/abs"));
        assert!(!valid_key("a b"));
        assert!(!valid_key("a;rm"));
    }

    #[test]
    fn roots() {
        assert!(validate_root(Path::new("/"), true).is_err());
        assert!(validate_root(Path::new("/usr/bin"), true).is_err());
    }
}
