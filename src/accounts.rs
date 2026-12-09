use crate::crypto;
use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};
use uuid::Uuid;

const CONFIG_FILE: &str = "accounts.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountProfile {
    pub id: Uuid,
    pub label: String,
    pub drive_letter: char,
    pub enabled: bool,
    pub cache_dir: PathBuf,
    pub webview_profile_dir: PathBuf,
    #[serde(default)]
    pub encrypted_session: Option<String>,
}

impl AccountProfile {
    pub fn new(label: impl Into<String>, drive_letter: char, root: &Path) -> Result<Self> {
        let id = Uuid::new_v4();
        let account_root = root.join(id.to_string());
        Ok(Self {
            id,
            label: label.into(),
            drive_letter: normalize_drive_letter(drive_letter)?,
            enabled: true,
            cache_dir: account_root.join("cache"),
            webview_profile_dir: account_root.join("webview"),
            encrypted_session: None,
        })
    }

    pub fn save_session(&mut self, session_cookie_jar: &str) -> Result<()> {
        self.encrypted_session = Some(crypto::protect_text(session_cookie_jar)?);
        Ok(())
    }

    pub fn load_session(&self) -> Result<Option<String>> {
        self.encrypted_session
            .as_deref()
            .map(crypto::unprotect_text)
            .transpose()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AccountStore {
    pub version: u32,
    pub accounts: Vec<AccountProfile>,
}

pub struct AccountManager {
    path: PathBuf,
    store: AccountStore,
    root: PathBuf,
}

impl AccountManager {
    pub fn load_default() -> Result<Self> {
        let dirs = ProjectDirs::from("tw", "EricHu", "TeraBoxDrive")
            .context("找不到 Windows 使用者資料目錄")?;
        Self::load_from(
            dirs.config_dir().join(CONFIG_FILE),
            dirs.data_dir().join("accounts"),
        )
    }

    pub fn load_from(path: PathBuf, root: PathBuf) -> Result<Self> {
        let mut store = if path.exists() {
            let raw = fs::read_to_string(&path)
                .with_context(|| format!("讀取設定失敗：{}", path.display()))?;
            serde_json::from_str(&raw).context("accounts.json 格式錯誤")?
        } else {
            AccountStore { version: 1, accounts: Vec::new() }
        };
        anyhow::ensure!(store.version <= 1, "設定檔版本較新，請更新程式後再開啟，以免覆寫資料");
        store.version = 1;
        fs::create_dir_all(&root)?;
        Ok(Self { path, store, root })
    }

    pub fn accounts(&self) -> &[AccountProfile] {
        &self.store.accounts
    }

    pub fn add_account(
        &mut self,
        label: impl Into<String>,
        drive_letter: char,
    ) -> Result<&AccountProfile> {
        let drive_letter = normalize_drive_letter(drive_letter)?;
        if self
            .store
            .accounts
            .iter()
            .any(|a| a.drive_letter == drive_letter)
        {
            anyhow::bail!("磁碟代號 {}: 已被其他帳號使用", drive_letter);
        }
        let label = label.into();
        anyhow::ensure!(!label.trim().is_empty(), "帳號名稱不可為空");
        anyhow::ensure!(label.chars().count() <= 80, "帳號名稱不可超過 80 個字元");
        let account = AccountProfile::new(label, drive_letter, &self.root)?;
        fs::create_dir_all(&account.cache_dir)?;
        fs::create_dir_all(&account.webview_profile_dir)?;
        self.store.accounts.push(account);
        self.save()?;
        Ok(self.store.accounts.last().expect("剛加入的帳號存在"))
    }

    pub fn remove_account(&mut self, id: Uuid) -> Result<bool> {
        let before = self.store.accounts.len();
        self.store.accounts.retain(|account| account.id != id);
        if before == self.store.accounts.len() {
            return Ok(false);
        }
        self.save()?;
        Ok(true)
    }

    /// Changes label and drive letter. The caller must unmount the account first.
    pub fn update_account(&mut self, id: Uuid, label: impl Into<String>, drive_letter: char) -> Result<()> {
        let drive_letter = normalize_drive_letter(drive_letter)?;
        let label = label.into();
        anyhow::ensure!(!label.trim().is_empty(), "帳號名稱不可為空");
        anyhow::ensure!(label.chars().count() <= 80, "帳號名稱不可超過 80 個字元");
        if self.store.accounts.iter().any(|a| a.id != id && a.drive_letter == drive_letter) {
            anyhow::bail!("磁碟代號 {}: 已被其他帳號使用", drive_letter);
        }
        let account = self.store.accounts.iter_mut().find(|a| a.id == id).context("找不到帳號")?;
        account.label = label;
        account.drive_letter = drive_letter;
        self.save()
    }

    pub fn save_account_session(&mut self, id: Uuid, session_json: &str) -> Result<()> {
        let account = self
            .store
            .accounts
            .iter_mut()
            .find(|a| a.id == id)
            .context("找不到帳號")?;
        account.save_session(session_json)?;
        self.save()
    }

    /// Forgets the stored login so the account shows as logged out again.
    /// The cached files on disk are deliberately kept.
    pub fn clear_account_session(&mut self, id: Uuid) -> Result<()> {
        let account = self
            .store
            .accounts
            .iter_mut()
            .find(|a| a.id == id)
            .context("找不到帳號")?;
        account.encrypted_session = None;
        self.save()
    }

    pub fn set_enabled(&mut self, id: Uuid, enabled: bool) -> Result<()> {
        let account = self
            .store
            .accounts
            .iter_mut()
            .find(|a| a.id == id)
            .context("找不到帳號")?;
        account.enabled = enabled;
        self.save()
    }

    pub fn save(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let json = serde_json::to_vec_pretty(&self.store)?;
        fs::write(&tmp, json)?;
        replace_config_file(&tmp, &self.path)?;
        Ok(())
    }
}


#[cfg(windows)]
fn replace_config_file(tmp: &Path, destination: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};
    let from: Vec<u16> = tmp.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = destination.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe { MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) }
        .context("更新帳號設定檔失敗")?;
    Ok(())
}

