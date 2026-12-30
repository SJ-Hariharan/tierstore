//! Native Rust Google Drive API v3 backend (`ureq`, zero `rclone` subprocesses).
//!
//! Features:
//! - Direct OAuth2 management (`drive.file` scope) with `0600` atomic token storage, locked silent
//!   refresh, one-command import from `~/.config/rclone/rclone.conf`, and interactive loopback login.
//! - Persistent folder/file ID cache in SQLite (`drive_nodes`) + memory to eliminate path-walk lag.
//! - True resumable 8 MiB (256 KiB-aligned) uploads with HTTP `308 Resume Incomplete` offset recovery.
//! - Server-side `PATCH` promotion (`staging/` → `objects/` / `chunks/`), streaming `Range` reads,
//!   and provider-computed `md5Checksum` returned directly on upload completion.

use super::{err, Backend, Capacity, Caps, Ctl, ErrKind, Pacer, RemoteStat};
use crate::util::now;
use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

pub const DEFAULT_API_BASE: &str = "https://www.googleapis.com/drive/v3";
pub const DEFAULT_UPLOAD_BASE: &str = "https://www.googleapis.com/upload/drive/v3";
pub const DEFAULT_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const DEFAULT_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const DRIVE_FILE_SCOPE: &str = "https://www.googleapis.com/auth/drive.file";

/// 8 MiB upload chunk (exact multiple of Drive's mandatory 256 KiB alignment).
pub const RESUMABLE_CHUNK_BYTES: usize = 8 * 1024 * 1024;
type ChildMeta = (String, Option<u64>, Option<String>);

const FOLDER_MIME: &str = "application/vnd.google-apps.folder";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GDriveAuth {
    pub client_id: String,
    pub client_secret: String,
    pub access_token: String,
    pub refresh_token: String,
    /// Unix timestamp (seconds) when `access_token` expires.
    #[serde(default)]
    pub expiry: Option<i64>,
    #[serde(default = "default_token_url")]
    pub token_url: String,
}

fn default_token_url() -> String {
    DEFAULT_TOKEN_URL.to_string()
}

impl GDriveAuth {
    pub fn load(path: &Path) -> Result<Self> {
        let s = std::fs::read_to_string(path).with_context(|| format!("reading Google Drive auth at {}", path.display()))?;
        let auth: GDriveAuth = serde_json::from_str(&s).with_context(|| format!("parsing {}", path.display()))?;
        anyhow::ensure!(!auth.refresh_token.is_empty(), "gdrive auth file has empty refresh_token");
        Ok(auth)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        crate::fsutil::write_atomic(path, &bytes, 0o600)
    }

