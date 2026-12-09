# TeraBox Drive Agent

Rust / Windows 多帳號 TeraBox 虛擬磁碟（v0.9.5）。

## 取得可執行檔

**方式一：一鍵建置（建議）**：在 Windows 上雙擊 `build-release.cmd`（或執行
`powershell -ExecutionPolicy Bypass -File .\build-release.ps1`）。建置完成後會得到
`TeraBoxDriveAgent-windows-x64-v0.9.5.zip`，內含 `terabox-drive-manager.exe`、
`terabox-drive-agent.exe`、文件與**完整原始碼**。

**方式二：GitHub Actions**：把專案 push 上 GitHub，`Build Windows EXE` 工作流程會自動
建置並在 Artifacts 提供同一個 zip。

**建置需求**：Rust stable（MSVC toolchain）、Visual Studio Build Tools（C++ 桌面開發）、
WinFsp Runtime（<https://winfsp.dev>；`winfsp` crate 建置時要連結它，執行掛載也需要）。
掛載功能只能在 Windows 上編譯：`winfsp-sys` 只支援 MSVC 目標，無法從 Linux/macOS 交叉編譯。

## 本版功能

- 多帳號設定與 UUID；每個帳號使用獨立磁碟代號、快取與登入資料目錄。
- 圖形介面（v0.9.5 雙欄版面）：左邊帳號卡片（磁碟代號、雲端資料夾、**容量進度條**、可複製的錯誤訊息、一鍵「登出」、`↻ 容量` 重新查詢），右邊**雲端檔案瀏覽器**（資料夾優先排序、搜尋、雙擊進資料夾、上一層），不用開檔案總管就能上傳／下載／刪除／改名／新增資料夾；把本機檔案拖進視窗就能上傳；底部有操作記錄面板。標題列顯示帳號／已登入／已掛載統計。
- Windows DPAPI session 加密。
- CLI：`list`、`add`、`show`、`remove`、`enable`、`disable`、`doctor`、`auth`、`remote-list`、`download`、`upload`、`remote-delete`、`remote-rename`、`remote-copy`、`remote-move`、`mount`。
- TeraBox Open Platform device-code OAuth、tokeninfo 網域查詢與 Refresh Token 輪替保存。
- 雲端檔案列表分頁查詢（每頁 100 筆，最多 1000 頁）。
- 單檔下載：先查 `filemetas`，依官方格式組合 `target`，再以 `fs_id` 呼叫官方 `/openapi/api/download` 取得 `dlink`；僅接受 HTTPS `terabox.com` 網域並附加 access token，串流至暫存檔並核對大小後才移至目的地，不覆寫既有檔案。
- 分片上傳：`precreate` → `superfile2` → `create`，逐片 MD5 驗證，並拒絕同名覆寫。
- 雲端單項複製、刪除、重新命名及移動；刪除前要求輸入 `DELETE`。**所有寫入操作（上傳、建立、刪除、改名、複製、移動）完成後都會向雲端回查確認真的生效**，不再只憑 `errno 0` 就報成功；空檔案（0-byte）與秒傳（內容已存在）也不會再靜默消失。
- **WinFsp 虛擬磁碟**：目錄列舉、檔案開啟／讀取、檔案建立／寫入／覆寫／刪除、重新命名（含跨資料夾移動）、Volume 容量資訊，以及 Ctrl+C 卸載。新檔案與變更內容在 flush 時上傳。刪除失敗會顯示在帳號卡片，檔案會立刻重現，不會假裝刪掉了。
- Windows x64 GitHub Actions Release 編譯流程。

## WinFsp 掛載目前的行為（請先閱讀）

掛載支援檔案建立、讀寫、覆寫、刪除，以及同一雲端資料夾內的重新命名。檔案內容先寫入每個帳號獨立的本機暫存檔，WinFsp flush 時再透過 TeraBox 分片上傳；更新既有檔案使用官方文件記載的 `rtype=3` 覆寫模式，新檔案使用 `rtype=1`，避免無意間覆蓋既有項目。覆寫前會重新比對雲端檔案的 `fs_id`、大小、修改時間及可取得的 MD5；偵測到遠端版本不同時會取消上傳。此檢查能降低並行修改造成的覆蓋風險，但 TeraBox API 沒有提供條件式版本提交，因此不能保證消除檢查與提交之間的競爭狀況。

**建立資料夾仍未支援。** TeraBox 公開 Open Platform 文件目前列出 filemanager 的 copy、move、rename、delete，檔案上傳的 create API 文件描述的是檔案碎片合併，沒有明確列出建立目錄的請求參數。因此檔案總管建立資料夾會明確回報不支援，不會只在本機建立一個假資料夾。

首次開啟檔案時會先完整下載至帳號 cache，再透過本機暫存檔回應 Windows 讀取。大型檔案需要足夠本機空間。寫入時會另建 `.upload` 暫存檔；上傳失敗時會保留該檔案並在 log 記錄本機暫存路徑與雲端目的路徑。這版尚未提供自動復原命令，請先複製保留該暫存檔，再以 CLI `upload` 手動重試。

掛載期間會每 20 秒檢查 Token，距離過期 5 分鐘內才觸發刷新。TeraBox Refresh Token 可能一次性輪替，程式會先使用 DPAPI 加密保存新 Token，再更新 API／上傳網域資訊。每次執行 `mount` 前也會檢查是否接近過期。

掛載成功後，該帳號設定的磁碟代號會出現在檔案總管。按 `Ctrl+C` 可卸載該磁碟。每次執行 `mount` 會掛載一個帳號；多帳號請分別啟動多個程式程序，並確保每個帳號的磁碟代號不同。

