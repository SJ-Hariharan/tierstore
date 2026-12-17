//! Deterministic classification (no LLM): category + action + human-readable reason.
//! Unknown files default to preservation.

use crate::config::Config;
use crate::project::GitFile;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub mod action {
    pub const KEEP: &str = "keep";
    pub const ARCHIVE: &str = "archive";
    pub const DEDUPE: &str = "dedupe";
    pub const REGENERATE: &str = "regenerate";
    pub const PROTECTED: &str = "protected";
    pub const REVIEW: &str = "review";
    pub const IGNORE: &str = "ignore";
}

pub const ARCHIVABLE: &[&str] =
    &["document", "pdf", "image", "video", "audio", "archive", "installer", "dataset", "model_weights", "checkpoint", "experiment_output"];

#[derive(Debug, Clone, PartialEq)]
pub struct Class {
    pub category: String,
    pub action: String,
    pub reason: String,
}

fn c(category: &str, action: &str, reason: impl Into<String>) -> Class {
    Class { category: category.into(), action: action.into(), reason: reason.into() }
}

pub fn category_for_file(path: &Path, size: u64) -> &'static str {
    let ext = path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
    let lower = path.to_string_lossy().to_ascii_lowercase();
    let in_dir = |names: &[&str]| path.components().any(|c| names.iter().any(|n| c.as_os_str().eq_ignore_ascii_case(n)));
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "ckpt" => return "checkpoint",
        "safetensors" | "gguf" | "ggml" | "pt" | "pth" | "onnx" | "tflite" | "mlmodel" | "keras" | "h5"
            if lower.contains("checkpoint") || name.starts_with("ckpt") || lower.contains("/checkpoints/") =>
        {
            return "checkpoint"
        }
        "safetensors" | "gguf" | "ggml" | "pt" | "pth" | "onnx" | "tflite" | "mlmodel" | "keras" | "mlpackage" => return "model_weights",
        "bin" if size > 50 << 20 && (in_dir(&["models", "model", "weights", "huggingface", "hub"]) || name.contains("model")) => return "model_weights",
        "csv" | "tsv" | "parquet" | "arrow" | "feather" | "npy" | "npz" | "tfrecord" | "jsonl" | "hdf5" | "h5" | "h5ad" | "mat" | "avro" | "orc" => {
            return "dataset"
        }
        "pdf" => return "pdf",
        "doc" | "docx" | "odt" | "rtf" | "pages" | "xls" | "xlsx" | "ods" | "numbers" | "ppt" | "pptx" | "key" | "odp" | "epub" | "txt" | "md" => {
            return "document"
        }
        "jpg" | "jpeg" | "png" | "gif" | "heic" | "heif" | "webp" | "tif" | "tiff" | "raw" | "cr2" | "cr3" | "nef" | "arw" | "dng" | "psd" | "bmp" | "svg" => {
            return "image"
        }
        "mp4" | "mov" | "mkv" | "avi" | "m4v" | "webm" | "wmv" | "flv" | "mts" | "m2ts" => return "video",
        "mp3" | "wav" | "flac" | "aac" | "m4a" | "ogg" | "aiff" | "aif" | "opus" => return "audio",
        "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "7z" | "rar" => return "archive",
        "dmg" | "pkg" | "iso" | "msi" | "exe" | "appimage" | "deb" | "rpm" | "xip" => return "installer",
        "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "go" | "java" | "kt" | "swift" | "c" | "cc" | "cpp" | "h" | "hpp" | "rb" | "php" | "cs" | "scala"
        | "sh" | "zsh" | "toml" | "yaml" | "yml" | "json" | "lock" | "sql" | "ipynb" | "vue" | "svelte" | "css" | "scss" | "html" => {
            if in_dir(&["runs", "wandb", "mlruns", "lightning_logs", "outputs", "tb_logs"]) && !matches!(ext.as_str(), "py" | "rs" | "ts" | "js") {
                return "experiment_output";
            }
            return "source";
        }
        "log" if lower.contains("/.claude/") || lower.contains("/.codex/") || lower.contains("/.gemini/") => return "agent_data",
        "log" => {}
        _ => {}
    }
    if lower.contains("/.claude/") || lower.contains("/.codex/") || lower.contains("/.cursor/") || lower.contains("/.gemini/") {
        return "agent_data";
    }
    if in_dir(&["runs", "wandb", "mlruns", "lightning_logs", "outputs", "tb_logs", "events"]) || name.starts_with("events.out.tfevents") {
        return "experiment_output";
    }
    if lower.contains("/library/caches/") || in_dir(&[".cache", "_cacache"]) {
        return "package_cache";
    }
    "other"
}

pub type CompiledRules = Vec<(crate::config::Rule, globset::GlobMatcher)>;

pub fn compile_rules(cfg: &Config) -> CompiledRules {
    cfg.rules.iter().filter(|r| r.action != "clean").filter_map(|r| globset::Glob::new(&r.glob).ok().map(|g| (r.clone(), g.compile_matcher()))).collect()
}

