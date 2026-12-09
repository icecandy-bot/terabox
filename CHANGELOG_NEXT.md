# v0.9.5 — 修 0.9.4 在 Windows 上編譯失敗

- 0.9.3 把單一執行個體 mutex 的 handle 改成存在 static 裡，卻沒想到 `HANDLE` 包的
  是裸指標，`Send`/`Sync` 都沒有，所以 `OnceLock<HANDLE>` 在 Windows 上直接編譯失敗
  （Linux 上那段程式碼根本不編譯，所以沒抓到）。這版只存 handle 的位址（`usize`，
  `Send`/`Sync` 都有），值永遠不讀回來，static 只是為了留住它——mutex 照樣活到程式結束。
- 功能跟 0.9.4 完全一樣（檔案總管刪除的 `FspCleanupDelete` 修復）。

# v0.9.4 — 檔案總管刪除終於真的會刪（FspCleanupDelete）

- 檔案總管刪除（真正原因）：WinFsp 的刪除有兩種路徑。`DeleteFile`/`RemoveDirectory`
  會走 `SetDelete`，但用 `FILE_DELETE_ON_CLOSE` 開啟的檔案不會收到 `SetDelete`——
  WinFsp 文件寫得很清楚，刪除只靠 Cleanup 的 `FspCleanupDelete` 旗標來傳達，而
  檔案總管刪除檔案時走的正是這條路。舊程式完全忽略 Cleanup 的 `flags` 參數，只認
  `SetDelete` 設下的旗標，所以檔案總管的刪除被靜靜丟掉：檔案總管以為刪成功了，檔案
  下次重新整理又出現；只有應用程式自己的刪除按鈕有效，因為它直接呼叫雲端刪除，不經過
  WinFsp。這版在 Cleanup 裡認 `FspCleanupDelete` 旗標，接到就當成刪除請求，後面的流程
  （雲端刪除、失敗回報）跟 `SetDelete` 完全一樣。資料夾刪不掉也是連帶的：子檔案刪不掉，
  資料夾就一直非空，`RemoveDirectory` 自然失敗。
- 46 個測試全過（Linux）；Windows 專屬的 WinFsp 程式碼只能在 GitHub Actions 上編譯，
  這版加了一個只在 Windows 跑的測試，鎖住 `FspCleanupDelete = 0x01` 這個旗標值。

# v0.9.3 — 系統匣終於能重開視窗，資料夾可以整包上傳/下載

- 系統匣（真正原因）：0.9.0 的 AtomicBool 重試修法修不到點上。查了 winit 原始碼才確認：
  winit 是靠 `WM_PAINT` 來送 `RedrawRequested`，而 Windows 永遠不會對隱藏中的視窗送
  `WM_PAINT`。所以視窗一藏起來就再也沒有 frame，排隊的 `Visible(true)` 永遠等不到執行，
  點圖示、點選單、開第二個程式都一樣死。這版改成 tray 執行緒直接用 Win32
  `ShowWindow(SW_RESTORE)` 把視窗顯示出來（HWND 從第一個 frame 抓，抓不到時用視窗標題找，
  開機自動啟動那種從來沒顯示過的情況也涵蓋），視窗一顯示，畫面更新就恢復，egui 的指令
  和重試也跟著正常跑。結束選單在視窗隱藏時也先把視窗顯示出來，Close 才落得下去。
- 資料夾上傳/下載：「discord」是資料夾，之前上傳說「必須是一般檔案」，下載說
  「filemetas 沒有回傳下載連結 … 錯誤 113」——資料夾本來就沒有下載連結，113 就是伺服器
  拒絕把資料夾當檔案下載。這版上傳和下載都支援整個資料夾遞迴處理（上傳：建雲端資料夾
  再逐檔上傳；下載：逐檔下載，已存在且大小相同的檔案會跳過，方便重跑；符號連結會跳過）。
  下載按鈕會看選到的是檔案還是資料夾，自動選對做法；CLI 的 upload/download 也一樣。
- 上傳按鈕按了沒反應：上傳面板本來只有一個要手打路徑的文字框，空著按「上傳」就什麼事
  也不發生。這版加了「瀏覽檔案…」和「瀏覽資料夾…」按鈕（開系統檔案選擇器），空欄位按
  上傳會提示要先選檔案；拖放整個資料夾進視窗也會直接整包上傳。
- 檔案總管刪除：GUI 刪除走的 webapi 刪除（0.9.2 已修）沒問題，磁碟刪除走同一條路徑；
  但「TeraBox 錯誤 -9」這種「不存在」被當成一般失敗記下來、又顯示在 GUI 上，Explorer
  在刪除後重新整理、查已刪掉的路徑時就會看到它。這版把 -9/31066/36010 都對應成
  「檔案不存在」（WinFsp 回 FILE_NOT_FOUND，不再記成錯誤），刪除確認時父目錄已不存在
  也視為刪除成功。如果檔案總管刪除還是失敗，請把 manager.log 裡那行的完整內容貼上來，
  裡面有路徑和真正的原因。
