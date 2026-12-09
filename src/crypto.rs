#[cfg(not(windows))]
use anyhow::Result;

#[cfg(windows)]
mod windows_dpapi {
    use anyhow::{Context, Result};
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB};

    pub fn protect_text(value: &str) -> Result<String> {
        let mut input = CRYPT_INTEGER_BLOB {
            cbData: value.len() as u32,
            pbData: value.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        unsafe { CryptProtectData(&mut input, None, None, None, None, 0, &mut output) }
            .context("Windows DPAPI 加密失敗")?;
        let bytes =
            unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
        unsafe {
            let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
        }
        Ok(STANDARD.encode(bytes))
    }

    pub fn unprotect_text(value: &str) -> Result<String> {
        let bytes = STANDARD
            .decode(value)
            .context("session 加密資料不是有效 Base64")?;
        let mut input = CRYPT_INTEGER_BLOB {
            cbData: bytes.len() as u32,
            pbData: bytes.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        unsafe { CryptUnprotectData(&mut input, None, None, None, None, 0, &mut output) }
            .context("Windows DPAPI 解密失敗")?;
        let plain =
            unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
        unsafe {
            let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
        }
        String::from_utf8(plain).context("session 內容不是 UTF-8")
    }
}

#[cfg(windows)]
pub use windows_dpapi::{protect_text, unprotect_text};

#[cfg(not(windows))]
pub fn protect_text(_: &str) -> Result<String> {
    anyhow::bail!("帳號 session 加密只能在 Windows 目標上使用 DPAPI")
}

#[cfg(not(windows))]
pub fn unprotect_text(_: &str) -> Result<String> {
    anyhow::bail!("帳號 session 解密只能在 Windows 目標上使用 DPAPI")
}