#[cfg(not(windows))]
fn replace_config_file(tmp: &Path, destination: &Path) -> Result<()> {
    fs::rename(tmp, destination).context("更新帳號設定檔失敗")
}

fn normalize_drive_letter(letter: char) -> Result<char> {
    let letter = letter.to_ascii_uppercase();
    if !('A'..='Z').contains(&letter) {
        anyhow::bail!("磁碟代號必須是 A 到 Z");
    }
    Ok(letter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiple_accounts_get_independent_drive_letters() {
        let root = std::env::temp_dir().join(format!("terabox-drive-test-{}", Uuid::new_v4()));
        let path = root.join("config").join("accounts.json");
        let mut manager = AccountManager::load_from(path, root.join("data")).unwrap();

        let first = manager.add_account("工作帳號", 't').unwrap().clone();
        let second = manager.add_account("備份帳號", 'u').unwrap().clone();

        assert_eq!(first.drive_letter, 'T');
        assert_eq!(second.drive_letter, 'U');
        assert_ne!(first.id, second.id);
        assert_ne!(first.cache_dir, second.cache_dir);
    }

    #[test]
    fn duplicate_drive_letter_is_rejected() {
        let root = std::env::temp_dir().join(format!("terabox-drive-test-{}", Uuid::new_v4()));
        let path = root.join("config").join("accounts.json");
        let mut manager = AccountManager::load_from(path, root.join("data")).unwrap();

        manager.add_account("第一個帳號", 'T').unwrap();
        let error = manager.add_account("第二個帳號", 't').unwrap_err();
        assert!(error.to_string().contains("已被其他帳號使用"));
    }
}
