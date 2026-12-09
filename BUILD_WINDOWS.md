# Windows x64 編譯與使用

## 建置需求

- Windows 10/11 x64
- Rust stable MSVC toolchain
- Visual Studio Build Tools（Desktop development with C++）
- WinFsp Runtime（掛載磁碟必須安裝；本專案不會把 WinFsp Runtime 靜態包進 EXE）

## GitHub Actions

1. 將此專案的內容放到 GitHub repository 根目錄（不要多包一層資料夾）。
2. 推送到 `main` / `master`，或在 Actions 手動執行 `Build Windows EXE`。
3. 完成後下載 `terabox-drive-agent-windows-x64` Artifact。

## 本機編譯

```powershell
rustup default stable-x86_64-pc-windows-msvc
cargo test --target x86_64-pc-windows-msvc
cargo build --release --target x86_64-pc-windows-msvc
```

輸出位置：`target\x86_64-pc-windows-msvc\release\terabox-drive-agent.exe`

## 掛載與檔案操作

在設定 OAuth 憑證與 `TERABOX_APP_ROOT` 後，先執行 `auth <UUID>`，再執行：

```powershell
.\target\x86_64-pc-windows-msvc\release\terabox-drive-agent.exe mount <UUID>
```

v0.8.0 的 WinFsp 掛載支援目錄列舉、檔案讀取、新檔案建立、檔案寫入／截斷、flush 時上傳、刪除、重新命名（含跨資料夾移動），以及 Cookie 登入的資料夾建立。首次開啟檔案會完整下載到帳號 cache，大型檔案會暫時佔用相同數量的本機空間。寫入時會先修改本機 `.upload` 暫存檔，再於 flush 時透過 TeraBox 分片上傳。若上傳失敗，暫存檔會保留並在 log 顯示路徑；目前沒有自動復原命令。

OAuth 登入的資料夾建立仍不支援（官方 Open Platform 沒有該端點）；Cookie 登入可以建立。跨資料夾移動在 v0.8.0 已支援（檔案總管拖曳或 CLI `remote-move`）。遠端覆寫前會比較檔案 ID、大小、修改時間及可用 MD5，若檢查到變更會取消；此檢查不是與遠端覆寫合併的原子操作。

每個程序掛載一個帳號。若要使用多個帳號，請分別啟動各帳號的 `mount` 程序，並確保每個設定使用不同的磁碟代號。按 Ctrl+C 卸載。

## 重要限制與驗證

- TeraBox Open Platform 憑證與 API 權限必須由使用者自己的應用程式提供；不要把秘密值放進原始碼或公開 repository。
- 所有雲端路徑都限制在此 TeraBox 應用程式分配的 `/From: Other Device/` 子目錄內。
- 真實 TeraBox 帳號端到端 API 操作、Windows 10/11 實機掛載及大檔案壓力測試尚未完成。
- 邏輯測試已在 Linux 用 `cargo test --no-default-features` 驗證（35 個單元測試通過，含空檔、秒傳、字串 errno、filemanager 格式的回歸測試）；Windows EXE 仍需在 Windows（MSVC + WinFsp SDK）或 GitHub Actions 編譯，因為 `winfsp-sys` 只支援 MSVC，無法從 Linux 交叉編譯。
- WinFsp Rust crate 套件授權標示為 GPL-3.0；公開散布專案或 EXE 前，請確認相依套件及整體散布的授權義務。

官方文件：<https://www.terabox.com/integrations/docs/taiwan>
WinFsp Rust API：<https://docs.rs/winfsp/latest/winfsp/>
