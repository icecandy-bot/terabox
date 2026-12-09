use anyhow::{Context, Result};
use std::{env, path::Path};
use terabox_drive_agent::{accounts::AccountManager, session::session_for_account};
use uuid::Uuid;

fn usage() {
    println!(
        "TeraBox Drive Agent\n\n指令：\n  list\n  add <label> <drive-letter>\n  show <uuid>\n  remove <uuid>\n  disable <uuid>\n  enable <uuid>\n  logout <uuid>  （清除本機登入資料，雲端檔案保留）\n  doctor\n  auth <uuid>\n  login-cookie <uuid> <cookie>  （網頁 Cookie 登入，免開放平台憑證）\n  remote-list <uuid> [相對路徑]\n  download <uuid> <雲端相對路徑> <本機目的路徑>\n  upload <uuid> <本機檔案路徑> <雲端相對路徑>\n  remote-delete <uuid> <雲端相對路徑>\n  remote-mkdir <uuid> <雲端相對路徑>  （建立資料夾；Cookie 登入才支援）\n  remote-rename <uuid> <雲端相對路徑> <新檔名>\n  remote-copy <uuid> <雲端相對路徑> <目標資料夾相對路徑>\n  remote-move <uuid> <雲端相對路徑> <目標資料夾相對路徑>\n  mount <uuid>  （可讀寫掛載；Ctrl+C 卸載）\n\nOAuth 需要設定 TERABOX_CLIENT_ID、TERABOX_CLIENT_SECRET、TERABOX_PRIVATE_SECRET。\n遠端檔案操作需要設定 TERABOX_APP_ROOT（TeraBox 開放平台分配給此應用程式的目錄）。"
    );
}

fn parse_id(args: &mut impl Iterator<Item = String>) -> Result<Uuid> {
    args.next()
        .context("缺少 UUID")?
        .parse()
        .context("UUID 格式錯誤")
}

fn confirm_remote_delete(path: &str) -> Result<()> {
    use std::io::{self, Write};
    println!("即將永久刪除 TeraBox 雲端項目：{path}");
    print!("請輸入 DELETE 確認：");
    io::stdout().flush()?;
    let mut confirmation = String::new();
    io::stdin().read_line(&mut confirmation)?;
    anyhow::ensure!(confirmation.trim() == "DELETE", "未輸入 DELETE，已取消刪除");
    Ok(())
}