- 編譯警告清掉：`std::mem::forget` 用在 `Copy` 的 HANDLE 上什麼事也沒做（mutex 其實是
  靠「從來不關 handle」來維持的），改成把 handle 存在 static 裡，意圖明確也不再警告；
  刪除/改名/新增資料夾對話框帶著卻沒用的 `account_id`，現在真的拿來指定操作帳號。
- 46 個測試全過，GUI 在 Linux 上檢查與編譯通過；Windows 編譯與實機測試仍需 GitHub Actions。

# v0.9.2 — 刪除的 filelist 改成字串陣列（跟網頁版完全一致）

- 問題（實測回報）：0.9.1 刪「釋放.bat」還是 `HTTP 500（/api/filemanager）`。
  這次把 TeraBox 網頁版目前的 JS（`main.e42a71c1.js`，跟 0.8.8 分析時同一個
  hash，網頁版沒變）整份抓下來逐行對照，終於找到結構上唯一的不同：
  - 網頁版刪除送的是 **字串陣列** `filelist=["/釋放.bat"]`（`doDelete` 把每個
    檔案對應成 `e.path` 字串）；我們從 0.8.0 起送的是 **物件陣列**
    `[{"path": "/釋放.bat"}]`。物件是改名／複製／移動的格式，刪除不是。
    0.8.0 當年「字串會回 errno 0 卻刪不掉」的觀察，是在還沒帶 bdstoken、
    async 又放錯地方的時代留下的，不足以推翻現在的 JS 證據。
  - 修正：Cookie 登入的刪除改成 `filelist=["/路徑"]`，改名／複製／移動維持
    物件格式不變。OAuth（Open Platform）路徑的 filemanager 是另一支官方
    API，這次沒動。
- 順手對齊另外兩個網頁版差異（刪除 500 的次要嫌疑）：
  - `dp-logid` 改成瀏覽器的純數字格式 `<6 位 session><10 位 uk><4 位計數>`，
    計數每次請求 +1；之前是 `{unix 秒}-{8 位 hex}`。
  - `bdstoken` 就算沒取到也照樣送出空值（網頁版永遠帶這個參數），不再整個省略。
- 保留 0.9.1 的 async 2→1→0 重試和錯誤自報版本／token 狀態；0.9.0 的靛藍
  介面、系統匣修正和效能優化不變。測試鎖住：刪除 payload 必須是字串陣列、
  dp-logid 必須是 20 位純數字且每次請求都不同。
- 如果這版還是 500，請把整行操作記錄貼上來——到時能排除的東西就只剩伺服器
  端本身，下一步會改走「先刪進資源回收筒再清掉」的另一條刪除流程
  （`/api/recycle/delete`，用 `fidlist`）來繞過 filemanager。

# v0.9.1 — 刪除再試三種 async，錯誤訊息會自報版本和 token 狀態

- 問題（實測回報）：0.9.0 刪「釋放.bat」（單一檔案）還是 `HTTP 500（/api/filemanager）`，
  什麼都刪不掉。這次先拿沒登入的請求去探了伺服器：沒 Cookie 或假 Cookie 時
  filemanager 回的是正常的 `{"errno":-6}`，不是 500——所以 500 是登入後、
  進入刪除處理才發生的，不是參數寫錯那種錯誤。UA 早就是 Chrome，標頭也都像
  瀏覽器，剩下的差異一一補上：
  - 補上瀏覽器每次請求都帶的 `dp-logid`。
  - 補上瀏覽器 XHR 的 `sec-fetch-site/mode/dest` 標頭。
  - 刪除改成 async 逐級重試：先 async=2（網頁版用的），回 500 就改 async=1，
    再回 500 就改 async=0（單一檔案刪除夠快，同步也行）；每次重試前都先刷新 token。
    之前只試一種，某個地區伺服器不接受 async=2 就會一直 500。
- 診斷：刪除失敗的訊息現在一定帶版本和 token 狀態，例如
  `（v0.9.1，bdstoken=有，jsToken=有）`。下次如果還是 500，把整行貼上來，
  就能直接看出是舊版沒換上去、還是 token 沒拿到、還是伺服器本身的問題。
- 0.9.0 的靛藍介面、系統匣修正和效能優化不變。

# v0.9.0 — 系統匣修好、變快了、換成靛藍配色

- 系統匣打不開修好了（回報：關一次視窗後就無法再從隱藏圖示打開）：
  - 托盤點擊現在會設一個「顯示」旗標，`update()` 看到就再發一次顯示命令；
    以前只從托盤執行緒發一次，藏起來時那一下丟失就再也打不開。
  - 關閉時若已經藏起來，不會再重複藏一次（舊的重複隱藏會跟顯示打架）。
  - 左鍵單擊和雙擊都會顯示；托盤選單的「顯示視窗」走同一條路。
  - 「結束」不再直接 `process::exit`（那會跳過清理，留下點了沒反應的殘影圖示）：
    改走正常關閉流程，主程式卸載磁碟、托盤圖示正常移除；3 秒後備援才會強制退出。
  - 順手修了單一執行個體的 bug：mutex  handle 以前立刻就被丟掉，根本沒鎖住；
    現在會一直持有，而且第二個啟動的副本會通知已在執行的那一份把視窗顯示出來，
    不再靜悄悄地什麼都不發生。
