use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use povo_core::{PovoClient, POVO_AI_DEFAULT_ORIGIN};
use rand::RngCore;
use serde::{Deserialize, Serialize};

pub const DEFAULT_APP_VERSION: &str = "1.72.0-JP";
pub const DEFAULT_USER_AGENT: &str = "okhttp/4.12.0";

static SAVE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionData {
    pub auth_token: String,
    pub device_id: String,
    #[serde(default = "default_app_version")]
    pub app_version: String,
    #[serde(default)]
    pub ai_refresh_token: Option<String>,
    #[serde(default)]
    pub ai_session_cookie: Option<String>,
    #[serde(default)]
    pub ai_refresh_cookie: Option<String>,
    #[serde(default)]
    pub ai_meta_cookie: Option<String>,
}

fn default_app_version() -> String {
    DEFAULT_APP_VERSION.to_string()
}

pub fn generate_device_id() -> String {
    let mut bytes = [0_u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn resolve_session_path(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Ok(env_path) = env::var("POVO_AI_SESSION_FILE") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let home = env::var("USERPROFILE")
        .or_else(|_| env::var("HOME"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".povo-ai").join("session.json")
}

pub fn load_session(path: &Path) -> SessionData {
    let mut sess = fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<SessionData>(&s).ok())
        .unwrap_or_default();

    if let Ok(t) = env::var("POVO_AUTH_TOKEN") {
        if !t.trim().is_empty() {
            sess.auth_token = t.trim().to_string();
        }
    }
    if let Ok(d) = env::var("POVO_DEVICE_ID") {
        if !d.trim().is_empty() {
            sess.device_id = d.trim().to_string();
        }
    }
    if let Ok(v) = env::var("POVO_APP_VERSION") {
        if !v.trim().is_empty() {
            sess.app_version = v.trim().to_string();
        }
    }
    if sess.device_id.is_empty() {
        sess.device_id = generate_device_id();
    }
    if sess.app_version.is_empty() {
        sess.app_version = DEFAULT_APP_VERSION.to_string();
    }
    sess
}

pub fn save_session(path: &Path, sess: &SessionData) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(sess)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    fs::write(path, json)
}

pub fn build_client(
    session_path: &Path,
    token_override: Option<&str>,
    base_url_override: Option<&str>,
) -> Arc<PovoClient> {
    let sess = load_session(session_path);
    let client = PovoClient::new(sess.device_id, sess.app_version);
    client.set_user_agent(DEFAULT_USER_AGENT.to_string());

    let effective_token = token_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(sess.auth_token);
    if !effective_token.is_empty() {
        client.set_auth_token(effective_token);
    }
    if let Some(rt) = sess.ai_refresh_token.filter(|s| !s.is_empty()) {
        client.set_ai_refresh_token(Some(rt));
    }
    if sess.ai_session_cookie.is_some()
        || sess.ai_refresh_cookie.is_some()
        || sess.ai_meta_cookie.is_some()
    {
        client.set_ai_cookies(
            sess.ai_session_cookie,
            sess.ai_refresh_cookie,
            sess.ai_meta_cookie,
        );
    }
    if let Some(url) = base_url_override.map(str::trim).filter(|s| !s.is_empty()) {
        client.ai_set_base_url(url.to_string(), POVO_AI_DEFAULT_ORIGIN.to_string());
    }
    client
}

pub fn persist_client_session(path: &Path, client: &PovoClient) {
    let _guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let current = load_session(path);
    let mut updated = current.clone();
    if let Some(tok) = client.auth_token().filter(|s| !s.is_empty()) {
        updated.auth_token = tok;
    }
    if let Some(rt) = client.ai_refresh_token().filter(|s| !s.is_empty()) {
        updated.ai_refresh_token = Some(rt);
    }
    if let Some(sc) = client.ai_session_cookie().filter(|s| !s.is_empty()) {
        updated.ai_session_cookie = Some(sc);
    }
    if let Some(rc) = client.ai_refresh_cookie().filter(|s| !s.is_empty()) {
        updated.ai_refresh_cookie = Some(rc);
    }
    if let Some(mc) = client.ai_meta_cookie().filter(|s| !s.is_empty()) {
        updated.ai_meta_cookie = Some(mc);
    }
    if updated != current {
        let _ = save_session(path, &updated);
    }
}