pub struct FileCtx<'a> {
    pub cfg: &'a Config,
    pub rules: &'a CompiledRules,
    pub now: i64,
    pub protected: bool,
    pub git: GitFile,
    pub in_project: bool,
}

pub fn classify_file(path: &Path, size: u64, mtime: i64, ctime: i64, nlink: u64, ctx: &FileCtx) -> Class {
    let cat = category_for_file(path, size);
    if ctx.protected {
        return c(cat, action::PROTECTED, "matches a protected pattern (credentials, keys, auth data)");
    }
    match ctx.git {
        GitFile::Tracked => return c(cat, action::KEEP, "tracked by git"),
        GitFile::Untracked => return c(cat, action::KEEP, "untracked in git: unpublished work stays local"),
        GitFile::Unknown => return c(cat, action::KEEP, "inside a git repository whose state could not be read"),
        _ => {}
    }
    if cat == "agent_data" {
        return c(cat, action::REVIEW, "coding-agent data (history, logs); review manually");
    }
    if cat == "source" {
        return c(cat, action::KEEP, "source/config file");
    }
    if size < ctx.cfg.archive.min_size_bytes {
        return c(cat, action::IGNORE, "below archive size threshold");
    }
    let _ = ctime; // renames/chmod change ctime; activity is judged by content modification
    let last = mtime;
    let idle_days = ((ctx.now - last).max(0) / 86_400) as u64;
    let hard = if nlink > 1 { " (hard-linked: other links keep the data on disk)" } else { "" };
    // Explicit rules first (first match wins).
    for (r, g) in ctx.rules.iter() {
        if !g.is_match(path) {
            continue;
        }
        if !r.categories.is_empty() && !r.categories.iter().any(|x| x == cat) {
            continue;
        }
        if size < r.min_size_bytes || idle_days < r.inactive_days {
            continue;
        }
        return match r.action.as_str() {
            "keep" => c(cat, action::KEEP, format!("rule '{}'", r.name)),
            _ => c(cat, action::ARCHIVE, format!("rule '{}': idle {idle_days}d{hard}", r.name)),
        };
    }
    if idle_days >= ctx.cfg.archive.inactive_days {
        if ARCHIVABLE.contains(&cat) {
            return c(cat, action::ARCHIVE, format!("{cat}, idle {idle_days}d{hard}"));
        }
        return c(cat, action::REVIEW, format!("unrecognised type, idle {idle_days}d: review manually"));
    }
    c(cat, action::KEEP, format!("recently active ({idle_days}d)"))
}

