# Windows EXE 建置方式

## 建議：GitHub Actions Windows runner

此專案包含 WinFsp 的 Windows 原生依賴，應在 Windows runner 建置與測試。工作流程位於 `.github/workflows/build-windows.yml`，會安裝 Rust stable MSVC 與 WinFsp，執行 `cargo test --target x86_64-pc-windows-msvc`、`cargo build --release --target x86_64-pc-windows-msvc`，並上傳 EXE Artifact。

參考：
- GitHub hosted runners：<https://docs.github.com/en/actions/concepts/runners/github-hosted-runners>
- Rust on GitHub Actions：<https://docs.github.com/actions/tutorials/build-and-test-code/building-and-testing-rust>
- WinFsp：<https://winfsp.dev/rel/>

## 建置後的實際限制

v0.6.3 的 WinFsp 掛載支援目錄列舉、檔案讀取，以及新檔案建立、檔案寫入／截斷、flush 上傳、刪除與同資料夾重新命名。首次開啟檔案會完整下載到每帳號 cache；寫入時使用另一個暫存檔，只有上傳成功後才刪除暫存檔。上傳失敗會保留暫存檔並記錄位置，但尚未提供自動復原命令。

建立雲端資料夾與跨資料夾重新命名目前不支援。官方公開文件對 `filemanager` 列出 copy、move、rename、delete，但沒有足夠明確的建立資料夾請求參數；跨目錄移動仍可使用 CLI `remote-move`。覆寫前會比對遠端檔案資訊以降低衝突，但這不是 API 原子條件提交，仍須真實帳號驗證。

掛載期間會自動檢查 Token 到期狀態，並先保存輪替後的 Refresh Token 再刷新網域資訊。真實帳號權限、WinFsp 行為及 Windows 10/11 檔案總管操作仍需實機驗證。EXE 編譯成功不代表 API 操作已完成驗證。