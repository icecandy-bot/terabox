use crate::oauth::StoredSession;
use anyhow::Result;
use std::{
    path::Path,
    sync::{atomic::AtomicBool, Arc},
};

pub type SessionPersister = Arc<dyn Fn(&StoredSession) -> Result<()> + Send + Sync + 'static>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriveLetter(pub char);

impl DriveLetter {
    pub fn new(letter: char) -> Result<Self> {
        let normalized = letter.to_ascii_uppercase();
        anyhow::ensure!(normalized.is_ascii_alphabetic(), "磁碟代號必須是 A-Z 英文字母");
        Ok(Self(normalized))
    }

    pub fn mount_point(self) -> String {
        format!("{}:", self.0.to_ascii_uppercase())
    }
}

/// Mounts one account as a Windows drive and blocks until Ctrl+C (CLI use).
/// On non-Windows systems this returns a clear error rather than pretending
/// that a mount was created.
pub fn mount_account(
    session: StoredSession,
    app_root: &str,
    cache_dir: &Path,
    label: &str,
    drive_letter: char,
    persist_session: SessionPersister,
) -> Result<()> {
    let drive = DriveLetter::new(drive_letter)?;

    #[cfg(all(windows, feature = "mount"))]
    {
        crate::winfsp_fs::run_mount(
            session,
            app_root.to_string(),
            cache_dir,
            label.to_string(),
            drive.0,
            persist_session,
        )
    }

    #[cfg(not(all(windows, feature = "mount")))]
    {
        let _ = (session, app_root, cache_dir, label, drive, persist_session);
        anyhow::bail!("TeraBox 虛擬磁碟只能在 Windows 上掛載；此版本不會在其他系統建立假磁碟")
    }
}

/// Mounts one account and blocks until `stop` becomes true (GUI / background
/// use, several accounts in one process). `on_mounted` runs once the drive
/// letter is live.
pub fn mount_account_until(
    session: StoredSession,
    app_root: &str,
    cache_dir: &Path,
    label: &str,
    drive_letter: char,
    persist_session: SessionPersister,
    stop: Arc<AtomicBool>,
    on_mounted: Box<dyn FnOnce() + Send>,
) -> Result<()> {
    let drive = DriveLetter::new(drive_letter)?;

    #[cfg(all(windows, feature = "mount"))]
    {
        crate::winfsp_fs::run_mount_until(
            session,
            app_root.to_string(),
            cache_dir,
            label.to_string(),
            drive.0,
            persist_session,
            stop,
            on_mounted,
        )
    }

    #[cfg(not(all(windows, feature = "mount")))]
    {
        let _ = (session, app_root, cache_dir, label, drive, persist_session, stop, on_mounted);
        anyhow::bail!("TeraBox 虛擬磁碟只能在 Windows 上掛載；此版本不會在其他系統建立假磁碟")
    }
}