fn main() -> Result<()> {
    tracing_subscriber::fmt().with_env_filter("info").init();
    if let Ok(settings) = terabox_drive_agent::settings::Settings::load() {
        settings.apply_stored();
    }
    let mut manager = AccountManager::load_default()?;
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("list") => {
            if manager.accounts().is_empty() {
                println!("目前沒有帳號。使用 add <帳號名稱> <磁碟代號> 新增。\n");
            }
            for account in manager.accounts() {
                println!(
                    "{}  {}  {}:  {}",
                    account.id,
                    account.label,
                    account.drive_letter,
                    if account.enabled { "已啟用" } else { "已停用" }
                );
            }
        }
        Some("add") => {
            let label = args.next().context("缺少帳號名稱")?;
            let letter = args
                .next()
                .context("缺少磁碟代號")?;
            anyhow::ensure!(letter.chars().count() == 1, "磁碟代號必須是一個英文字母");
            let account = manager.add_account(label, letter.chars().next().unwrap())?;
            println!("已建立帳號設定：{} {}:", account.id, account.drive_letter);
            println!("注意：這只會建立帳號設定，不代表已登入 TeraBox。");
        }
        Some("show") => {
            let id = parse_id(&mut args)?;
            let account = manager.accounts().iter().find(|a| a.id == id)
                .context("找不到指定帳號")?;
            println!("帳號：{}\nUUID：{}\n磁碟：{}:\n狀態：{}\n快取：{}\nWebView 設定：{}\nSession：{}",
                account.label, account.id, account.drive_letter,
                if account.enabled { "已啟用" } else { "已停用" },
                account.cache_dir.display(), account.webview_profile_dir.display(),
                if account.encrypted_session.is_some() { "已儲存（DPAPI 加密）" } else { "尚未登入" });
        }
        Some("remove") => {
            let id = parse_id(&mut args)?;
            anyhow::ensure!(manager.remove_account(id)?, "找不到指定帳號");
            println!("已移除帳號設定。帳號資料目錄保留，避免意外刪除快取或登入資料。");
        }
        Some(command @ ("disable" | "enable")) => {
            let enabled = command == "enable";
            let id = parse_id(&mut args)?;
            manager.set_enabled(id, enabled)?;
            println!("帳號已{}。", if enabled { "啟用" } else { "停用" });
        }
        Some("logout") => {
            let id = parse_id(&mut args)?;
            manager.clear_account_session(id)?;
            println!("已清除此帳號的登入資料（雲端檔案與本機快取保留）。");
        }
        Some("doctor") => doctor(),
        Some("auth") => {
            let id = parse_id(&mut args)?;
            let account = manager.accounts().iter().find(|a| a.id == id)
                .context("找不到指定帳號")?.clone();
            anyhow::ensure!(account.enabled, "此帳號已停用，請先執行 enable <uuid>");
            let config = terabox_drive_agent::oauth::OAuthConfig::from_env()?;
            let qr_path = account.webview_profile_dir.join("terabox-auth-qr.png");
            let session = terabox_drive_agent::oauth::authorize_device(&config, &qr_path)?;
            let session_json = serde_json::to_string(&session)?;
            manager.save_account_session(id, &session_json)?;
            println!("TeraBox 授權成功，Session 已使用 Windows DPAPI 加密儲存。使用者 ID：{}", session.user_id.as_deref().unwrap_or("未提供"));
        }
        Some("login-cookie") => {
            // Unofficial web login for people without Open Platform credentials.
            let id = parse_id(&mut args)?;
            let cookie = terabox_drive_agent::webapi::normalize_cookie(&args.next().context("缺少 Cookie（ndus 的值或完整 Cookie 標頭，請用引號包起來）")?)?;
            let session = terabox_drive_agent::oauth::StoredSession::from_cookie(cookie, terabox_drive_agent::webapi::DEFAULT_HOST);
            let (total, used) = terabox_drive_agent::webapi::verify_cookie(&session)?;
            manager.save_account_session(id, &serde_json::to_string(&session)?)?;
            if total > 0 {
                println!("Cookie 登入成功。雲端容量：已用 {used} / 共 {total} bytes");
            } else {
                println!("Cookie 登入成功（暫時讀不到雲端容量，不影響使用）。");
            }
        }
        Some("remote-list") => {
            let id = parse_id(&mut args)?;
            let session = session_for_account(&mut manager, id)?;
            let app_root = terabox_drive_agent::settings::root_for_session(&session)?;
            let relative = args.next().unwrap_or_default();
            let entries = terabox_drive_agent::provider::list_remote_directory(&session, &app_root, &relative)?;
            if entries.is_empty() { println!("此目錄沒有檔案。"); }
            println!("共找到 {} 個項目。", entries.len());
            for entry in entries {
                println!("{}  {:>12}  {}  {}", if entry.is_dir { "[資料夾]" } else { "[檔案]" }, entry.size, entry.name,
                    entry.fs_id.map(|id| format!("(ID: {id})")).unwrap_or_default());
            }
        }
        Some("download") => {
            let id = parse_id(&mut args)?;
            let remote_path = args.next().context("缺少雲端相對路徑")?;
            let local_path = args.next().context("缺少本機目的路徑")?;
            let session = session_for_account(&mut manager, id)?;
            let app_root = terabox_drive_agent::settings::root_for_session(&session)?;
            let is_dir = terabox_drive_agent::provider::list_remote_directory(&session, &app_root, &remote_path)
                .map(|_| true)
                .unwrap_or(false);
            if is_dir {
                let (files, bytes) = terabox_drive_agent::provider::download_directory_to(
                    &session, &app_root, &remote_path, Path::new(&local_path)
                )?;
                println!("下載資料夾完成：{files} 個檔案，{bytes} bytes → {local_path}");
            } else {
                let bytes = terabox_drive_agent::provider::download_file_to(
                    &session, &app_root, &remote_path, Path::new(&local_path)
                )?;
                println!("下載完成：{bytes} bytes → {local_path}");
            }
        }
        Some("upload") => {
            let id = parse_id(&mut args)?;
            let local_path = args.next().context("缺少本機來源路徑")?;
            let remote_path = args.next().context("缺少雲端相對目的路徑")?;
            let session = session_for_account(&mut manager, id)?;
            let app_root = terabox_drive_agent::settings::root_for_session(&session)?;
            if Path::new(&local_path).is_dir() {
                let (files, bytes) = terabox_drive_agent::provider::upload_directory_from(
                    &session, &app_root, Path::new(&local_path), &remote_path
                )?;
                println!("上傳資料夾完成：{files} 個檔案，{bytes} bytes → {remote_path}");
            } else {
                let bytes = terabox_drive_agent::provider::upload_file_from(
                    &session, &app_root, Path::new(&local_path), &remote_path
                )?;
                println!("上傳完成：{bytes} bytes → {remote_path}（已在雲端確認出現）");
            }
        }
        Some("remote-mkdir") => {
            let id = parse_id(&mut args)?;
            let remote_path = args.next().context("缺少雲端相對路徑")?;
            let session = session_for_account(&mut manager, id)?;
            let app_root = terabox_drive_agent::settings::root_for_session(&session)?;
            terabox_drive_agent::provider::create_remote_directory(&session, &app_root, &remote_path)?;
            println!("已建立雲端資料夾：{}", remote_path);
        }
        Some("remote-delete") => {
            let id = parse_id(&mut args)?;
            let remote_path = args.next().context("缺少雲端相對路徑")?;
            confirm_remote_delete(&remote_path)?;
            let session = session_for_account(&mut manager, id)?;
            let app_root = terabox_drive_agent::settings::root_for_session(&session)?;
            terabox_drive_agent::provider::delete_remote_path(&session, &app_root, &remote_path)?;
            println!("已刪除雲端項目：{}", remote_path);
        }
        Some("remote-rename") => {
            let id = parse_id(&mut args)?;
            let remote_path = args.next().context("缺少雲端相對路徑")?;
            let new_name = args.next().context("缺少新檔名")?;
            let session = session_for_account(&mut manager, id)?;
            let app_root = terabox_drive_agent::settings::root_for_session(&session)?;
            terabox_drive_agent::provider::rename_remote_path(&session, &app_root, &remote_path, &new_name)?;
            println!("已重新命名：{} → {}", remote_path, new_name);
        }
        Some("remote-copy") => {
            let id = parse_id(&mut args)?;
            let remote_path = args.next().context("缺少雲端來源相對路徑")?;
            let destination_dir = args.next().context("缺少雲端目標資料夾相對路徑")?;
            let session = session_for_account(&mut manager, id)?;
            let app_root = terabox_drive_agent::settings::root_for_session(&session)?;
            terabox_drive_agent::provider::copy_remote_path(&session, &app_root, &remote_path, &destination_dir)?;
            println!("已複製雲端項目：{} → {}", remote_path, destination_dir);
        }
        Some("remote-move") => {
            let id = parse_id(&mut args)?;
            let remote_path = args.next().context("缺少雲端來源相對路徑")?;
            let destination_dir = args.next().context("缺少雲端目標資料夾相對路徑")?;
            let session = session_for_account(&mut manager, id)?;
            let app_root = terabox_drive_agent::settings::root_for_session(&session)?;
            terabox_drive_agent::provider::move_remote_path(&session, &app_root, &remote_path, &destination_dir)?;
            println!("已移動雲端項目：{} → {}", remote_path, destination_dir);
        }
        Some("mount") => {
            let id = parse_id(&mut args)?;
            let account = manager.accounts().iter().find(|a| a.id == id)
                .context("找不到指定帳號")?.clone();
            anyhow::ensure!(account.enabled, "此帳號已停用，請先執行 enable <uuid>");
            let session = session_for_account(&mut manager, id)?;
            let app_root = terabox_drive_agent::settings::root_for_session(&session)?;
            // Keep an account manager handle alive while WinFsp is mounted so a
            // rotated one-time refresh token can be DPAPI-encrypted and persisted.
            let manager = std::sync::Arc::new(std::sync::Mutex::new(manager));
            let manager_for_save = std::sync::Arc::clone(&manager);
            let persist_session: terabox_drive_agent::mount::SessionPersister =
                std::sync::Arc::new(move |session| {
                    let serialized = serde_json::to_string(session)?;
                    manager_for_save
                        .lock()
                        .map_err(|_| anyhow::anyhow!("帳號設定鎖已中毒，無法保存更新後的 Token"))?
                        .save_account_session(id, &serialized)
                });
            terabox_drive_agent::mount::mount_account(
                session,
                &app_root,
                &account.cache_dir,
                &account.label,
                account.drive_letter,
                persist_session,
            )?;
        }
        _ => usage(),
    }
    Ok(())
}

