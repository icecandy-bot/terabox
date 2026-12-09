use crate::{accounts::AccountManager, oauth};
use anyhow::{Context, Result};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// Loads an account's stored session and refreshes it when it is within five
/// minutes of expiry. Refresh tokens are single-use, so the rotated pair is
/// persisted (DPAPI-encrypted) before any further network request.
pub fn session_for_account(manager: &mut AccountManager, id: Uuid) -> Result<oauth::StoredSession> {
    let account = manager.accounts().iter().find(|a| a.id == id)
        .context("找不到指定帳號")?.clone();
    anyhow::ensure!(account.enabled, "此帳號已停用，請先啟用");
    let raw = account.load_session()?.context("此帳號尚未登入，請先登入")?;
    let mut session: oauth::StoredSession = serde_json::from_str(&raw)
        .context("已儲存的 Session 格式錯誤，請重新登入")?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let expires_at = session.obtained_at.saturating_add(session.expires_in);
    if session.cookie.is_none() && expires_at <= now.saturating_add(300) {
        let oauth_config = oauth::OAuthConfig::from_env()?;
        if oauth::refresh_if_needed(&oauth_config, &mut session)? {
            manager.save_account_session(id, &serde_json::to_string(&session)?)?;
            if let Err(error) = oauth::update_token_info(&mut session) {
                tracing::warn!("新 Token 已保存，但更新 API 網域資訊失敗：{error}");
            } else {
                manager.save_account_session(id, &serde_json::to_string(&session)?)?;
            }
        }
    }
    Ok(session)
}