CLI 仍提供 `upload`、`download`、`remote-delete`、`remote-rename`、`remote-copy`、`remote-move` 等指令，適用於需要明確控制雲端操作的情況。
## TeraBox API 設定

需先向 TeraBox Open Platform 申請自己的 `client_id`、`client_secret` 與 `private_secret`，並確認應用程式獲得相應 API 權限。請勿把這些秘密值寫進程式碼、Issue、聊天或 GitHub。

在 PowerShell 設定目前工作階段環境變數：

```powershell
$env:TERABOX_CLIENT_ID = "你的 Client ID"
$env:TERABOX_CLIENT_SECRET = "你的 Client Secret"
$env:TERABOX_PRIVATE_SECRET = "你的 Private Secret"
$env:TERABOX_APP_ROOT = "/From: Other Device/你的應用程式目錄"
```

`TERABOX_APP_ROOT` 必須使用開放平台實際分配的 `/From: Other Device/` 子目錄，不要設定成整個雲端根目錄，也不要直接照抄範例。程式會拒絕不在此應用程式目錄命名空間內的路徑。

授權及查詢：

```powershell
.\target\release\terabox-drive-agent.exe add "工作帳號" T
.\target\release\terabox-drive-agent.exe auth <UUID>
.\target\release\terabox-drive-agent.exe remote-list <UUID>
.\target\release\terabox-drive-agent.exe mount <UUID>
```

其它 CLI 範例：

```powershell
# 下載到本機（不覆寫已存在檔案）
.\target\release\terabox-drive-agent.exe download <UUID> "docs/readme.txt" "D:\Downloads\readme.txt"

# 上傳新檔案（拒絕覆寫同名雲端檔案）
.\target\release\terabox-drive-agent.exe upload <UUID> "D:\Files\report.zip" "report.zip"

# 雲端重新命名、複製與移動
.\target\release\terabox-drive-agent.exe remote-rename <UUID> "old.txt" "new.txt"
.\target\release\terabox-drive-agent.exe remote-copy <UUID> "new.txt" "backup"
.\target\release\terabox-drive-agent.exe remote-move <UUID> "new.txt" "archive"

# 雲端刪除（會要求輸入 DELETE）
.\target\release\terabox-drive-agent.exe remote-delete <UUID> "archive/new.txt"
```

`auth` 會顯示授權 QR 圖片路徑，依照程式提示使用 TeraBox App 完成授權。OAuth Session 由 Windows DPAPI 加密保存。Refresh Token 可能會輪替，程式會先保存新 Token 再繼續更新網域資訊。每次 CLI 操作及執行 `mount` 前會檢查是否接近過期並刷新；掛載期間也會有背景工作定期檢查，並透過 DPAPI 保存輪替後的 Refresh Token。

## Windows 建置需求

- Windows 10/11 x64
- Rust stable MSVC toolchain
- Visual Studio Build Tools（Desktop development with C++）
- WinFsp Runtime（掛載磁碟必須安裝）

本機建置：

```powershell
rustup default stable-x86_64-pc-windows-msvc
cargo test
cargo build --release
```

執行檔輸出位置：`target\release\terabox-drive-agent.exe`。

## GitHub Actions 建置

編譯後的手動驗收步驟請參閱 `TESTING_CHECKLIST.md`。

1. 將此專案的檔案放到 GitHub repository 根目錄。
2. 推送到 `main` / `master`，或在 Actions 手動執行 `Build Windows EXE`。
3. 完成後下載 `terabox-drive-agent-windows-x64` Artifact。

## 尚未完成／尚未驗證

- 檔案總管建立資料夾：官方 Open Platform 文件中的 `filemanager` 操作列出 copy、move、rename、delete，沒有提供足夠明確的建立資料夾請求參數；目前會拒絕建立資料夾，不會建立假的本機目錄。
- 檔案總管跨資料夾重新命名／移動：目前只支援同一雲端資料夾內重新命名；跨資料夾移動請使用 CLI `remote-move`。
- 上傳失敗暫存檔目前只保留並記錄路徑，還沒有自動復原／重試指令。
- 覆寫前的版本檢查可降低併發修改風險，但遠端版本檢查與 `rtype=3` 提交不是單一原子 API；同一瞬間的多端修改仍需真實帳號測試。
- 真實 TeraBox 帳號的 OAuth、列表、下載、上傳、刪除、重新命名及移動端到端驗證。
- Windows 10/11 實機掛載、檔案寫入／覆寫／刪除／重新命名、睡眠喚醒、網路中斷恢復及大檔案壓力測試。
- 本次工作環境沒有 Rust/Cargo 工具鏈，因此本 ZIP 尚未在此處完成 `cargo test` 或 Windows EXE 編譯驗證；請使用 Windows 本機或 GitHub Actions 建置。
- WinFsp Rust crate 的套件授權標示為 GPL-3.0；若要公開散布程式或 EXE，請先確認整個專案及相依套件的授權義務。

## 安全與資料保護

- 不要把 TeraBox 密碼、OAuth client secret 或 access token 放進原始碼或公開 repository。
- 不要把此程式當成唯一備份；遠端刪除等操作可能無法復原。
- 在重要資料上使用前，先以非重要測試檔案驗證帳號權限與雲端行為。
- 如果出現 API 權限或網域錯誤，先確認 Open Platform 後台授權設定；不要嘗試未經官方文件確認的 API 端點。

官方文件：<https://www.terabox.com/integrations/docs/taiwan>
WinFsp Rust API：<https://docs.rs/winfsp/latest/winfsp/>

注意：WinFsp Rust crate 的套件授權標示為 GPL-3.0。若要公開散布此專案或編譯後的 EXE，請先確認授權相容性與義務。
