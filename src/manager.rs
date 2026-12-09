//! Runs several account mounts inside one process (one thread per account) and
//! tracks their state, for the GUI and the background mode.

use crate::{accounts::AccountManager, mount, session::session_for_account};
use anyhow::{Context, Result};
use std::{
    collections::HashMap,
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
    thread::JoinHandle,
};
use uuid::Uuid;

static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// Remembers the latest drive-operation failure so the GUI can show it.
pub fn record_error(message: String) {
    *LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner()) = Some(message);
}

pub fn last_error() -> Option<String> {
    LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountStatus {
    Unmounted,
    Mounting,
    Mounted,
    Error(String),
}

struct Entry {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    status: Arc<Mutex<MountStatus>>,
}

#[derive(Clone)]
pub struct MountManager {
    accounts: Arc<Mutex<AccountManager>>,
    entries: Arc<Mutex<HashMap<Uuid, Entry>>>,
}

impl MountManager {
    pub fn new(accounts: Arc<Mutex<AccountManager>>) -> Self {
        Self { accounts, entries: Arc::new(Mutex::new(HashMap::new())) }
    }

    pub fn accounts(&self) -> &Arc<Mutex<AccountManager>> { &self.accounts }

    pub fn status(&self, id: Uuid) -> MountStatus {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .get(&id)
            .map(|entry| entry.status.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .unwrap_or(MountStatus::Unmounted)
    }

    pub fn is_active(&self, id: Uuid) -> bool {
        matches!(self.status(id), MountStatus::Mounting | MountStatus::Mounted)
    }

    pub fn mount(&self, id: Uuid) -> Result<()> {
        if self.is_active(id) {
            return Ok(());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(MountStatus::Mounting));
        let accounts = Arc::clone(&self.accounts);

        let thread_stop = Arc::clone(&stop);
        let thread_status = Arc::clone(&status);
        let thread = std::thread::Builder::new()
            .name(format!("mount-{id}"))
            .spawn(move || {
                let result = (|| -> Result<()> {
                    let (account, session) = {
                        let mut manager = accounts.lock().map_err(|_| anyhow::anyhow!("帳號設定鎖已中毒"))?;
                        let session = session_for_account(&mut manager, id)?;
                        let account = manager.accounts().iter().find(|a| a.id == id)
                            .context("找不到指定帳號")?.clone();
                        (account, session)
                    };
                    let app_root = crate::settings::root_for_session(&session)?;
                    let accounts_for_save = Arc::clone(&accounts);
                    let persist: mount::SessionPersister = Arc::new(move |session| {
                        let serialized = serde_json::to_string(session)?;
                        accounts_for_save
                            .lock()
                            .map_err(|_| anyhow::anyhow!("帳號設定鎖已中毒，無法保存更新後的 Token"))?
                            .save_account_session(id, &serialized)
                    });
                    let ready_status = Arc::clone(&thread_status);
                    mount::mount_account_until(
                        session,
                        &app_root,
                        &account.cache_dir,
                        &account.label,
                        account.drive_letter,
                        persist,
                        Arc::clone(&thread_stop),
                        Box::new(move || {
                            *ready_status.lock().unwrap_or_else(|e| e.into_inner()) = MountStatus::Mounted;
                        }),
                    )
                })();
                let mut guard = thread_status.lock().unwrap_or_else(|e| e.into_inner());
                *guard = match result {
                    Ok(()) => MountStatus::Unmounted,
                    Err(error) => {
                        tracing::error!("掛載失敗：{error:#}");
                        MountStatus::Error(format!("{error:#}"))
                    }
                };
            })
            .context("建立掛載執行緒失敗")?;

        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.insert(id, Entry { stop, thread: Some(thread), status });
        Ok(())
    }

    /// Requests unmount and waits for the mount thread to finish (WinFsp stops
    /// its dispatcher first, so this can take a moment).
    pub fn unmount(&self, id: Uuid) {
        let entry = self.entries.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        if let Some(mut entry) = entry {
            entry.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = entry.thread.take() {
                let _ = thread.join();
            }
        }
    }

    pub fn unmount_all(&self) {
        let ids: Vec<Uuid> = self.entries.lock().unwrap_or_else(|e| e.into_inner()).keys().copied().collect();
        for id in ids {
            self.unmount(id);
        }
    }

    /// Mounts every enabled account that already has a saved login.
    /// Returns (mounted ids, failures as "label: reason").
    pub fn mount_all_enabled(&self) -> Vec<(String, Result<()>)> {
        let targets: Vec<(Uuid, String)> = {
            let manager = self.accounts.lock().unwrap_or_else(|e| e.into_inner());
            manager.accounts().iter()
                .filter(|a| a.enabled && a.encrypted_session.is_some())
                .map(|a| (a.id, a.label.clone()))
                .collect()
        };
        targets.into_iter().map(|(id, label)| (label, self.mount(id))).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_account_reports_error_and_unmounted_default() {
        let root = std::env::temp_dir().join(format!("terabox-manager-test-{}", Uuid::new_v4()));
        let accounts = AccountManager::load_from(root.join("accounts.json"), root.join("data")).unwrap();
        let mounts = MountManager::new(Arc::new(Mutex::new(accounts)));
        let id = Uuid::new_v4();
        assert_eq!(mounts.status(id), MountStatus::Unmounted);

        // The cloud root now depends on the login type, so it is checked inside
        // the mount thread; an unknown account must surface as an Error status.
        mounts.mount(id).unwrap();
        for _ in 0..40 {
            if matches!(mounts.status(id), MountStatus::Error(_)) { break; }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        match mounts.status(id) {
            MountStatus::Error(message) => assert!(message.contains("找不到指定帳號")),
            other => panic!("unexpected status {other:?}"),
        }
        mounts.unmount(id);
        assert_eq!(mounts.status(id), MountStatus::Unmounted);
    }
}