    /// Import OAuth client credentials and tokens from an existing `rclone.conf` drive section
    /// without invoking `rclone` or exposing token values.
    pub fn import_from_rclone_conf(rclone_conf: &Path, remote_name: &str, out_path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(rclone_conf).with_context(|| format!("reading {}", rclone_conf.display()))?;
        let section_hdr = format!("[{}]", remote_name.trim().trim_end_matches(':'));
        let mut in_sec = false;
        let mut kv: HashMap<String, String> = HashMap::new();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                in_sec = line == section_hdr;
                continue;
            }
            if in_sec {
                if let Some((k, v)) = line.split_once('=') {
                    kv.insert(k.trim().to_string(), v.trim().to_string());
                }
            }
        }
        anyhow::ensure!(!kv.is_empty(), "remote section {section_hdr} not found in {}", rclone_conf.display());
        anyhow::ensure!(kv.get("type").map(|s| s.as_str()) == Some("drive"), "remote {section_hdr} is not type=drive");
        let client_id =
            kv.get("client_id").filter(|s| !s.is_empty()).context("remote has no client_id (create your own Google OAuth Desktop app client)")?.clone();
        let client_secret = kv.get("client_secret").filter(|s| !s.is_empty()).context("remote has no client_secret")?.clone();
        let tok_json: serde_json::Value = serde_json::from_str(kv.get("token").context("remote has no token field")?).context("parsing rclone token JSON")?;
        let access_token = tok_json["access_token"].as_str().unwrap_or_default().to_string();
        let refresh_token = tok_json["refresh_token"].as_str().filter(|s| !s.is_empty()).context("rclone token has no refresh_token")?.to_string();
        let expiry = tok_json["expiry"].as_str().and_then(parse_rfc3339_secs);
        let auth = GDriveAuth { client_id, client_secret, access_token, refresh_token, expiry, token_url: DEFAULT_TOKEN_URL.into() };
        auth.save(out_path)?;
        Ok(auth)
    }

    /// Interactive loopback OAuth2 flow for Google Drive (`drive.file` scope).
    pub fn interactive_oauth_login(client_id: &str, client_secret: &str, out_path: &Path) -> Result<Self> {
        let srv = tiny_http::Server::http("127.0.0.1:0").map_err(|e| anyhow::anyhow!("bind local OAuth callback server: {e}"))?;
        let port = srv.server_addr().to_ip().context("callback server missing TCP addr")?.port();
        let redirect_uri = format!("http://127.0.0.1:{port}/callback");
        let state = crate::util::rand_id();
        let url = format!(
            "{DEFAULT_AUTH_URL}?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&state={}",
            pct_encode(client_id),
            pct_encode(&redirect_uri),
            pct_encode(DRIVE_FILE_SCOPE),
            pct_encode(&state),
        );
        println!("Open this URL to authorize Google Drive ({DRIVE_FILE_SCOPE}):\n\n  {url}\n");
        let _ = std::process::Command::new("open").arg(&url).status();
        let req = srv.recv_timeout(Duration::from_secs(300))?.context("timed out waiting for Google OAuth callback (300 s)")?;
        let req_url = req.url().to_string();
        let query = req_url.split_once('?').map(|(_, q)| q).unwrap_or("");
        let params: HashMap<String, String> = query.split('&').filter_map(|pair| pair.split_once('=')).map(|(k, v)| (k.to_string(), pct_decode(v))).collect();
        if let Some(e) = params.get("error") {
            let _ = req.respond(tiny_http::Response::from_string(format!("Authorization failed: {e}. You may close this tab.")));
            bail!("OAuth authorization failed: {e}");
        }
        anyhow::ensure!(params.get("state").map(|s| s.as_str()) == Some(state.as_str()), "OAuth state mismatch");
        let code = params.get("code").context("OAuth callback missing code")?;
        let _ = req.respond(tiny_http::Response::from_string("Tierstore Google Drive connected. You may close this tab."));

        let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(30)).build();
        let resp = agent
            .post(DEFAULT_TOKEN_URL)
            .send_form(&[
                ("code", code.as_str()),
                ("client_id", client_id),
                ("client_secret", client_secret),
                ("redirect_uri", redirect_uri.as_str()),
                ("grant_type", "authorization_code"),
            ])
            .map_err(|e| err(ErrKind::Auth, redact_ureq_err(&e)))?;
        let v: serde_json::Value = resp.into_json().context("parse token response")?;
        let access_token = v["access_token"].as_str().context("missing access_token")?.to_string();
        let refresh_token = v["refresh_token"].as_str().context("missing refresh_token (try re-authorizing with prompt=consent)")?.to_string();
        let expires_in = v["expires_in"].as_i64().unwrap_or(3600);
        let auth = GDriveAuth {
            client_id: client_id.to_string(),
            client_secret: client_secret.to_string(),
            access_token,
            refresh_token,
            expiry: Some(now() + expires_in),
            token_url: DEFAULT_TOKEN_URL.into(),
        };
        auth.save(out_path)?;
        Ok(auth)
    }
}

#[derive(Debug, Clone)]
pub struct GDriveOptions {
    pub folder: String,
    pub auth_path: PathBuf,
    pub db_path: Option<PathBuf>,
    pub lock_dir: PathBuf,
    pub api_base: String,
    pub upload_base: String,
    pub token_url: String,
}

impl GDriveOptions {
    pub fn production(folder: &str, data_dir: &Path, auth_override: Option<&str>) -> Self {
        let auth_path = auth_override.map(PathBuf::from).unwrap_or_else(|| data_dir.join("gdrive_auth.json"));
        GDriveOptions {
            folder: folder.trim_matches('/').to_string(),
            auth_path,
            db_path: Some(data_dir.join("state.db")),
            lock_dir: data_dir.join("locks"),
            api_base: DEFAULT_API_BASE.into(),
            upload_base: DEFAULT_UPLOAD_BASE.into(),
            token_url: DEFAULT_TOKEN_URL.into(),
        }
    }
}

pub struct GDriveBackend {
    opts: GDriveOptions,
    agent: ureq::Agent,
    auth: Mutex<GDriveAuth>,
    cache: Mutex<HashMap<String, String>>,
    root_id: Mutex<Option<String>>,
}

