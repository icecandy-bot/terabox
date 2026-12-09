//! Windows "start with Windows" (per-user Run key) and single-instance guard.

use anyhow::Result;

#[cfg(windows)]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const VALUE_NAME: &str = "TeraBoxDriveManager";

#[cfg(windows)]
pub fn is_autostart_enabled() -> bool {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(RUN_KEY)
        .and_then(|key| key.get_value::<String, _>(VALUE_NAME))
        .is_ok()
}

/// Registers the current executable to start at logon with `--background`
/// (hidden window, tray icon only, accounts auto-mounted).
#[cfg(windows)]
pub fn set_autostart(enabled: bool) -> Result<()> {
    use anyhow::Context;
    use winreg::{enums::{HKEY_CURRENT_USER, KEY_SET_VALUE}, RegKey};
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
        .context("開啟登錄檔 Run 機碼失敗")?;
    if enabled {
        let exe = std::env::current_exe().context("取得執行檔路徑失敗")?;
        key.set_value(VALUE_NAME, &format!("\"{}\" --background", exe.display()))
            .context("寫入開機自動啟動失敗")?;
    } else {
        match key.delete_value(VALUE_NAME) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("移除開機自動啟動失敗"),
        }
    }
    Ok(())
}

/// The single-instance mutex handle, stored as a raw address. It is
/// kept here (never closed) so the mutex lives as long as the process; a
/// second copy must not be able to start alongside this one. `HANDLE`
/// itself cannot live in a static — it wraps a raw pointer and is
/// neither `Send` nor `Sync` — so only its address is stored; the value
/// is never read back, the static only exists to hold it. (`HANDLE` is
/// also `Copy`, so the old `std::mem::forget(handle)` did nothing and
/// only earned a compiler warning.)
#[cfg(windows)]
static SINGLE_INSTANCE_MUTEX: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

/// Returns false when another copy of the manager is already running.
#[cfg(windows)]
pub fn acquire_single_instance() -> bool {
    use windows::{core::w, Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS}, Win32::System::Threading::CreateMutexW};
    unsafe {
        match CreateMutexW(None, true, w!("Local\\TeraBoxDriveManagerSingleton")) {
            Ok(handle) => {
                let _ = SINGLE_INSTANCE_MUTEX.set(handle.0 as usize);
                GetLastError() != ERROR_ALREADY_EXISTS
            }
            Err(_) => true,
        }
    }
}

#[cfg(not(windows))]
pub fn is_autostart_enabled() -> bool { false }
#[cfg(not(windows))]
pub fn set_autostart(_: bool) -> Result<()> { anyhow::bail!("開機自動啟動只支援 Windows") }
#[cfg(not(windows))]
pub fn acquire_single_instance() -> bool { true }

/// Path of the "show the running window" signal file. A second copy of the
/// manager writes it (then exits) instead of silently doing nothing while
/// the first copy sits hidden in the tray.
pub fn show_signal_path() -> Option<std::path::PathBuf> {
    directories::ProjectDirs::from("tw", "EricHu", "TeraBoxDrive")
        .map(|dirs| dirs.data_dir().join("show-window"))
}

/// Ask the already-running copy (if any) to show its window.
pub fn signal_existing_instance() {
    if let Some(path) = show_signal_path() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&path, b"show");
    }
}