- 變快了：
  - 以前每 700 毫秒就把整個視窗重畫一次，閒置也在燒 CPU；現在只有真的有東西在
    動（載入中、操作進行中、掛載中、容量查詢中）才連續重畫，閒置幾乎是 0%。
  - 帳號列表每幀複製三四次，改成每幀算一次共用；檔案列表的排序和搜尋以前每幀
    對每個檔名做 `to_lowercase`，改成列表載入時算一次並快取。
  - 大資料夾的檔案列表改成虛擬化顯示，只排版看得到的行；操作記錄和錯誤訊息
    不再每幀複製。
  - HTTP 連線本來就已經是共用的，這版沒動它。
- 配色換了：綠色／青色主色全部換成靛藍（#6366F1）＋深海軍藍底，容量條、磁碟
  代號磚、主按鈕、選取框都跟著換；紅／琥珀只留給錯誤和警告。托盤圖示也換成靛藍。
- 刪除（0.8.8 的 async 修正）不變。

# v0.8.8 — async 終於放到網址列，刪除不再偷偷跑同步

- 問題（實測回報）：0.8.7 刪「輸入法加強」還是 `HTTP 500（/api/filemanager）`，
  什麼都刪不掉。這次直接去抓了 TeraBox 網頁版的真實 JS 來對照，找到真正的 bug：
  網頁版是把 `async=2` 放在網址列（`/api/filemanager?async=2&onnest=fail&bdstoken=…`），
  而我們的程式把它放在表單 body 裡，伺服器根本不看，刪除就偷偷跑同步；
  資料夾的遞迴刪除來不及在一次請求內做完，伺服器就回一個空的 500。
  所以 0.8.5 的 async=2 其實從來沒有生效過。
- 修正：
  - `async` 改放到 query string，表單只留 `filelist`（複製／移動再加 `ondup`），
    跟網頁版和 OAuth 路徑完全一致；新增測試鎖住這個位置。
  - `bdstoken` 改成跟網頁版一樣，只從登入後頁面的 `__INITIAL_STATE__`／
    `templateData` 精確解析（`"bdstoken":"…"`），不再問根本沒在用的
    `gettemplatevariable`；空的 bdstoken 後面那串長長的 `pcftoken` 也不會再
    被誤認成 token。
  - 刪除失敗時若根本沒拿到 bdstoken，錯誤訊息會直接寫出來（請重新登入），
    不再只剩一個空的 500。
- 0.8.6 的現代化介面不變；請直接用 0.8.8。

# v0.8.7 — 刪除終於帶上 bdstoken，解決 filemanager HTTP 500

- 問題（實測回報）：刪「discord」還是 `TeraBox HTTP 500（/api/filemanager）`，
  其他操作都正常。原因是 filemanager（刪除／改名／複製／移動）是唯一需要
  `bdstoken`（網頁版 CSRF token）的寫入端點；上傳、建立資料夾、列表都不用它，
  所以只有刪除會拿到一個空的 500，之前一直沒帶它。
- 修正：
  - 新增 `bdstoken` 取得與快取：先從 `/api/gettemplatevariable` 拿，拿不到
    再從登入後的頁面解析；只在真正拿到時才送出，拿不到就維持原本的行為。
  - filemanager 請求現在帶 `bdstoken`；遇到 HTTP 500 會先清掉快取的
    jsToken／bdstoken 再重試一次。
  - 刪除維持非同步（async=2），確認方式不變。
- 0.8.6 的現代化介面不變；請直接用 0.8.7。

# v0.8.6 — 介面現代化

- 整個管理員視窗換成現代深色風格（只改外觀，邏輯不變）：
  - 新配色：近黑底、石板卡片、青綠主色；視窗改為 1120×780。
  - 頂部：雲朵圖示方塊＋「TeraBox Drive」標題，帳號／已登入／已掛載改成
    三張數字統計卡片，不再是小徽章。
  - 帳號卡片：磁碟機代號變成大的圓角圖示方塊（例如綠底的「E:」），
    主要操作（開啟磁碟／掛載／登入）變成一整條青綠大按鈕，次要操作
    （卸載、瀏覽雲端、設定、登出）排在下面一列；掛載錯誤改成紅色
    圓角提示卡。
  - 容量：不再是舊的進度條，改成圓角容量條＋百分比（超過 75% 變黃、
    超過 90% 變紅），下面寫「已用 X／剩餘 Y · 共 Z」。
  - 雲端瀏覽器：標題＋帳號名、路徑列和上傳面板都改成圓角卡片。
  - 左邊改叫「我的磁碟」。
- 附帶：為了能在 Linux 上編譯檢查 GUI，eframe 加了 `x11` 功能（只影響
  Linux 後端，Windows 編譯不受影響）；這次 GUI 已在 Linux 上通過
  `cargo check --features gui` 並實際編出 `terabox-drive-manager`。
- 0.8.5 的其他內容不變；請直接用 0.8.6。

# v0.8.5 — 刪除改用非同步，解決 filemanager HTTP 500

- 問題（實測回報）：GUI 刪除「輸入法加強」失敗，錯誤是
  `TeraBox HTTP 500 Internal Server Error（/api/filemanager）`，回應是空的。
  原因是刪除一直用 `async=0`（同步）：刪資料夾時 TeraBox 要在同一個請求裡
  做完整個遞迴刪除，伺服器等不及就直接回 500，而不是慢慢等它刪完。
