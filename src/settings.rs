//! App-wide settings stored next to accounts.json. The three Open Platform
//! secrets are DPAPI-encrypted; environment variables still win when set, so
//! the CLI workflow from earlier versions keeps working.

use crate::crypto;
use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf, sync::RwLock};

const SETTINGS_FILE: &str = "settings.json";

static STORED: RwLock<Vec<(String, String)>> = RwLock::new(Vec::new());

/// Reads a TeraBox setting: environment variable first, then the value saved in
/// the GUI settings. Empty values count as unset.
pub fn var(key: &str) -> Option<String> {
    if let Ok(value) = std::env::var(key) {
        if !value.trim().is_empty() {
            return Some(value);
        }
    }
    STORED
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(k, v)| k == key && !v.trim().is_empty())
        .map(|(_, v)| v.clone())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret_enc: Option<String>,
    #[serde(default)]
    pub private_secret_enc: Option<String>,
    /// TeraBox Open Platform app directory, e.g. "/From: Other Device/MyApp".
    #[serde(default)]
    pub app_root: String,
    /// Folder exposed as the drive for cookie-login accounts ("" or "/" = whole drive).
    #[serde(default)]
    pub web_root: String,
    /// Mount every logged-in, enabled account when the program starts.
    #[serde(default = "yes")]
    pub auto_mount_on_start: bool,
}

fn yes() -> bool { true }

impl Default for Settings {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            client_secret_enc: None,
            private_secret_enc: None,
            app_root: String::new(),
            web_root: String::new(),
            auto_mount_on_start: true,
        }
    }
}

impl Settings {
    fn path() -> Result<PathBuf> {
        let dirs = ProjectDirs::from("tw", "EricHu", "TeraBoxDrive")
            .context("找不到 Windows 使用者資料目錄")?;
        Ok(dirs.config_dir().join(SETTINGS_FILE))
    }

    pub fn load() -> Result<Self> {
        let path = Self::path()?;
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path).with_context(|| format!("讀取設定失敗：{}", path.display()))?;
        serde_json::from_str(&raw).context("settings.json 格式錯誤")
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(&tmp, &path).context("寫入設定檔失敗")?;
        Ok(())
    }

    pub fn set_client_secret(&mut self, plain: &str) -> Result<()> {
        self.client_secret_enc = if plain.trim().is_empty() { None } else { Some(crypto::protect_text(plain.trim())?) };
        Ok(())
    }

    pub fn set_private_secret(&mut self, plain: &str) -> Result<()> {
        self.private_secret_enc = if plain.trim().is_empty() { None } else { Some(crypto::protect_text(plain.trim())?) };
        Ok(())
    }

    pub fn has_credentials(&self) -> bool {
        !self.client_id.trim().is_empty() && self.client_secret_enc.is_some() && self.private_secret_enc.is_some()
    }

    /// Makes the stored values visible to `var()` (environment variables still
    /// take priority). Safe to call again after the settings change.
    pub fn apply_stored(&self) {
        let mut pairs = vec![
            ("TERABOX_CLIENT_ID".to_string(), self.client_id.clone()),
            ("TERABOX_APP_ROOT".to_string(), self.app_root.clone()),
            ("TERABOX_WEB_ROOT".to_string(), self.web_root.clone()),
        ];
        if let Some(Ok(v)) = self.client_secret_enc.as_deref().map(crypto::unprotect_text) {
            pairs.push(("TERABOX_CLIENT_SECRET".to_string(), v));
        }
        if let Some(Ok(v)) = self.private_secret_enc.as_deref().map(crypto::unprotect_text) {
            pairs.push(("TERABOX_PRIVATE_SECRET".to_string(), v));
        }
        *STORED.write().unwrap_or_else(|e| e.into_inner()) = pairs;
    }
}

/// Cloud root to use for a session: the Open Platform app directory for OAuth
/// logins, or the configured web folder (default: whole drive) for cookie logins.
pub fn root_for_session(session: &crate::oauth::StoredSession) -> Result<String> {
    if session.cookie.is_some() {
        return Ok(var("TERABOX_WEB_ROOT").unwrap_or_default());
    }
    var("TERABOX_APP_ROOT").context("尚未設定 TeraBox 應用程式目錄（TERABOX_APP_ROOT），請到「全域設定」填寫")
}