/// Regenerable directory detection. Returns (category, action, reason) if `name` inside a
/// directory whose entries are `parent_names` is a known regenerable artifact directory.
pub fn regenerable_dir(name: &str, dir: &Path, parent_names: &HashSet<String>) -> Option<Class> {
    let has = |n: &str| parent_names.contains(n);
    let any = |ns: &[&str]| ns.iter().any(|n| parent_names.contains(*n));
    let is_venv = match name {
        ".venv" | "venv" | "env" | ".env-py" | ".mlvenv" => dir.join("pyvenv.cfg").is_file(),
        n if (n.starts_with(".venv-") || n.starts_with("venv-")) && dir.join("pyvenv.cfg").is_file() => true,
        _ => false,
    };
    let is_cargo_home = name == ".cargo-home" && (dir.join("registry").is_dir() || dir.join("bin").is_dir());
    if is_venv {
        return Some(if any(&["requirements.txt", "pyproject.toml", "poetry.lock", "uv.lock", "Pipfile.lock", "requirements.lock", "environment.yml"]) {
            c("python_env", action::REGENERATE, "virtualenv with dependency spec: recreate with pip/uv/poetry")
        } else {
            c("python_env", action::REVIEW, "virtualenv without dependency spec: may not be reproducible")
        });
    }
    if is_cargo_home {
        return Some(c("package_cache", action::REGENERATE, "project-local Cargo crate cache: re-downloaded by cargo"));
    }
    match name {
        "node_modules" if has("package.json") => {
            Some(if any(&["package-lock.json", "yarn.lock", "pnpm-lock.yaml", "bun.lockb", "bun.lock", "npm-shrinkwrap.json"]) {
                c("node_modules", action::REGENERATE, "node_modules with lockfile: reinstall with the package manager")
            } else {
                c("node_modules", action::REVIEW, "node_modules without lockfile: reinstall may resolve different versions")
            })
        }
        "target" if has("Cargo.toml") => Some(c("build_artifact", action::REGENERATE, "Cargo build output: rebuilt by cargo")),
        "__pycache__" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache" | ".hypothesis" => {
            Some(c("build_artifact", action::REGENERATE, "Python tool cache: regenerated automatically"))
        }
        ".tox" | ".nox" => Some(c("python_env", action::REGENERATE, "tox/nox environments: recreated on next run")),
        ".next" | ".nuxt" | ".turbo" | ".parcel-cache" | ".svelte-kit" | ".vite" if has("package.json") => {
            Some(c("build_artifact", action::REGENERATE, "JS framework build cache"))
        }
        ".gradle" if any(&["build.gradle", "build.gradle.kts", "settings.gradle"]) => Some(c("build_artifact", action::REGENERATE, "Gradle cache")),
        "DerivedData" => Some(c("build_artifact", action::REGENERATE, "Xcode DerivedData: rebuilt by Xcode")),
        "build" | "dist" | "out" if any(&["package.json", "setup.py", "pyproject.toml", "CMakeLists.txt", "Makefile"]) => {
            Some(c("build_artifact", action::REVIEW, "build output: regenerable only if the build is reproducible"))
        }
        "_cacache" => Some(c("package_cache", action::REGENERATE, "npm cache: re-downloaded on demand")),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct InferredRecipe {
    pub recipe: String,
    pub argv: Vec<String>,
    pub workdir: PathBuf,
    pub inputs: Vec<String>,
    pub regen_cost_secs: u64,
}

/// Infer a safe, deterministic regeneration recipe (argv vector + workdir + input lockfiles) for
/// a regenerable directory. Returns None for automatic tool caches that need no explicit command.
pub fn infer_recipe(name: &str, dir: &Path, parent_names: &HashSet<String>) -> Option<InferredRecipe> {
    let parent = dir.parent()?;
    let has = |n: &str| parent_names.contains(n);
    let inp = |candidates: &[&str]| -> Vec<String> { candidates.iter().filter(|n| has(n)).map(|n| parent.join(n).to_string_lossy().into_owned()).collect() };
    match name {
        "target" if has("Cargo.toml") => Some(InferredRecipe {
            recipe: "cargo build".into(),
            argv: vec!["cargo".into(), "build".into()],
            workdir: parent.to_path_buf(),
            inputs: inp(&["Cargo.toml", "Cargo.lock"]),
            regen_cost_secs: 180,
        }),
        ".cargo-home" => Some(InferredRecipe {
            recipe: "cargo fetch".into(),
            argv: vec!["cargo".into(), "fetch".into()],
            workdir: parent.to_path_buf(),
            inputs: inp(&["Cargo.toml", "Cargo.lock"]),
            regen_cost_secs: 45,
        }),
        "node_modules" if has("package.json") => {
            let (recipe, argv) = if has("pnpm-lock.yaml") {
                ("pnpm install --frozen-lockfile", vec!["pnpm", "install", "--frozen-lockfile"])
            } else if has("yarn.lock") {
                ("yarn install --frozen-lockfile", vec!["yarn", "install", "--frozen-lockfile"])
            } else if has("bun.lockb") || has("bun.lock") {
                ("bun install --frozen-lockfile", vec!["bun", "install", "--frozen-lockfile"])
            } else {
                ("npm ci", vec!["npm", "ci"])
            };
            Some(InferredRecipe {
                recipe: recipe.into(),
                argv: argv.into_iter().map(String::from).collect(),
                workdir: parent.to_path_buf(),
                inputs: inp(&["package.json", "package-lock.json", "pnpm-lock.yaml", "yarn.lock", "bun.lockb", "bun.lock", "npm-shrinkwrap.json"]),
                regen_cost_secs: 60,
            })
        }
        n if n == ".venv" || n == "venv" || n == "env" || n == ".env-py" || n == ".mlvenv" || n.starts_with(".venv-") || n.starts_with("venv-") => {
            let (recipe, argv) = if has("uv.lock") {
                ("uv sync --frozen", vec!["uv", "sync", "--frozen"])
            } else if has("poetry.lock") {
                ("poetry install", vec!["poetry", "install"])
            } else if has("requirements.txt") {
                ("pip install -r requirements.txt", vec!["pip", "install", "-r", "requirements.txt"])
            } else if has("pyproject.toml") {
                ("pip install -e .", vec!["pip", "install", "-e", "."])
            } else {
                return None;
            };
            Some(InferredRecipe {
                recipe: recipe.into(),
                argv: argv.into_iter().map(String::from).collect(),
                workdir: parent.to_path_buf(),
                inputs: inp(&["uv.lock", "poetry.lock", "requirements.txt", "pyproject.toml", "requirements.lock"]),
                regen_cost_secs: 90,
            })
        }
        ".next" | ".vite" | ".turbo" | ".nuxt" | ".parcel-cache" | ".svelte-kit" if has("package.json") => Some(InferredRecipe {
            recipe: "npm run build".into(),
            argv: vec!["npm".into(), "run".into(), "build".into()],
            workdir: parent.to_path_buf(),
            inputs: inp(&["package.json", "package-lock.json", "pnpm-lock.yaml", "yarn.lock"]),
            regen_cost_secs: 45,
        }),
        "__pycache__" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache" | ".hypothesis" => Some(InferredRecipe {
            recipe: "recreated automatically on next Python run".into(),
            argv: vec![],
            workdir: parent.to_path_buf(),
            inputs: vec![],
            regen_cost_secs: 5,
        }),
        _ => None,
    }
}

/// Temporary browser profiles created by automation tools (contain cookies: protected).
pub fn is_browser_profile(dir: &Path) -> bool {
    dir.join("Default").join("Preferences").is_file() || dir.join("Local State").is_file() || dir.join("prefs.js").is_file()
}