impl GDriveBackend {
    pub fn new(opts: GDriveOptions) -> Result<Self> {
        let auth = GDriveAuth::load(&opts.auth_path)?;
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(30))
            .timeout_read(Duration::from_secs(120))
            .timeout_write(Duration::from_secs(120))
            .build();
        let _ = std::fs::create_dir_all(&opts.lock_dir);
        let b = GDriveBackend { opts, agent, auth: Mutex::new(auth), cache: Mutex::new(HashMap::new()), root_id: Mutex::new(None) };
        b.warm_cache_from_db();
        Ok(b)
    }

    fn remote_root_label(&self) -> String {
        format!("gdrive:{}", self.opts.folder)
    }

    fn warm_cache_from_db(&self) {
        let Some(dbp) = &self.opts.db_path else { return };
        let Ok(conn) = Connection::open(dbp) else { return };
        let _ = conn.busy_timeout(Duration::from_secs(5));
        let root_key = self.remote_root_label();
        let Ok(mut st) = conn.prepare("SELECT key_path, file_id FROM drive_nodes WHERE remote_root=?1") else { return };
        let Ok(rows) = st.query_map([&root_key], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) else { return };
        let mut g = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        for (k, id) in rows.flatten() {
            if k.is_empty() || k == "/" {
                *self.root_id.lock().unwrap_or_else(|p| p.into_inner()) = Some(id.clone());
            }
            g.insert(k, id);
        }
    }

    fn db_cache_put(&self, key_path: &str, file_id: &str, is_dir: bool, md5: Option<&str>, size: Option<u64>) {
        self.cache.lock().unwrap_or_else(|p| p.into_inner()).insert(key_path.to_string(), file_id.to_string());
        let Some(dbp) = &self.opts.db_path else { return };
        if let Ok(conn) = Connection::open(dbp) {
            let _ = conn.busy_timeout(Duration::from_secs(5));
            let _ = conn.execute(
                "INSERT INTO drive_nodes(remote_root, key_path, file_id, is_dir, md5, size, updated_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(remote_root, key_path) DO UPDATE SET file_id=excluded.file_id, is_dir=excluded.is_dir, md5=excluded.md5, size=excluded.size, updated_at=excluded.updated_at",
                params![self.remote_root_label(), key_path, file_id, is_dir as i64, md5, size.map(|s| s as i64), now()],
            );
        }
    }

    fn db_cache_del(&self, key_path: &str) {
        self.cache.lock().unwrap_or_else(|p| p.into_inner()).remove(key_path);
        let Some(dbp) = &self.opts.db_path else { return };
        if let Ok(conn) = Connection::open(dbp) {
            let _ = conn.busy_timeout(Duration::from_secs(5));
            let _ = conn.execute("DELETE FROM drive_nodes WHERE remote_root=?1 AND key_path=?2", params![self.remote_root_label(), key_path]);
        }
    }

    fn bearer(&self, force_refresh: bool) -> Result<String> {
        {
            let g = self.auth.lock().unwrap_or_else(|p| p.into_inner());
            let fresh = !force_refresh && !g.access_token.is_empty() && g.expiry.map(|exp| exp > now() + 120).unwrap_or(true);
            if fresh {
                return Ok(g.access_token.clone());
            }
        }
        let lock_path = self.opts.lock_dir.join("gdrive-auth.lock");
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path)?;
        fs2::FileExt::lock_exclusive(&lock).context("lock gdrive-auth.lock")?;

        // Re-load from disk: another process may have just refreshed the token.
        if let Ok(disk) = GDriveAuth::load(&self.opts.auth_path) {
            let disk_fresh = !force_refresh && !disk.access_token.is_empty() && disk.expiry.map(|exp| exp > now() + 120).unwrap_or(false);
            if disk_fresh {
                *self.auth.lock().unwrap_or_else(|p| p.into_inner()) = disk.clone();
                return Ok(disk.access_token);
            }
            *self.auth.lock().unwrap_or_else(|p| p.into_inner()) = disk;
        }

        let (token_url, client_id, client_secret, refresh_token) = {
            let g = self.auth.lock().unwrap_or_else(|p| p.into_inner());
            let tu = if self.opts.token_url != DEFAULT_TOKEN_URL { self.opts.token_url.clone() } else { g.token_url.clone() };
            (tu, g.client_id.clone(), g.client_secret.clone(), g.refresh_token.clone())
        };
        let resp = self
            .agent
            .post(&token_url)
            .send_form(&[
                ("client_id", client_id.as_str()),
                ("client_secret", client_secret.as_str()),
                ("refresh_token", refresh_token.as_str()),
                ("grant_type", "refresh_token"),
            ])
            .map_err(|e| err(ErrKind::Auth, format!("token refresh failed: {}", redact_ureq_err(&e))))?;
        let v: serde_json::Value = resp.into_json().context("parse refresh token JSON")?;
        let new_tok = v["access_token"].as_str().context("refresh response missing access_token")?.to_string();
        let expires_in = v["expires_in"].as_i64().unwrap_or(3600);
        let mut g = self.auth.lock().unwrap_or_else(|p| p.into_inner());
        g.access_token = new_tok.clone();
        g.expiry = Some(now() + expires_in);
        g.save(&self.opts.auth_path)?;
        Ok(new_tok)
    }

    fn send_with_auth(&self, make_req: impl Fn(&str) -> ureq::Request, body: Option<&[u8]>) -> Result<ureq::Response> {
        let mut refreshed = false;
        let mut transient_tries = 0u32;
        loop {
            let tok = self.bearer(refreshed)?;
            let req = make_req(&tok);
            let res = match body {
                Some(b) => req.send_bytes(b),
                None => req.call(),
            };
            match res {
                Ok(r) => return Ok(r),
                Err(ureq::Error::Status(401, _)) if !refreshed => {
                    refreshed = true;
                    continue;
                }
                Err(ureq::Error::Status(code, resp)) => {
                    let msg = resp.into_string().unwrap_or_default();
                    let kind = classify_http(code, &msg);
                    if kind == ErrKind::Transient && transient_tries < 2 {
                        transient_tries += 1;
                        std::thread::sleep(Duration::from_millis(250 * transient_tries as u64));
                        continue;
                    }
                    return Err(err(kind, format!("HTTP {code}: {}", crate::setup::redact(&msg))));
                }
                Err(ureq::Error::Transport(t)) => {
                    if transient_tries < 2 {
                        transient_tries += 1;
                        std::thread::sleep(Duration::from_millis(250 * transient_tries as u64));
                        continue;
                    }
                    return Err(err(ErrKind::Transient, crate::setup::redact(&t.to_string())));
                }
            }
        }
    }

    fn root_folder_id(&self) -> Result<String> {
        if let Some(id) = self.root_id.lock().unwrap_or_else(|p| p.into_inner()).clone() {
            return Ok(id);
        }
        let parts: Vec<&str> = self.opts.folder.split('/').filter(|s| !s.is_empty()).collect();
        let mut parent = "root".to_string();
        let mut prefix = String::new();
        for part in parts {
            prefix = if prefix.is_empty() { part.to_string() } else { format!("{prefix}/{part}") };
            let cache_k = format!("__root__/{prefix}");
            if let Some(id) = self.cache.lock().unwrap_or_else(|p| p.into_inner()).get(&cache_k).cloned() {
                parent = id;
                continue;
            }
            let id = self.find_or_create_folder(part, &parent)?;
            self.db_cache_put(&cache_k, &id, true, None, None);
            parent = id;
        }
        *self.root_id.lock().unwrap_or_else(|p| p.into_inner()) = Some(parent.clone());
        self.db_cache_put("", &parent, true, None, None);
        Ok(parent)
    }

    fn find_or_create_folder(&self, name: &str, parent_id: &str) -> Result<String> {
        if let Some(id) = self.find_child(name, parent_id, Some(FOLDER_MIME))? {
            return Ok(id);
        }
        let payload = serde_json::json!({
            "name": name,
            "mimeType": FOLDER_MIME,
            "parents": [parent_id],
        });
        let body = serde_json::to_vec(&payload)?;
        let url = format!("{}/files?fields=id", self.opts.api_base);
        let resp = self
            .send_with_auth(|tok| self.agent.post(&url).set("Authorization", &format!("Bearer {tok}")).set("Content-Type", "application/json"), Some(&body))?;
        let v: serde_json::Value = resp.into_json()?;
        v["id"].as_str().map(String::from).context("create folder response missing id")
    }

    fn find_child(&self, name: &str, parent_id: &str, mime_filter: Option<&str>) -> Result<Option<String>> {
        let q = self.find_child_meta(name, parent_id, mime_filter)?;
        Ok(q.map(|(id, _, _)| id))
    }

    fn find_child_meta(&self, name: &str, parent_id: &str, mime_filter: Option<&str>) -> Result<Option<ChildMeta>> {
        let esc = name.replace('\\', "\\\\").replace('\'', "\\'");
        let mut q = format!("'{parent_id}' in parents and name = '{esc}' and trashed = false");
        if let Some(m) = mime_filter {
            q.push_str(&format!(" and mimeType = '{m}'"));
        }
        let url = format!("{}/files?q={}&fields=files(id,name,size,md5Checksum,mimeType)&pageSize=10", self.opts.api_base, pct_encode(&q));
        let resp = self.send_with_auth(|tok| self.agent.get(&url).set("Authorization", &format!("Bearer {tok}")), None)?;
        let v: serde_json::Value = resp.into_json()?;
        let Some(first) = v["files"].as_array().and_then(|a| a.first()) else {
            return Ok(None);
        };
        let id = first["id"].as_str().context("file missing id")?.to_string();
        let sz = first["size"].as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| first["size"].as_u64());
        let md5 = first["md5Checksum"].as_str().map(|s| s.to_ascii_lowercase());
        Ok(Some((id, sz, md5)))
    }

    fn ensure_dir_key(&self, rel_dir: &str) -> Result<String> {
        let rel_dir = rel_dir.trim_matches('/');
        if rel_dir.is_empty() {
            return self.root_folder_id();
        }
        if let Some(id) = self.cache.lock().unwrap_or_else(|p| p.into_inner()).get(rel_dir).cloned() {
            return Ok(id);
        }
        let mut parent = self.root_folder_id()?;
        let mut cur = String::new();
        for seg in rel_dir.split('/').filter(|s| !s.is_empty()) {
            cur = if cur.is_empty() { seg.to_string() } else { format!("{cur}/{seg}") };
            if let Some(id) = self.cache.lock().unwrap_or_else(|p| p.into_inner()).get(&cur).cloned() {
                parent = id;
                continue;
            }
            let id = self.find_or_create_folder(seg, &parent)?;
            self.db_cache_put(&cur, &id, true, None, None);
            parent = id;
        }
        Ok(parent)
    }

    fn split_key(key: &str) -> Result<(&str, &str)> {
        let k = key.trim_matches('/');
        anyhow::ensure!(!k.is_empty() && !k.contains("..") && !k.contains('\0'), "invalid remote key {key:?}");
        Ok(match k.rsplit_once('/') {
            Some((dir, name)) => (dir, name),
            None => ("", k),
        })
    }

    fn resolve_file(&self, key: &str) -> Result<Option<(String, RemoteStat)>> {
        let (dir, name) = Self::split_key(key)?;
        if let Some(fid) = self.cache.lock().unwrap_or_else(|p| p.into_inner()).get(key).cloned() {
            let url = format!("{}/files/{}?fields=id,size,md5Checksum,trashed", self.opts.api_base, pct_encode(&fid));
            match self.send_with_auth(|tok| self.agent.get(&url).set("Authorization", &format!("Bearer {tok}")), None) {
                Ok(resp) => {
                    let v: serde_json::Value = resp.into_json()?;
                    if v["trashed"].as_bool() == Some(true) {
                        self.db_cache_del(key);
                    } else {
                        let sz = v["size"].as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| v["size"].as_u64()).unwrap_or(0);
                        let md5 = v["md5Checksum"].as_str().map(|s| s.to_ascii_lowercase());
                        return Ok(Some((fid.clone(), RemoteStat { size: sz, md5, id: Some(fid) })));
                    }
                }
                Err(e) if super::kind_of(&e) == Some(ErrKind::NotFound) => {
                    self.db_cache_del(key);
                }
                Err(e) => return Err(e),
            }
        }
        let parent = self.ensure_dir_key(dir)?;
        let Some((id, sz, md5)) = self.find_child_meta(name, &parent, None)? else {
            return Ok(None);
        };
        self.db_cache_put(key, &id, false, md5.as_deref(), sz);
        Ok(Some((id.clone(), RemoteStat { size: sz.unwrap_or(0), md5, id: Some(id) })))
    }

    /// True resumable upload supporting `308 Resume Incomplete` offset continuation and persistence.
    pub fn put_file_resumable(&self, src: &Path, key: &str, existing_uri: Option<&str>, on_uri: &dyn Fn(Option<&str>), ctl: &Ctl) -> Result<RemoteStat> {
        let mut f = File::open(src).with_context(|| format!("open {}", src.display()))?;
        let total = f.metadata()?.len();
        let (dir, name) = Self::split_key(key)?;
        let parent_id = self.ensure_dir_key(dir)?;

        let mut offset = 0u64;
        let mut session_uri = existing_uri.map(String::from);

        // If we have a persisted resumable session URI, ask Google Drive where it left off.
        if let Some(uri) = session_uri.clone() {
            let tok = self.bearer(false)?;
            let probe = self
                .agent
                .put(&uri)
                .set("Authorization", &format!("Bearer {tok}"))
                .set("Content-Length", "0")
                .set("Content-Range", &format!("bytes */{total}"))
                .call();
            match probe {
                Ok(resp) if resp.status() == 308 => {
                    if let Some(rng) = resp.header("Range").or_else(|| resp.header("range")) {
                        if let Some(end_s) = rng.rsplit_once('-').map(|(_, e)| e) {
                            if let Ok(end) = end_s.trim().parse::<u64>() {
                                offset = (end + 1).min(total);
                            }
                        }
                    }
                }
                Ok(resp) => {
                    let st = parse_upload_done(resp)?;
                    if let Some(id) = st.id.as_deref() {
                        self.db_cache_put(key, id, false, st.md5.as_deref(), Some(st.size));
                    }
                    on_uri(None);
                    return Ok(st);
                }
                Err(ureq::Error::Status(308, resp)) => {
                    if let Some(rng) = resp.header("Range").or_else(|| resp.header("range")) {
                        if let Some(end_s) = rng.rsplit_once('-').map(|(_, e)| e) {
                            if let Ok(end) = end_s.trim().parse::<u64>() {
                                offset = (end + 1).min(total);
                            }
                        }
                    }
                }
                Err(_) => {
                    // Expired or invalid session URI — start fresh cleanly.
                    session_uri = None;
                }
            }
        }

        let uri = match session_uri {
            Some(u) => u,
            None => {
                let meta = serde_json::json!({
                    "name": name,
                    "parents": [parent_id],
                });
                let meta_bytes = serde_json::to_vec(&meta)?;
                let url = format!("{}/files?uploadType=resumable&fields=id,name,size,md5Checksum", self.opts.upload_base);
                let resp = self.send_with_auth(
                    |tok| {
                        self.agent
                            .post(&url)
                            .set("Authorization", &format!("Bearer {tok}"))
                            .set("Content-Type", "application/json; charset=UTF-8")
                            .set("X-Upload-Content-Type", "application/octet-stream")
                            .set("X-Upload-Content-Length", &total.to_string())
                    },
                    Some(&meta_bytes),
                )?;
                let loc = resp.header("Location").or_else(|| resp.header("location")).context("resumable init missing Location header")?.to_string();
                on_uri(Some(&loc));
                loc
            }
        };

        let pacer = Pacer::new(ctl.bwlimit_bps);
        if total == 0 {
            let tok = self.bearer(false)?;
            let resp = self.agent.put(&uri).set("Authorization", &format!("Bearer {tok}")).set("Content-Length", "0").send_bytes(&[]).map_err(map_ureq)?;
            let st = parse_upload_done(resp)?;
            if let Some(id) = st.id.as_deref() {
                self.db_cache_put(key, id, false, st.md5.as_deref(), Some(st.size));
            }
            on_uri(None);
            return Ok(st);
        }

        f.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0u8; RESUMABLE_CHUNK_BYTES];
        while offset < total {
            if ctl.cancelled() {
                return Err(err(ErrKind::Cancelled, "cancelled"));
            }
            let want = (total - offset).min(RESUMABLE_CHUNK_BYTES as u64) as usize;
            let mut got = 0usize;
            while got < want {
                let n = f.read(&mut buf[got..want])?;
                if n == 0 {
                    break;
                }
                got += n;
            }
            let end = offset + got as u64 - 1;
            let content_range = format!("bytes {offset}-{end}/{total}");
            let mut tries = 0u32;
            loop {
                let tok = self.bearer(false)?;
                let res = self
                    .agent
                    .put(&uri)
                    .set("Authorization", &format!("Bearer {tok}"))
                    .set("Content-Length", &got.to_string())
                    .set("Content-Range", &content_range)
                    .send_bytes(&buf[..got]);
                match res {
                    Ok(resp) if resp.status() == 308 => {
                        if let Some(rng) = resp.header("Range").or_else(|| resp.header("range")) {
                            if let Some(end_s) = rng.rsplit_once('-').map(|(_, e)| e) {
                                if let Ok(end) = end_s.trim().parse::<u64>() {
                                    offset = (end + 1).min(total);
                                } else {
                                    offset += got as u64;
                                }
                            } else {
                                offset += got as u64;
                            }
                        } else {
                            offset += got as u64;
                        }
                        (ctl.progress)(offset);
                        pacer.pace(offset);
                        break;
                    }
                    Ok(resp) => {
                        let st = parse_upload_done(resp)?;
                        if let Some(id) = st.id.as_deref() {
                            self.db_cache_put(key, id, false, st.md5.as_deref(), Some(st.size));
                        }
                        offset = total;
                        (ctl.progress)(offset);
                        on_uri(None);
                        return Ok(st);
                    }
                    Err(ureq::Error::Status(308, _)) => {
                        offset += got as u64;
                        (ctl.progress)(offset);
                        pacer.pace(offset);
                        break;
                    }
                    Err(ureq::Error::Status(401, _)) if tries == 0 => {
                        tries += 1;
                        let _ = self.bearer(true)?;
                    }
                    Err(e) => {
                        let mapped = map_ureq(e);
                        if super::kind_of(&mapped) == Some(ErrKind::Transient) && tries < 2 {
                            tries += 1;
                            std::thread::sleep(Duration::from_millis(300 * tries as u64));
                            continue;
                        }
                        return Err(mapped);
                    }
                }
            }
        }
        bail!("resumable upload ended without final server response")
    }

    fn stream_download(&self, key: &str, range: Option<(u64, u64)>, dst: &mut dyn Write, ctl: &Ctl) -> Result<(String, u64)> {
        let Some((fid, _)) = self.resolve_file(key)? else {
            return Err(err(ErrKind::NotFound, format!("remote object not found: {key}")));
        };
        let url = format!("{}/files/{}?alt=media", self.opts.api_base, pct_encode(&fid));
        let resp = self.send_with_auth(
            |tok| {
                let mut r = self.agent.get(&url).set("Authorization", &format!("Bearer {tok}"));
                if let Some((off, len)) = range {
                    let end = off + len.saturating_sub(1);
                    r = r.set("Range", &format!("bytes={off}-{end}"));
                }
                r
            },
            None,
        )?;
        let mut reader = resp.into_reader();
        let mut h = blake3::Hasher::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut done = 0u64;
        let pacer = Pacer::new(ctl.bwlimit_bps);
        loop {
            if ctl.cancelled() {
                return Err(err(ErrKind::Cancelled, "cancelled"));
            }
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            dst.write_all(&buf[..n])?;
            done += n as u64;
            (ctl.progress)(done);
            pacer.pace(done);
        }
        Ok((h.finalize().to_hex().to_string(), done))
    }
}