- 修正：刪除改用 `async=2`（非同步，伺服器收下任務就立刻回應），再由本來就
  有的刪除確認（約 18 秒內反覆查列表，直到項目消失）來確認真的刪掉了。
  改名／複製／移動很快，維持同步不變。Cookie 登入（webapi）和 OAuth
  （provider）兩條路都改。
- 0.8.4 的其他內容不變；請直接用 0.8.5。

# v0.8.4 — 刪除失敗終於會說真正的原因，資料夾刪除確認等更久

- 問題：檔案總管刪除失敗時只顯示「檔案仍在雲端，請稍後再試」，真正的
  TeraBox 錯誤（errno／網路錯誤／確認逾時）被藏起來了，沒辦法判斷是
  API 拒絕、還是刪除其實已接受只是列表還沒跟上。
- 修正：
  - `CloudHandle` 多了一個 `delete_error` 欄位：`cleanup()` 失敗時把真正
    的錯誤存下來，`close()` 顯示的訊息會包含它（例如 `TeraBox 錯誤 31066：…`）。
  - 刪除確認的等待時間從約 2.5 秒拉長到約 18 秒（0／0.3／0.7／1.5／3／5／8 秒
    逐次重查）：資料夾刪除是雲端遞迴進行的，舊的 2.5 秒窗口會把「刪得比較慢
    但真的在刪」誤判成失敗，檔案總管就把資料夾顯示回來。
  - 逾時訊息改成明說「可能還在進行，或真的未生效，請重新整理確認後再試」。
- 0.8.3 的覆蓋層等內容不變；請直接用 0.8.4。

# v0.8.3 — 修復「只能建資料夾、檔案複製不進去」的根本原因

- 這次是真的找到原因了（前幾版只修了 API 層，檔案總管流程沒碰到，所以你測起來「一模一樣」）：
  - 資料夾是 `create()` 當下就直接在雲端建好，之後任何查詢都找得到。
  - 檔案是 `create()` 只在本機做一個暫存檔，等 `flush`／關檔才上傳。
    但 `lookup()`／目錄列表只問雲端，所以檔案總管剛建好檔案、第二次開啟它
    （複製、縮圖、防毒都會這樣做）時，得到的答案是「檔案不存在」，複製就失敗；
    目錄列表也一直看不到新檔案，直到上傳完成。
  - 新增 `src/local_overlay.rs`：本機暫存檔覆蓋層。檔案一建立就登記在覆蓋層，
    `lookup()` 先查它、目錄列表把它和雲端合併、第二次開啟共用同一個暫存檔、
    讀取也讀暫存檔；上傳確認後才移除，改由雲端列表接手。刪除、改名／跨資料夾
    移動也會跟著覆蓋層走；只存在本機的檔案刪除不需要打雲端 API。
  - 覆蓋層是平台無關的純邏輯，已在 Linux 用單元測試驗證，包含模擬檔案總管
    整個複製流程（建立→寫入→第二次開啟→列表→上傳確認）。
- 0.8.2 的其他內容不變；請直接用 0.8.3。

# v0.8.2 — 修復 v0.8.1 的 GUI 編譯錯誤

- 修正 `src/bin/manager.rs` 編譯失敗（GitHub Actions 回報）：
  - E0521：`start_op` 的 `label: &str`（呼叫端常傳 `&format!(...)` 暫存字串）被
    移進 `std::thread::spawn`，但執行緒需要 `'static`。改為先 `label.to_string()`
    擁有它，再移進執行緒。
  - E0382 x2：雲端瀏覽器的 `remote` 先被移進下載操作，之後改名／刪除對話框又
    要用它。下載與改名改用 `remote.clone()`，刪除用最後一次移動。
- 0.8.1 的其他內容不變；請直接用 0.8.2。

# v0.8.1 — 修復 v0.8.0 的 Windows 編譯錯誤

- 修正 `src/winfsp_fs.rs` 編譯失敗（GitHub Actions 回報）：
  - 測試模組沒有匯入新加的 `rename_plan`／`RenamePlan`，導致 E0425／E0433。
  - `rename()` 裡 `new_parent`／`new_name` 借用 `new_path`，卻又把 `new_path` 整個移走，
    之後還要用那個借用，導致 E0505。改為 `new_path.clone()` 賦值。
- 0.8.0 的其他內容不變；請直接用 0.8.1，不要再建 0.8.0。

# v0.8.0 — 全面改版：上傳／刪除真的生效，介面換成雙欄雲端瀏覽器

## 這版修了什麼（使用者回報的問題）

使用者回報：「可以建立資料夾，但其他檔案類型都無法上傳；就算上傳了也無法刪除。」
根因不是單一 bug，而是三條路徑各有一個「回報成功、實際沒做」的洞：

1. **上傳 — 空檔**：網頁上傳把 0-byte 檔案算成 0 個分片，`block_list: []` 送出後
   `precreate` 成功、`create` 也成功，但雲端什麼都沒合併。檔案總管「新增 > 文字文件」
   第一步就是建立 0-byte 檔案，所以很多檔案一開始就消失。現在空檔固定走 1 個空分片，
   MD5 是 `d41d8cd98f00b204e9800998ecf8427e`。