fn doctor() {
    println!("TeraBox Drive Agent 環境檢查\n");
    println!("作業系統：{}", env::consts::OS);
    println!("架構：{}", env::consts::ARCH);
    #[cfg(windows)]
    {
        let candidates = [
            env::var("ProgramFiles(x86)").ok().map(|p| Path::new(&p).join("WinFsp")),
            env::var("ProgramFiles").ok().map(|p| Path::new(&p).join("WinFsp")),
        ];
        let installed = candidates.into_iter().flatten().any(|p| p.exists());
        println!("WinFsp：{}", if installed { "找到安裝目錄" } else { "未找到常見安裝目錄；請安裝 WinFsp Runtime" });
    }
    #[cfg(not(windows))]
    println!("WinFsp：只有 Windows 版本能掛載磁碟");
    let oauth_ready = ["TERABOX_CLIENT_ID", "TERABOX_CLIENT_SECRET", "TERABOX_PRIVATE_SECRET"]
        .iter().all(|key| terabox_drive_agent::settings::var(key).is_some());
    println!("TeraBox OAuth 憑證：{}", if oauth_ready { "已設定（不顯示秘密值）" } else { "未完整設定" });
    println!("TeraBox APP 根目錄：{}", if terabox_drive_agent::settings::var("TERABOX_APP_ROOT").ok_or(env::VarError::NotPresent).is_ok() { "已設定" } else { "未設定" });
    println!("雲端列表：支援自動分頁；下載／分片上傳／刪除／重新命名／移動：已加入，並在操作後向雲端確認真的生效；WinFsp：可讀寫掛載，支援跨資料夾移動，Cookie 登入可建立資料夾；剛建立未上傳的檔案會先顯示在本機覆蓋層，不會再被檔案總管判定為不存在");
}