impl Backend for GDriveBackend {
    fn describe(&self) -> String {
        self.remote_root_label()
    }

    fn caps(&self) -> Caps {
        Caps { server_md5: true, server_move: true, byte_resume: true, capacity: true }
    }

    fn check(&self) -> Result<()> {
        let _ = self.root_folder_id()?;
        Ok(())
    }

    fn put_file(&self, src: &Path, key: &str, ctl: &Ctl) -> Result<()> {
        let _ = self.put_file_resumable(src, key, None, &|_| {}, ctl)?;
        Ok(())
    }

    fn put_file_resumable(&self, src: &Path, key: &str, existing_uri: Option<&str>, on_uri: &(dyn Fn(Option<&str>) + Sync), ctl: &Ctl) -> Result<RemoteStat> {
        GDriveBackend::put_file_resumable(self, src, key, existing_uri, on_uri, ctl)
    }

    fn get_file(&self, key: &str, dst: &mut File, ctl: &Ctl) -> Result<(String, u64)> {
        self.stream_download(key, None, dst, ctl)
    }

    fn get_range(&self, key: &str, offset: u64, len: u64, dst: &mut dyn Write, ctl: &Ctl) -> Result<(String, u64)> {
        self.stream_download(key, Some((offset, len)), dst, ctl)
    }