2. **上傳 — 秒傳**：`return_type: 2`（內容已存在）以前直接回傳成功，完全沒檢查檔案
   是否真的出現在「目標資料夾」。重複／常見內容（小 .js、.html、空檔、測過的檔案）
   最容易踩到。現在一定先回查目標資料夾，真的在才算成功；不在就改為實際上傳分片，
   沒 uploadid 也會明確報錯，不再靜默成功。
3. **上傳 — OAuth 路徑**：`provider.rs` 的 `precreate` 沒送 `size`／`target_path`，
   `superfile2` 沒帶 `type=tmpfile`、分片檔名是通用的 `part.bin`、沒有 `Origin` 標頭，
   `create` 的 `rtype`／`isdir` 放在 form 而不是 query。分片因此沒真的存進這次上傳的
   uploadid，`create` 無物可合併。已全部對齊網頁版上傳的做法。
4. **刪除 — filemanager 格式**：刪除送的是 `["/path"]`（字串陣列），TeraBox
   filemanager 要的是 `[{"path": "/path"}]`（物件陣列）。字串版回頂層 `errno 0`，
   但什麼都沒刪，檔案在下次重新整理時「又回來了」。刪除／改名／複製／移動現在都送
   物件格式，且操作後一定回查：刪除要確認雲端真的沒了，改名／複製／移動要確認
   目的地真的出現了，否則報錯。
5. **刪除 — 字串 errno 被吃掉**：`info` 裡的 `errno` 有時是字串（例如 `"31066"`），
   用 `as_i64()` 讀會變成 0，失敗被當成功。現在全部用字串相容的方式讀 errno。
6. **檔案總管刪除**：WinFsp 的 `cleanup()` 沒有錯誤回傳，刪除失敗時檔案總管
   已經把那列拿掉，使用者完全不知道沒刪成。現在失敗會寫到帳號卡片的「最近一次
   操作失敗」，並立刻讓目錄快取失效，檔案馬上重現，而不是下次重新整理才回來。

## 其他改動

- 上傳／建立／刪除／改名／複製／移動之後都會向雲端回查確認（CLI、GUI、檔案總管三路都一樣）。
- 檔案總管重新命名現在支援跨資料夾（先 move 再 rename），以前只支援同一資料夾。
- GUI 全面改版：1020×720 雙欄版面，左邊帳號、右邊雲端檔案瀏覽器（資料夾優先排序、
  搜尋過濾、雙擊進資料夾、麵包屑回上一層），可直接在視窗內上傳／下載／刪除／改名／
  新增資料夾；支援把本機檔案拖進視窗上傳；底部新增操作記錄面板，每次操作成功或
  失敗都會留下記錄。
- CLI 新增 `remote-mkdir`；`upload` 成功訊息會註明「已在雲端確認出現」。
- 介面配色改為深藍底＋青色強調色，卡片圓角與間距統一。

## 仍未驗證

- 真實 TeraBox 帳號的上傳／刪除／改名／移動端到端驗證（需在 Windows 實機用測試檔案跑
  `TESTING_CHECKLIST.md` 的 v0.8.0 清單）。
- Windows EXE 仍需在 Windows（MSVC + WinFsp SDK）或 GitHub Actions 編譯；Linux 無法
  交叉編譯 WinFsp（`winfsp-sys` 只支援 MSVC）。

# v0.7.9

- 修正「資料夾可以建立，但任何檔案（js／html／bat／tsv…）上傳後雲端都不會出現」：分片上傳（`superfile2`）補上 PCS 規定的 `type=tmpfile`，並帶上 `Origin` 標頭，讓分片真的存進這次上傳的 `uploadid`。
- `precreate` 改回送出真實的 `size` 與每個分片的 MD5。先前送的是佔位雜湊，TeraBox 因此認為每個分片都已經存在，`/api/create` 沒有東西可以合併，於是回 `errno 0` 但檔案不存在。只有真的秒傳（`return_type: 2`）才直接結束。
- `/api/create` 的 `block_list` 改用每個分片實際回傳的 MD5，確保與雲端已收到的內容一致。
- `errno` 若以字串形式回傳（例如 `"31066"`）不再被當成 0，錯誤不會再被吞掉。
- 上傳後的雲端回查會重試數次（目錄列表有時比 `create` 慢一步），避免明明成功卻顯示「檔案未建立」。
- 所有網頁 API 請求補上 `Origin` 標頭，與瀏覽器送出的請求一致。

# v0.7.8

- 上傳檔案完全對齊網頁：分片上傳（`superfile2`）的檔名改用真實檔名並帶 `application/octet-stream`，移除不必要的 `uploadsign`；分片回應的 MD5 改為只警告，不再因此丟棄整次上傳；分片回應不是 JSON 時會把回應開頭寫入錯誤訊息。
- `/api/create` 第一次失敗（例如資料夾列表還沒更新、上一回殘留同名項目）會自動用覆寫模式（`rtype=3`）重試一次，不再讓檔案默默地消失。
- 新增「上傳後驗證」：上傳完成後會實際回查雲端，若 TeraBox 回報成功但檔案沒出現，改為明確報錯（寫入帳號卡片的「最近一次操作失敗」與記錄檔），不再靜默丢檔。
- 關閉檔案時上傳失敗，現在也會呈現在 GUI 的錯誤列，而不是只寫進記錄檔。

