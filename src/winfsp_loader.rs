//! Finds an installed WinFsp and loads its DLL into this process *before*
//! `winfsp_init()` runs. The `winfsp` crate only searches the system install
//! location when built with its `system` feature (which also changes how the
//! headers are found at build time); loading the DLL ourselves first makes
//! its by-name `LoadLibrary("winfsp-x64.dll")` succeed without that feature.

/// Returns the DLL path that was loaded, or a human-readable reason why not.
#[cfg(windows)]
pub fn preload() -> Result<std::path::PathBuf, String> {
    use winreg::{enums::{HKEY_LOCAL_MACHINE, KEY_READ}, RegKey};
    use windows::{core::HSTRING, Win32::System::LibraryLoader::LoadLibraryW};

    let dll_name = if cfg!(target_arch = "aarch64") { "winfsp-a64.dll" } else { "winfsp-x64.dll" };
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let install_dir: String = [r"SOFTWARE\WOW6432Node\WinFsp", r"SOFTWARE\WinFsp"]
        .iter()
        .find_map(|key| hklm.open_subkey_with_flags(key, KEY_READ).ok()?.get_value::<String, _>("InstallDir").ok())
        .ok_or_else(|| "登錄檔中找不到 WinFsp 的安裝位置（HKLM\\SOFTWARE\\WOW6432Node\\WinFsp\\InstallDir）。請確認已安裝 WinFsp，且安裝時有勾選 Core".to_string())?;

    let dll = std::path::Path::new(&install_dir).join("bin").join(dll_name);
    if !dll.exists() {
        return Err(format!("登錄檔指向 {}，但找不到 {}。請重新安裝 WinFsp 並勾選 Core", install_dir, dll.display()));
    }
    unsafe { LoadLibraryW(&HSTRING::from(dll.as_os_str())) }
        .map_err(|error| format!("找到 {}，但載入失敗：{error}（若程式是 32 位元或 WinFsp 檔案損毀會發生這種情況）", dll.display()))?;
    Ok(dll)
}

#[cfg(not(windows))]
pub fn preload() -> Result<std::path::PathBuf, String> {
    Err("只支援 Windows".to_string())
}