    fn stat(&self, key: &str) -> Result<Option<RemoteStat>> {
        Ok(self.resolve_file(key)?.map(|(_, st)| st))
    }

    fn read_b3(&self, key: &str, ctl: &Ctl) -> Result<(String, u64)> {
        self.stream_download(key, None, &mut std::io::sink(), ctl)
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        let Some((fid, st)) = self.resolve_file(from)? else {
            return Err(err(ErrKind::NotFound, format!("rename source not found: {from}")));
        };
        let (from_dir, _) = Self::split_key(from)?;
        let (to_dir, to_name) = Self::split_key(to)?;
        let old_parent = self.ensure_dir_key(from_dir)?;
        let new_parent = self.ensure_dir_key(to_dir)?;
        let url = if old_parent == new_parent {
            format!("{}/files/{}?fields=id,size,md5Checksum", self.opts.api_base, pct_encode(&fid))
        } else {
            format!(
                "{}/files/{}?addParents={}&removeParents={}&fields=id,size,md5Checksum",
                self.opts.api_base,
                pct_encode(&fid),
                pct_encode(&new_parent),
                pct_encode(&old_parent)
            )
        };
        let body = serde_json::to_vec(&serde_json::json!({ "name": to_name }))?;
        let _ = self
            .send_with_auth(|tok| self.agent.patch(&url).set("Authorization", &format!("Bearer {tok}")).set("Content-Type", "application/json"), Some(&body))?;
        self.db_cache_del(from);
        self.db_cache_put(to, &fid, false, st.md5.as_deref(), Some(st.size));
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<()> {
        anyhow::ensure!(key.starts_with("staging/"), "refusing to delete non-staging remote object");
        let Some((fid, _)) = self.resolve_file(key)? else {
            return Ok(());
        };
        let url = format!("{}/files/{}", self.opts.api_base, pct_encode(&fid));
        match self.send_with_auth(|tok| self.agent.delete(&url).set("Authorization", &format!("Bearer {tok}")), None) {
            Ok(_) => {
                self.db_cache_del(key);
                Ok(())
            }
            Err(e) if super::kind_of(&e) == Some(ErrKind::NotFound) => {
                self.db_cache_del(key);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let p = prefix.trim_matches('/');
        let root_id = match self.ensure_dir_key(p) {
            Ok(id) => id,
            Err(e) if super::kind_of(&e) == Some(ErrKind::NotFound) => return Ok(vec![]),
            Err(e) => return Err(e),
        };
        let mut out = vec![];
        let mut stack = vec![(root_id, p.to_string())];
        while let Some((dir_id, dir_rel)) = stack.pop() {
            let mut page_tok: Option<String> = None;
            loop {
                let q = format!("'{dir_id}' in parents and trashed = false");
                let mut url = format!("{}/files?q={}&fields=nextPageToken,files(id,name,mimeType)&pageSize=200", self.opts.api_base, pct_encode(&q));
                if let Some(pt) = &page_tok {
                    url.push_str(&format!("&pageToken={}", pct_encode(pt)));
                }
                let resp = self.send_with_auth(|tok| self.agent.get(&url).set("Authorization", &format!("Bearer {tok}")), None)?;
                let v: serde_json::Value = resp.into_json()?;
                if let Some(files) = v["files"].as_array() {
                    for f in files {
                        let (Some(id), Some(name)) = (f["id"].as_str(), f["name"].as_str()) else { continue };
                        let rel = if dir_rel.is_empty() { name.to_string() } else { format!("{dir_rel}/{name}") };
                        if f["mimeType"].as_str() == Some(FOLDER_MIME) {
                            self.db_cache_put(&rel, id, true, None, None);
                            stack.push((id.to_string(), rel));
                        } else {
                            out.push(rel);
                        }
                    }
                }
                match v["nextPageToken"].as_str().filter(|s| !s.is_empty()) {
                    Some(t) => page_tok = Some(t.to_string()),
                    None => break,
                }
            }
        }
        Ok(out)
    }

    fn put_bytes(&self, key: &str, data: &[u8]) -> Result<()> {
        let tmp = self.opts.lock_dir.join(format!("put-{}.tmp", crate::util::rand_id()));
        std::fs::write(&tmp, data)?;
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let ctl = super::noop_ctl(&cancel);
        let res = self.put_file(&tmp, key, &ctl);
        let _ = std::fs::remove_file(&tmp);
        res
    }

    fn get_bytes(&self, key: &str) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let ctl = super::noop_ctl(&cancel);
        self.stream_download(key, None, &mut buf, &ctl)?;
        Ok(buf)
    }

    fn capacity(&self) -> Result<Capacity> {
        let url = format!("{}/about?fields=storageQuota", self.opts.api_base);
        let resp = self.send_with_auth(|tok| self.agent.get(&url).set("Authorization", &format!("Bearer {tok}")), None)?;
        let v: serde_json::Value = resp.into_json()?;
        let q = &v["storageQuota"];
        let total = q["limit"].as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| q["limit"].as_u64());
        let used = q["usage"].as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| q["usage"].as_u64());
        let free = match (total, used) {
            (Some(t), Some(u)) => Some(t.saturating_sub(u)),
            _ => None,
        };
        Ok(Capacity { total, used, free })
    }
}