# v0.7.7

- 修正「除了建立資料夾，其他操作都會失敗」：檔案管理（`/api/filemanager`）改為與網頁一致（`async`／`ondup` 放在表單、`opera`／`onnest` 放在查詢字串），並移除猜測而來的 `bdstoken`——送出無效的 bdstoken 會讓 TeraBox 直接回錯誤，只有建立資料夾剛好不受影響。
- 修正容量顯示錯誤：以往只認 `total`／`used`，遇到包在 `data` 或只給 `free` 的回應就會顯示成空的；現在會從 `free` 推算，並在 `/api/quota` 失敗時改問 `/rest/2.0/xpan/nas?method=uinfo`。
- 修正上傳：`precreate` 不再送出真實的 block 雜湊（會讓 TeraBox 回 `return_type: 2`「已存在」而檔案永遠沒出現在目標資料夾），改送出佔位清單；`rtype`／`isdir` 改放在 `/api/create` 的查詢字串；每个分片一定會上傳；`locateupload` 只帶 `method`。
- 修正下載：先問 `/api/filemetas`（單一請求）再退回目錄列表；不再因為連結已經指向 CDN 而拒絕下載。
- 修正卡頓：所有網頁 API 共用一个 `reqwest::Client`（以往每個請求都重建，等於每次重新 TLS 握手）；帳號容量查詢不再帶著帳號鎖做網路請求；掛載、卸載、登入、移除帳號都改到背景執行緒，視窗不再凍結。
- 修正「開啟/刪除/改名檔案會先下載整備個檔案」：唯讀開檔不再立即下載，改在第一次讀取時才抓進快取。

# v0.7.6

- 修正 Cookie 模式登入後上傳／刪除／改名一律失敗：每個網頁 API 請求都會帶上 TeraBox 要求的 `jsToken`（從已登入頁面取得並快取），遇到 4000020／4000023／400141／400810／450016 會自動重新取得後重試一次。
- 修正 `errno -6` 被誤判成「Cookie 已失效」：若回應帶 `Url-Domain-Prefix`，改用地區網域（例如 `jp.terabox.com`）重試。
- 修正上傳：`precreate` 補 `target_path` 與 `file_limit_switch_v34`、`create` 補 `target_path`；上傳主機改由 `locateupload` 決定（備援 `{地區}-data.terabox.com`），不再寫死 `c-jp.terabox.com`。
- 修正下載：Cookie 只送往 TeraBox 網域，TeraBox 轉往 CDN 的重新導向不再被「非官方網域」規則擋掉；`/api/filemetas` 加上 `origin=dlna`，簽名下載改用目前時間戳與 `vip=2`。
- 登入驗證改為 `/api/check/login` 與容量查詢雙軌，任一個成功即視為已登入；內建瀏覽器登入只接受 TeraBox 網域且不在 `/login` 頁面時才保存 Cookie。
- Cookie 模式建立資料夾補上 `a=commit`。
- 官方 Open Platform 上傳：`return_type=2`（秒傳）視為成功，不再因缺少 `uploadid` 失敗；tokeninfo 沒有 `upload_domain` 時改用 `api_domain`。
- 介面改版：標題列加入版本與帳號／已登入／已掛載統計；帳號卡片顯示磁碟代號、雲端資料夾、容量進度條與可複製的錯誤訊息；登入視窗把「內建瀏覽器登入」與「手動貼 Cookie」分開，說明更清楚。
- 新增「↻ 容量」自動／手動查詢（背景執行，不阻塞介面）與帳號「登出」（GUI 按鈕與 CLI `logout <uuid>`）。
- 下載改用 256 KiB 緩衝區，大檔首次開啟較快。
- 建置：新增 `build-release.ps1`／`build-release.cmd` 一鍵產生 exe 與含原始碼的 zip；GitHub Actions 改為上傳同一個 zip（exe＋文件＋原始碼）。
- 修正 `build-release.cmd` 在命令提示字元下因中文而執行失敗：`.cmd` 改為純 ASCII 啟動器（任何代碼頁都能雙擊開啟），`build-release.ps1` 改存成 UTF-8 with BOM，PowerShell 5.1 才不會把中文讀成亂碼而解析失敗；同時改為 CRLF 換行，並在缺少 MSVC toolchain 時直接提示 `rustup default stable-x86_64-pc-windows-msvc`。
- `wry`／`tao`（WebView2 登入）改為 Windows-only 依賴，其餘介面程式碼可在其他平台編譯檢查。

# v0.7.5

- 修正上傳／刪除／改名一律失敗：/api/gettemplatevariable 在 TeraBox 回 404 網頁。bdstoken 改為「JSON 端點 → 登入後頁面原始碼」多來源取得，取不到時不帶 bdstoken 繼續，並把原因寫進記錄檔。
- Cookie 模式支援在磁碟內建立資料夾（可拖入資料夾）。
- 簽名下載介面的變數來源增加 /api/home/info 備援。

