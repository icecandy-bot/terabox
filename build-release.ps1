# 一鍵建置：編譯兩個 exe，並把 exe + 文件 + 原始碼打包成一個 zip。
#
#   PowerShell -ExecutionPolicy Bypass -File .\build-release.ps1
#   PowerShell -ExecutionPolicy Bypass -File .\build-release.ps1 -SkipTests
#
# 需求：
#   * Rust stable（MSVC toolchain）與 Visual Studio Build Tools（C++ 桌面開發）
#   * WinFsp Runtime（掛載需要；https://winfsp.dev）
#   * cargo 需使用 MSVC target：rustup default stable-x86_64-pc-windows-msvc

param(
    [switch]$SkipTests,
    [string]$OutDir = "dist"
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location $root

# 讓 cargo 的輸出（UTF-8）在中文 console 也能正常顯示。
try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch { }

function Write-Step($text) {
    Write-Host ""
    Write-Host "==> $text" -ForegroundColor Cyan
}

Write-Step "檢查建置環境"
$cargo = Get-Command cargo -ErrorAction SilentlyContinue
if (-not $cargo) {
    # 剛安裝完 Rust 時 PATH 可能還沒更新，先找預設安裝位置。
    $cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
    if (Test-Path (Join-Path $cargoBin "cargo.exe")) {
        $env:Path = "$cargoBin;$env:Path"
        $cargo = Get-Command cargo -ErrorAction SilentlyContinue
    }
}
if (-not $cargo) {
    throw "找不到 cargo。請先安裝 Rust：https://rustup.rs（安裝後請重新開機或重開視窗）"
}

# winfsp-sys 只支援 MSVC target，gnu toolchain 一定失敗，先擋下來給出可行指令。
$hostLine = (& rustc -vV) | Where-Object { $_ -like 'host:*' } | Select-Object -First 1
$hostTriple = if ($hostLine) { ($hostLine -replace '^host:\s*', '').Trim() } else { '' }
if ($hostTriple -and $hostTriple -notmatch 'msvc') {
    throw "目前的 Rust toolchain 是 $hostTriple，但 WinFsp 只支援 MSVC。請先執行：rustup default stable-x86_64-pc-windows-msvc"
}

$version = (Select-String -Path "Cargo.toml" -Pattern '^version = "(.*)"').Matches[0].Groups[1].Value
Write-Host "專案版本：$version"
Write-Host ("cargo：" + (& cargo --version))

# WinFsp 只有執行時才需要；建置仍需 WinFsp SDK（winfsp crate 會連結 winfsp-x64.lib）。
$winfspInstalled = Test-Path (Join-Path ${env:ProgramFiles(x86)} "WinFsp\bin\winfsp-x64.dll")
if (-not $winfspInstalled) {
    Write-Warning "找不到 WinFsp（${env:ProgramFiles(x86)}\WinFsp）。建置可能失敗，執行時也無法掛載磁碟。請安裝 https://winfsp.dev"
}

if (-not $SkipTests) {
    Write-Step "執行測試"
    cargo test --release
    if ($LASTEXITCODE -ne 0) { throw "測試失敗，已中止" }
}

Write-Step "編譯 release exe"
cargo build --release
if ($LASTEXITCODE -ne 0) { throw "編譯失敗，已中止" }

Write-Step "整理輸出到 $OutDir"
if (Test-Path $OutDir) { Remove-Item $OutDir -Recurse -Force }
New-Item -ItemType Directory -Path $OutDir | Out-Null

$exes = @(
    "target\release\terabox-drive-manager.exe",
    "target\release\terabox-drive-agent.exe"
)
foreach ($exe in $exes) {
    if (-not (Test-Path $exe)) { throw "找不到 $exe（是否啟用了預設 features？）" }
    Copy-Item $exe $OutDir
}

Get-ChildItem -Filter "*.md" | Copy-Item -Destination $OutDir
Copy-Item "build-release.ps1" $OutDir
Copy-Item "build-release.cmd" $OutDir
# 讓使用者拿到 zip 就知道怎麼驗：測試清單與更新紀錄已在 *.md 裡。


Write-Step "附上原始碼"
$sourceDir = Join-Path $OutDir "source"
New-Item -ItemType Directory -Path $sourceDir | Out-Null
$skip = @("target", ".git", $OutDir)
Get-ChildItem -Force | Where-Object { $skip -notcontains $_.Name } | ForEach-Object {
    Copy-Item $_.FullName -Destination $sourceDir -Recurse
}

$zip = Join-Path (Get-Location) "TeraBoxDriveAgent-windows-x64-v$version.zip"
if (Test-Path $zip) { Remove-Item $zip -Force }
Write-Step "打包 $zip"
Compress-Archive -Path (Join-Path $OutDir "*") -DestinationPath $zip -Force

Write-Step "完成"
Write-Host ("exe：" + (Resolve-Path (Join-Path $OutDir "terabox-drive-manager.exe")))
Write-Host ("zip：" + $zip)
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash
Write-Host ("SHA256：" + $hash)
$hash | Out-File (Join-Path $OutDir "SHA256.txt") -Encoding utf8
Write-Host "把 zip 解壓後直接執行 terabox-drive-manager.exe 即可。第一次使用前請先看 TESTING_CHECKLIST.md，用測試檔案驗證上傳／刪除。" -ForegroundColor Green