fn parse_upload_done(resp: ureq::Response) -> Result<RemoteStat> {
    let v: serde_json::Value = resp.into_json().context("parse Drive upload JSON")?;
    let sz = v["size"].as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| v["size"].as_u64()).unwrap_or(0);
    let md5 = v["md5Checksum"].as_str().map(|s| s.to_ascii_lowercase());
    let id = v["id"].as_str().map(String::from);
    Ok(RemoteStat { size: sz, md5, id })
}

fn classify_http(code: u16, body: &str) -> ErrKind {
    let l = body.to_ascii_lowercase();
    match code {
        401 => ErrKind::Auth,
        403 if l.contains("quota") || l.contains("ratelimit") || l.contains("dailylimit") || l.contains("userratelimit") => ErrKind::Quota,
        404 => ErrKind::NotFound,
        429 | 500 | 502 | 503 | 504 => ErrKind::Transient,
        _ if l.contains("invalid_grant") => ErrKind::Auth,
        _ => ErrKind::Fatal,
    }
}

fn map_ureq(e: ureq::Error) -> anyhow::Error {
    match e {
        ureq::Error::Status(code, resp) => {
            let msg = resp.into_string().unwrap_or_default();
            err(classify_http(code, &msg), format!("HTTP {code}: {}", crate::setup::redact(&msg)))
        }
        ureq::Error::Transport(t) => err(ErrKind::Transient, crate::setup::redact(&t.to_string())),
    }
}