# v0.7.4

- 下載：取得下載連結改為三種方式依序嘗試（列表附帶、filemetas、簽名的 /api/download）；下載時手動跟隨重新導向，每一跳都帶上 Cookie（僅限 TeraBox 網域）。
- 上傳：新檔 rtype 改為與網頁一致的 1。
- 磁碟操作失敗時，錯誤會顯示在帳號卡片上（「最近一次操作失敗」），完整錯誤鏈寫入記錄檔；新增「📄 記錄檔」按鈕。

# v0.7.3

- 修正「初始化 WinFsp 失敗」：先從登錄檔找到已安裝的 WinFsp 並載入 winfsp-x64.dll，再初始化（舊版只在 exe 旁邊找 DLL）。失敗時會明確說明是找不到安裝、找不到 DLL 還是載入失敗。

# v0.7.2

- 新增內建瀏覽器登入視窗（WebView2）：登入後自動取得完整 Cookie，每個帳號獨立瀏覽器資料。
- 移除全域憑證設定與 QR Code 登入；「選項」只保留開機自動啟動、自動掛載、雲端資料夾。
- Cookie 驗證改為以容量查詢為準；登入失敗時顯示 TeraBox 實際回應開頭，方便除錯。

# v0.7.1

- 新增 Cookie 登入（非官方網頁介面，`webapi.rs`）：列出、下載、上傳（4 MB 分片）、刪除、重新命名、複製、移動、查詢容量；GUI 與 CLI（`login-cookie`）皆可用。尚未對真實 TeraBox 測試。
- Cookie 只會送往 TeraBox 網域；下載連結不在 TeraBox 網域時拒絕。
- 全域設定新增「Cookie 登入帳號的雲端資料夾」。

# v0.7.0

- 新增圖形介面 `terabox-drive-manager.exe`：帳號管理、新增帳號（QR Code 登入）、掛載／卸載／開啟磁碟、帳號設定、全域設定。
- 新增背景常駐：系統匣圖示、關閉視窗縮到系統匣、`--background` 啟動、開機自動啟動（HKCU Run）、啟動時自動掛載所有已登入帳號、單一執行個體。
- 多帳號可在同一個程序內同時掛載（每帳號一個執行緒）；`winfsp_fs::run_mount_until` 以停止旗標取代 Ctrl+C。
- OAuth 憑證與應用程式目錄可在 GUI 設定並以 DPAPI 加密保存；環境變數仍優先。
- 裝置授權流程可取消並可回報進度（`authorize_device_with`）。
- `mount` 功能可用 Cargo feature 關閉，方便在非 MSVC 環境檢查 GUI／邏輯程式碼。

# v0.6.3

- Fix WinFsp `DirInfo` const-generic inference by explicitly selecting `DirInfo::<255>`.
- Bump package version to 0.6.3.

# 更新紀錄

## v0.6.2

- 修正 Windows DPAPI 型別：windows 0.62 使用 `CRYPT_INTEGER_BLOB`，不再匯入不存在的 `DATA_BLOB`。
- 將 `anyhow::Context` trait 明確匯入 WinFsp 模組，修正 `Option`／`Result` 的 `.context(...)` 方法解析。
- 匯入 WinFsp `WideNameInfo` trait，修正 `DirInfo::set_name` 方法解析。
- 明確指定 `FileSystemHost<TeraBoxFileSystem, FineGuard>`，消除 `start()` 在 FineGuard／CoarseGuard 之間的歧義。
- 修正覆寫檔案時鎖定本機暫存檔的可變借用。
- 重新命名時先複製新檔名，避免在路徑仍被借用時移動 `new_path`。
- 移除 Windows 編譯目標上未使用的 `anyhow::Result` 匯入。


## v0.6.1

- 為雲端檔案列表加入 MD5 欄位，並用 `fs_id`、大小、修改時間與可取得的 MD5 建立本機寫入基準。
- 覆寫既有檔案前，先繞過短期目錄快取重新查詢遠端版本；若偵測到雲端版本已變更，取消上傳以降低多端修改造成的資料覆蓋風險。
- 成功上傳後更新開啟中檔案的遠端版本基準，支援同一 handle 後續再次寫入時重新檢查。
- 本機快取鍵加入 `fs_id` 與 MD5，避免遠端內容變更但大小／時間相同時繼續使用舊快取。
- 排除 Windows 不允許或無法穩定表示的雲端檔名；單一特殊名稱不再導致整個資料夾列舉失敗。
- 上傳失敗 log 記錄暫存檔與雲端路徑，並說明可用 CLI `upload` 手動重試。
- 更新 CLI 使用說明、README 及 Windows 建置指南，刪除與目前可寫入掛載功能矛盾的唯讀說明。

## v0.6.0