fn redact_ureq_err(e: &ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, _) => format!("HTTP {code}"),
        ureq::Error::Transport(t) => crate::setup::redact(&t.to_string()),
    }
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn pct_decode(s: &str) -> String {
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

fn parse_rfc3339_secs(s: &str) -> Option<i64> {
    // Handles common Google/rclone RFC3339 format `YYYY-MM-DDTHH:MM:SS(.frac)?(Z|+HH:MM|-HH:MM)`.
    let s = s.trim();
    if s.len() < 19 {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let mo: i64 = s[5..7].parse().ok()?;
    let d: i64 = s[8..10].parse().ok()?;
    let h: i64 = s[11..13].parse().ok()?;
    let mi: i64 = s[14..16].parse().ok()?;
    let sec: i64 = s[17..19].parse().ok()?;
    let days = days_from_civil(y, mo, d);
    let mut ts = days * 86_400 + h * 3_600 + mi * 60 + sec;
    let rest = &s[19..];
    if let Some(idx) = rest.find(['+', '-']) {
        let sign = if &rest[idx..idx + 1] == "+" { -1i64 } else { 1i64 };
        let tz = &rest[idx + 1..];
        if tz.len() >= 5 && &tz[2..3] == ":" {
            if let (Ok(th), Ok(tm)) = (tz[0..2].parse::<i64>(), tz[3..5].parse::<i64>()) {
                ts += sign * (th * 3_600 + tm * 60);
            }
        }
    }
    Some(ts)
}

/// Howard Hinnant's civil-from-days inverse.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