- 掛載期間新增背景 Token 檢查：每 20 秒檢查一次，接近到期才呼叫官方 Refresh Token 流程。
- Refresh Token 輪替後，先把新 Token 透過 Windows DPAPI 加密保存，再查詢並保存 API／上傳網域資訊。
- 若網域查詢或持久化暫時失敗，背景工作會保留狀態並重試，不會立即重用已輪替的舊 Refresh Token。
- WinFsp Volume 改為可寫入：支援建立新檔案、寫入、截斷／調整檔案大小、flush 時上傳。
- 開啟既有檔案的寫入要求時，先下載到帳號獨立的暫存檔；變更後以官方文件記載的 `rtype=3` 覆寫模式提交。
- 新檔案使用 `rtype=1` create-only 模式，避免意外覆蓋同名雲端檔案。
- 新增檔案總管刪除 callback，並在 cleanup 階段處理遠端刪除。
- 新增同一雲端資料夾內的重新命名 callback；拒絕取代既有項目及跨目錄重新命名。
- 未成功上傳的暫存檔會留在帳號 cache，避免關閉時靜默丟棄資料。
- 明確拒絕透過檔案總管建立資料夾：官方 Open Platform 文件沒有清楚列出建立目錄 endpoint／參數。

## v0.5.2

- 依官方文件改用 `/openapi/api/download` 取得檔案 `dlink`；支援 `fs_id` 為字串或數字，並核對回傳項目。
- 限制下載連結必須來自 HTTPS `terabox.com` 官方網域，避免把 access token 傳送至非預期主機。
- 新增下載端點回應、檔案 ID 解析及下載網域限制測試。

## v0.5.1

- 修正 `create` 的衝突策略：改用 TeraBox 官方文件記載的 `rtype=1`，不使用未文件化的 `rtype=0`。
- OAuth 與 API 網域改用 HTTPS URL 解析及嚴格檢查，拒絕額外路徑、帳密、連接埠及查詢參數。
- 列表 API 若未提供 `has_more`，會依每頁筆數是否達 100 筆繼續讀取，避免只顯示第一頁。
- 檔案列表兼容 `server_filename`／`filename` 欄位差異。
- 修正檔案下載：同時解析 `filemetas.info` 與獨立 `dlink` 陣列，並依官方要求將 `access_tokens` 加到下載網址。
- `filemetas.target` 依官方格式先編碼路徑中的斜線，再由 HTTP client 編碼整個 JSON 查詢值。
- 修正 Windows DPAPI 輸出記憶體釋放：使用 `Win32::Foundation::LocalFree(HLOCAL)`，符合 windows 0.62 API。
- 移除不再需要的 `Win32_System_Memory` feature。

## v0.5.0

- 將 `mount <UUID>` 接到真正的 WinFsp `FileSystemHost`，不再執行舊的 stub error。
- 加入唯讀 filesystem callbacks：依雲端目錄資料建立 `DirBuffer`，支援檔案資訊、開啟、讀取與容量查詢。
- 檔案讀取使用每帳號獨立 cache；首次開啟時完整下載檔案，再由 WinFsp 讀取。
- 新增目錄快取與檔案 cache 到期檢查，並檢查遠端檔案大小。
- 加入目錄列舉 pattern 的 `*` / `?` 比對。
- `get_volume_info` 使用 TeraBox `/openapi/api/quota` 的總容量與已使用容量。
- 修正 `filemetas` 回應欄位，讀取文件中的 `info`，並兼容舊格式 `list`。
- 修正 Token 資訊的使用者 ID 字串轉換，避免保存 JSON 引號。
- 移除未實作且會誤導的 `TeraBoxProvider` / `CloudProvider` stub。
- `mount` 使用帳號已儲存 Session，必要時先刷新 Token，並在 Ctrl+C 後停止 dispatcher 及卸載磁碟。
- 加入官方 `filemanager` 的雲端複製指令 `remote-copy`。
- 強制所有遠端路徑落在 TeraBox 分配的 `/From: Other Device/` 應用程式子目錄，拒絕過寬的根目錄設定。
- `filemetas` 下載回應新增遠端檔案大小核對；分片序號兼容 JSON 數字與字串格式。
- 改善 WinFsp 路徑查找錯誤映射，網路/API 錯誤不再一律顯示為「檔案不存在」。
- 更新 Windows 使用、建置及限制說明。
- 移除原先與 WinFsp Rust crate GPL-3.0 標示不相符的 MIT package metadata，並在文件提醒散布前確認授權。

## v0.4.0 既有功能

- 官方 Open Platform 三步驟分片上傳：`precreate`、`superfile2`、`create`。
- 使用 Token 資訊中的帳號專屬 `upload_domain` 上傳分片。
- 逐片 MD5 驗證，並在建立雲端檔案前再次檢查來源檔案。
- `create` 使用官方文件記載的 `rtype=1`，避免衝突時自動改名或覆寫。
- CLI 雲端刪除、重新命名與移動。刪除要求輸入 `DELETE`。

## 尚未完成／尚未驗證

- 檔案總管建立資料夾：公開 Open Platform 文件沒有足夠明確的建立資料夾請求參數。
- 檔案總管跨資料夾移動；目前同資料夾重新命名由 WinFsp callback 處理，跨資料夾移動可用 CLI `remote-move`。
- 上傳失敗暫存檔尚無自動復原命令。
- 覆寫前版本檢查不是 API 原子條件提交，檢查與提交間仍存在競爭窗口。
- 真實 TeraBox 帳號端到端 API 測試及 Windows 10/11 實機掛載驗證。
- Windows EXE 編譯；目前只能提供可供 Windows runner 編譯的原始碼。
