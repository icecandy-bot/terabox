//! WinFsp filesystem adapter.
//!
//! v0.8 mounts the granted TeraBox application directory as a drive. Directory
//! enumeration is cached briefly and files are staged in the account cache.
//! File writes are uploaded on flush. Remote directory creation works for
//! cookie logins (web API); the public Open Platform docs do not define a
//! folder-create endpoint, so OAuth logins still report it as unsupported.
//! Deletes are verified against the cloud: a failed delete is reported on
//! the account card and the directory cache is invalidated, so the file
//! reappears instead of silently "coming back" later. Renames may now
//! cross folders (move + rename) instead of being rejected.
//!
//! v0.8.3: a file that has been created locally but not yet uploaded is
//! kept in an in-memory overlay (`crate::local_overlay`) so `lookup()` and
//! directory listings can see it immediately. Before this, only the cloud
//! was consulted, so a file Explorer had just created answered "does not
//! exist" until its upload finished — which is why folders (created in
//! the cloud at once) worked while every file copy failed.

#![cfg(windows)]

use anyhow::Context;
use crate::{
    local_overlay::{LocalEntry, LocalOverlay},
    oauth::{self, OAuthConfig, StoredSession},
    provider::{self, RemoteEntry},
    mount::SessionPersister,
};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use winfsp::{
    filesystem::{DirBuffer, DirInfo, FileInfo, FileSecurity, FileSystemContext, OpenFileInfo, VolumeInfo, WideNameInfo},
    host::{FileSystemHost, VolumeParams},
    FspError, U16CStr,
};
use winfsp_sys::FILE_ACCESS_RIGHTS;
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_GEN_FAILURE};

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const CREATE_OPTION_DIRECTORY_FILE: u32 = 0x0000_0001;
const ACCESS_WRITE_DATA: u32 = 0x0000_0002;
const ACCESS_APPEND_DATA: u32 = 0x0000_0004;
const ACCESS_GENERIC_WRITE: u32 = 0x4000_0000;
const FILETIME_EPOCH_DELTA_SECS: u64 = 11_644_473_600;
const DIRECTORY_CACHE_TTL: Duration = Duration::from_secs(8);
const FILE_CACHE_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Clone)]
struct CachedDirectory {
    created_at: Instant,
    entries: Vec<RemoteEntry>,
}

#[derive(Clone, Debug)]
struct RemoteFingerprint {
    fs_id: Option<u64>,
    size: u64,
    modified_unix: i64,
    md5: Option<String>,
}

impl RemoteFingerprint {
    fn from_entry(entry: &RemoteEntry) -> Self {
        Self {
            fs_id: entry.fs_id,
            size: entry.size,
            modified_unix: entry.modified_unix,
            md5: entry.md5.clone(),
        }
    }

    fn matches(&self, entry: &RemoteEntry) -> bool {
        self.fs_id == entry.fs_id
            && self.size == entry.size
            && self.modified_unix == entry.modified_unix
            && match (&self.md5, &entry.md5) {
                (Some(expected), Some(actual)) => expected == actual,
                // If the API omitted MD5 at open time, the weaker fs_id/size/time
                // fingerprint is still checked. If it previously supplied MD5,
                // a later missing MD5 is treated as a conflict.
                (None, None) => true,
                _ => false,
            }
    }
}

#[derive(Clone)]
struct PendingUpload {
    path: PathBuf,
    replace_existing: bool,
    dirty: bool,
    base: Option<RemoteFingerprint>,
}

pub struct CloudHandle {
    relative_path: Mutex<String>,
    entry: RwLock<RemoteEntry>,
    /// The staging file of a write handle (or the opened cache file).
    file: Option<Mutex<File>>,
    /// Read-only handles do not download anything when they are opened: Windows
    /// opens files for delete, rename and property queries too, and downloading
    /// the whole file for those made them look broken. The cache file is
    /// fetched on the first `read` instead.
    read_file: Mutex<Option<File>>,
    pending_upload: Mutex<Option<PendingUpload>>,
    delete_requested: std::sync::atomic::AtomicBool,
    delete_handled: std::sync::atomic::AtomicBool,
    delete_succeeded: std::sync::atomic::AtomicBool,
    /// The underlying error when a delete failed, so `close()` can report
    /// the real reason (TeraBox errno / network error / verification
    /// timeout) instead of a generic "still in the cloud" message.
    delete_error: Mutex<Option<String>>,
    dir_buffer: DirBuffer,
}

pub struct TeraBoxFileSystem {
    session: Arc<RwLock<StoredSession>>,
    app_root: String,
    cache_dir: PathBuf,
    volume_label: String,
    directories: RwLock<HashMap<String, CachedDirectory>>,
    cache_download_lock: Mutex<()>,
    quota_cache: Mutex<Option<(Instant, u64, u64)>>,
    /// Files created / opened for editing locally but not yet confirmed
    /// in the cloud. See `crate::local_overlay` for why this exists.
    local: RwLock<LocalOverlay>,
}

impl TeraBoxFileSystem {
    pub fn new(
        session: Arc<RwLock<StoredSession>>,
        app_root: impl Into<String>,
        cache_dir: impl Into<PathBuf>,
        volume_label: impl Into<String>,
    ) -> anyhow::Result<Self> {
        let cache_dir = cache_dir.into();
        fs::create_dir_all(&cache_dir)?;
        Ok(Self {
            session,
            app_root: app_root.into(),
            cache_dir,
            volume_label: volume_label.into(),
            directories: RwLock::new(HashMap::new()),
            cache_download_lock: Mutex::new(()),
            quota_cache: Mutex::new(None),
            local: RwLock::new(LocalOverlay::new()),
        })
    }

    fn session_snapshot(&self) -> anyhow::Result<StoredSession> {
        self.session
            .read()
            .map(|session| session.clone())
            .map_err(|_| anyhow::anyhow!("TeraBox Session 鎖已中毒"))
    }

    // --- local overlay helpers (best-effort: a poisoned overlay lock
    // must never take the whole drive down, so failures are ignored) ---
    fn local_get(&self, path: &str) -> Option<LocalEntry> {
        self.local.read().ok().and_then(|overlay| overlay.get(path))
    }

    fn local_staged(&self, path: &str) -> Option<PathBuf> {
        self.local.read().ok().and_then(|overlay| overlay.staged_path(path))
    }

    fn local_insert(&self, path: &str, entry: LocalEntry) {
        if let Ok(mut overlay) = self.local.write() {
            overlay.insert(path.to_string(), entry);
        }
    }

    fn local_remove(&self, path: &str) {
        if let Ok(mut overlay) = self.local.write() {
            overlay.remove(path);
        }
    }

    fn local_rename(&self, old_path: &str, new_path: &str) {
        if let Ok(mut overlay) = self.local.write() {
            overlay.rename(old_path, new_path);
        }
    }

    fn local_update_size(&self, path: &str, size: u64) {
        if let Ok(mut overlay) = self.local.write() {
            overlay.update_size(path, size);
        }
    }

    fn list_directory(&self, relative: &str) -> anyhow::Result<Vec<RemoteEntry>> {
        if let Some(cached) = self.directories.read().map_err(|_| anyhow::anyhow!("目錄快取鎖已中毒"))?.get(relative) {
            if cached.created_at.elapsed() < DIRECTORY_CACHE_TTL {
                // Merge the overlay here (not into the cache): a
                // just-created file must show up even while the cloud
                // listing is still cached.
                let cloud = cached.entries.clone();
                let merged = match self.local.read() {
                    Ok(overlay) => overlay.merge_into(relative, cloud),
                    Err(_) => cloud,
                };
                return Ok(merged);
            }
        }
        let session = self.session_snapshot()?;
        let entries = provider::list_remote_directory(&session, &self.app_root, relative)?;
        self.directories.write().map_err(|_| anyhow::anyhow!("目錄快取鎖已中毒"))?.insert(
            relative.to_string(),
            CachedDirectory { created_at: Instant::now(), entries: entries.clone() },
        );
        let merged = match self.local.read() {
            Ok(overlay) => overlay.merge_into(relative, entries),
            Err(_) => entries,
        };
        Ok(merged)
    }

    fn refresh_directory(&self, relative: &str) -> anyhow::Result<Vec<RemoteEntry>> {
        let session = self.session_snapshot()?;
        let entries = provider::list_remote_directory(&session, &self.app_root, relative)?;
        self.directories.write().map_err(|_| anyhow::anyhow!("目錄快取鎖已中毒"))?.insert(
            relative.to_string(),
            CachedDirectory { created_at: Instant::now(), entries: entries.clone() },
        );
        Ok(entries)
    }

    fn lookup_fresh(&self, relative: &str) -> anyhow::Result<RemoteEntry> {
        if relative.is_empty() {
            return self.lookup(relative);
        }
        let (parent, basename) = split_parent(relative);
        self.refresh_directory(parent)?
            .into_iter()
            .find(|item| item.name == basename || item.name.eq_ignore_ascii_case(basename))
            .ok_or_else(|| anyhow::anyhow!("雲端項目不存在：{relative}"))
    }

    fn lookup(&self, relative: &str) -> anyhow::Result<RemoteEntry> {
        if relative.is_empty() {
            return Ok(RemoteEntry {
                name: self.volume_label.clone(),
                fs_id: None,
                is_dir: true,
                size: 0,
                modified_unix: 0,
                md5: None,
            });
        }
        // A file created locally but not yet uploaded is not in any cloud
        // listing yet; without this check Explorer's second open of the
        // just-created file failed with "does not exist".
        if let Some(local) = self.local_get(relative) {
            return Ok(local.entry);
        }
        let (parent, basename) = split_parent(relative);
        self.list_directory(parent)?
            .into_iter()
            .find(|item| item.name == basename || item.name.eq_ignore_ascii_case(basename))
            .ok_or_else(|| anyhow::anyhow!("雲端項目不存在：{relative}"))
    }

    fn cached_file(&self, relative: &str, entry: &RemoteEntry) -> anyhow::Result<PathBuf> {
        anyhow::ensure!(!entry.is_dir, "資料夾不能當作檔案讀取");
        let _guard = self.cache_download_lock.lock().map_err(|_| anyhow::anyhow!("下載快取鎖已中毒"))?;
        let fingerprint = format!(
            "{relative}\n{:?}\n{}\n{}\n{:?}",
            entry.fs_id, entry.size, entry.modified_unix, entry.md5
        );
        let cache_path = self.cache_dir.join(format!("{:x}.blob", md5::compute(fingerprint.as_bytes())));
        if cache_path.exists() {
            let metadata = fs::metadata(&cache_path)?;
            let age = metadata.modified().ok()
                .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
                .unwrap_or(FILE_CACHE_TTL + Duration::from_secs(1));
            if metadata.len() == entry.size && age < FILE_CACHE_TTL {
                return Ok(cache_path);
            }
            fs::remove_file(&cache_path)?;
        }
        let session = self.session_snapshot()?;
        provider::download_file_to(&session, &self.app_root, relative, &cache_path)?;
        let downloaded_size = fs::metadata(&cache_path)?.len();
        anyhow::ensure!(downloaded_size == entry.size, "快取檔大小與雲端檔案資訊不一致");
        Ok(cache_path)
    }

    fn quota(&self) -> anyhow::Result<(u64, u64)> {
        if let Some((at, total, used)) = *self.quota_cache.lock().map_err(|_| anyhow::anyhow!("容量快取鎖已中毒"))? {
            if at.elapsed() < Duration::from_secs(60) {
                return Ok((total, used));
            }
        }
        let session = self.session_snapshot()?;
        let (total, used) = provider::query_quota(&session)?;
        *self.quota_cache.lock().map_err(|_| anyhow::anyhow!("容量快取鎖已中毒"))? = Some((Instant::now(), total, used));
        Ok((total, used))
    }

    fn invalidate_directory(&self, relative: &str) {
        if let Ok(mut directories) = self.directories.write() {
            directories.remove(relative);
        }
    }

    fn flush_pending_upload(&self, context: &CloudHandle) -> anyhow::Result<()> {
        let mut pending_guard = context.pending_upload
            .lock()
            .map_err(|_| anyhow::anyhow!("上傳狀態鎖已中毒"))?;
        let Some(pending) = pending_guard.as_mut() else {
            return Ok(());
        };
        if !pending.dirty {
            return Ok(());
        }

        let file = context.file.as_ref().context("待上傳項目沒有本機暫存檔")?;
        file.lock().map_err(|_| anyhow::anyhow!("檔案鎖已中毒"))?.sync_all()?;
        let relative_path = context.relative_path
            .lock()
            .map_err(|_| anyhow::anyhow!("檔案路徑鎖已中毒"))?
            .clone();
        let session = self.session_snapshot()?;
        let (parent, _) = split_parent(&relative_path);
        if pending.replace_existing {
            let expected = pending.base.as_ref()
                .context("缺少雲端檔案基準資訊；為避免覆蓋其他裝置的新版本，請關閉並重新開啟檔案後再試")?;
            // Bypass the short directory cache before a destructive overwrite.
            let current = self.lookup_fresh(&relative_path)?;
            anyhow::ensure!(
                expected.matches(&current),
                "雲端檔案已被其他裝置修改；為避免覆蓋新版本，本次上傳已取消，請重新開啟檔案後再編輯"
            );
            provider::replace_file_from(&session, &self.app_root, &pending.path, &relative_path)?;
        } else {
            provider::upload_file_from(&session, &self.app_root, &pending.path, &relative_path)?;
        }
        pending.replace_existing = true;
        // Refresh the directory from the API before storing the next baseline.
        // This is deliberately a network query rather than a cache read.
        // Refresh the fingerprint so another write through the same open handle
        // can safely detect changes made by other clients after this upload.
        // A directory listing can lag a moment behind `create`; re-check a few
        // times before reporting a lost upload.
        let mut refreshed = self.lookup_fresh(&relative_path);
        for delay_ms in [200u64, 600, 1500, 3000] {
            if refreshed.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(delay_ms));
            refreshed = self.lookup_fresh(&relative_path);
        }
        match refreshed {
            Ok(updated) => {
                // Upload confirmed in the cloud: the overlay entry is no
                // longer needed; the cloud listing takes over from here.
                self.local_remove(&relative_path);
                pending.dirty = false;
                pending.base = Some(RemoteFingerprint::from_entry(&updated));
                if let Ok(mut entry) = context.entry.write() {
                    *entry = updated;
                }
                Ok(())
            }
            // The upload was acknowledged but the object never appeared. Report
            // it instead of dropping the file silently, so the copy fails in
            // Explorer and the reason reaches the log.
            Err(error) if error.to_string().contains("不存在") => {
                pending.base = None;
                self.invalidate_directory(parent);
                anyhow::bail!(
                    "TeraBox 回報上傳完成，但雲端沒有出現「{relative_path}」，檔案未被建立"
                )
            }
            // A read-back hiccup must not lose the staged copy: keep the upload
            // pending so `close` retries it.
            Err(_) => {
                pending.base = None;
                self.invalidate_directory(parent);
                Ok(())
            }
        }
    }
}

/// What a WinFsp rename has to do on the cloud. Same-folder is a plain
/// rename; a different parent is a move (keeping the name) followed, when
/// the name also changed, by a rename in the new folder.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RenamePlan {
    SamePath,
    RenameInPlace,
    MoveOnly { new_parent: String },
    MoveAndRename { new_parent: String, new_name: String },
}

fn rename_plan(old_path: &str, new_path: &str) -> RenamePlan {
    if old_path == new_path {
        return RenamePlan::SamePath;
    }
    let (old_parent, old_name) = split_parent(old_path);
    let (new_parent, new_name) = split_parent(new_path);
    if old_parent == new_parent {
        RenamePlan::RenameInPlace
    } else if old_name == new_name {
        RenamePlan::MoveOnly { new_parent: new_parent.to_string() }
    } else {
        RenamePlan::MoveAndRename { new_parent: new_parent.to_string(), new_name: new_name.to_string() }
    }
}

fn split_parent(relative: &str) -> (&str, &str) {
    match relative.rsplit_once('/') {
        Some((parent, name)) => (parent, name),
        None => ("", relative),
    }
}

fn wildcard_matches(pattern: &str, name: &str) -> bool {
    if pattern.is_empty() || pattern == "*" || pattern == "*.*" {
        return true;
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let mut previous = vec![false; name.len() + 1];
    previous[0] = true;

    for token in pattern {
        let mut current = vec![false; name.len() + 1];
        if token == '*' {
            current[0] = previous[0];
            for index in 1..=name.len() {
                current[index] = previous[index] || current[index - 1];
            }
        } else {
            for index in 1..=name.len() {
                let matches = token == '?' || token.to_lowercase().to_string() == name[index - 1].to_lowercase().to_string();
                current[index] = previous[index - 1] && matches;
            }
        }
        previous = current;
    }
    previous[name.len()]
}

fn fs_path(file_name: &U16CStr) -> anyhow::Result<String> {
    let raw = file_name.to_string_lossy();
    let relative = raw.trim_matches('\\').replace('\\', "/");
    if relative.is_empty() {
        return Ok(String::new());
    }
    for part in relative.split('/') {
        anyhow::ensure!(is_windows_component_representable(part), "Windows 路徑含有無法表示的檔名部分：{part}");
    }
    Ok(relative)
}

fn is_windows_component_representable(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.ends_with(' ')
        || name.ends_with('.')
        || name.chars().any(|ch| ch <= '\u{1f}' || matches!(ch, '<' | '>' | ':' | '\"' | '/' | '\\' | '|' | '?' | '*'))
    {
        return false;
    }
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(|ch| ch == ' ' || ch == '.').to_ascii_uppercase();
    !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !(stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
}

fn file_attributes(entry: &RemoteEntry) -> u32 {
    if entry.is_dir { FILE_ATTRIBUTE_DIRECTORY } else { FILE_ATTRIBUTE_NORMAL }
}

fn unix_seconds_to_filetime(seconds: i64) -> u64 {
    (seconds.max(0) as u64).saturating_add(FILETIME_EPOCH_DELTA_SECS).saturating_mul(10_000_000)
}

fn populate_file_info(target: &mut FileInfo, entry: &RemoteEntry) {
    let modified = unix_seconds_to_filetime(entry.modified_unix);
    target.file_attributes = file_attributes(entry);
    target.file_size = if entry.is_dir { 0 } else { entry.size };
    target.allocation_size = target.file_size;
    target.creation_time = modified;
    target.last_access_time = modified;
    target.last_write_time = modified;
    target.change_time = modified;
    target.index_number = entry.fs_id.unwrap_or(0);
    target.hard_links = 0;
    target.reparse_tag = 0;
    target.ea_size = 0;
}

fn map_lookup_error(error: &anyhow::Error) -> FspError {
    // A lookup of a path that no longer exists (or whose parent is
    // gone) is a plain FILE_NOT_FOUND: Explorer looks up deleted paths
    // all the time while refreshing, and reporting those as generic
    // failures made deletes look broken and filled the GUI's
    // "最近一次操作失敗" with "TeraBox 錯誤 -9".
    if crate::webapi::is_not_found_message(&error.to_string()) {
        FspError::WIN32(ERROR_FILE_NOT_FOUND.0)
    } else {
        tracing::warn!("TeraBox WinFsp lookup failed: {error:#}");
        crate::manager::record_error(format!("{error:#}"));
        FspError::WIN32(ERROR_GEN_FAILURE.0)
    }
}

fn map_io_error(error: &anyhow::Error) -> FspError {
    tracing::warn!("TeraBox WinFsp operation failed: {error:#}");
    crate::manager::record_error(format!("{error:#}"));
    FspError::WIN32(ERROR_GEN_FAILURE.0)
}

impl FileSystemContext for TeraBoxFileSystem {
    type FileContext = CloudHandle;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _security_descriptor: Option<&mut [std::ffi::c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> winfsp::Result<FileSecurity> {
        let path = fs_path(file_name).map_err(|e| map_lookup_error(&e))?;
        let entry = self.lookup(&path).map_err(|e| map_lookup_error(&e))?;
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes: file_attributes(&entry),
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        _create_options: u32,
        granted_access: FILE_ACCESS_RIGHTS,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        let path = fs_path(file_name).map_err(|e| map_lookup_error(&e))?;
        let entry = self.lookup(&path).map_err(|e| map_lookup_error(&e))?;
        let mut pending_upload = None;
        let wants_write = granted_access & (ACCESS_WRITE_DATA | ACCESS_APPEND_DATA | ACCESS_GENERIC_WRITE) != 0;
        let local = self.local_get(&path);
        let file = if entry.is_dir {
            None
        } else if wants_write {
            if let Some(local) = &local {
                // The file already has a staged copy (created by create(),
                // or opened for editing by another handle). Reuse that same
                // file instead of downloading a cloud object that may not
                // exist yet — this is the second open Explorer does during
                // a copy, and downloading it used to fail the whole copy.
                let Some(staged) = local.staged.clone() else {
                    return Err(FspError::WIN32(ERROR_GEN_FAILURE.0));
                };
                let file = OpenOptions::new().read(true).write(true).open(&staged)
                    .map_err(|e| FspError::WIN32(e.raw_os_error().unwrap_or(ERROR_GEN_FAILURE.0 as i32) as u32))?;
                pending_upload = Some(PendingUpload {
                    path: staged,
                    replace_existing: !local.is_new,
                    dirty: false,
                    base: if local.is_new { None } else { Some(RemoteFingerprint::from_entry(&entry)) },
                });
                Some(Mutex::new(file))
            } else {
                // Editing rewrites the whole object on flush, so the current content
                // has to be staged locally first.
                let cached = self.cached_file(&path, &entry).map_err(|e| map_io_error(&e))?;
                let staged = self.cache_dir.join(format!("pending-{}.upload", uuid::Uuid::new_v4()));
                fs::copy(&cached, &staged).map_err(|e| FspError::WIN32(e.raw_os_error().unwrap_or(ERROR_GEN_FAILURE.0 as i32) as u32))?;
                let file = OpenOptions::new().read(true).write(true).open(&staged)
                    .map_err(|e| FspError::WIN32(e.raw_os_error().unwrap_or(ERROR_GEN_FAILURE.0 as i32) as u32))?;
                // Remember the staged copy so a second handle opens the
                // same file instead of making a competing copy.
                self.local_insert(&path, LocalEntry { entry: entry.clone(), staged: Some(staged.clone()), is_new: false });
                pending_upload = Some(PendingUpload {
                    path: staged,
                    replace_existing: true,
                    dirty: false,
                    base: Some(RemoteFingerprint::from_entry(&entry)),
                });
                Some(Mutex::new(file))
            }
        } else if let Some(local) = &local {
            // Read-only open of a not-yet-uploaded file: read its staged
            // copy. (Without this, read() would try to download a cloud
            // object that does not exist yet.)
            match local.staged.clone().map(|staged| File::open(&staged)) {
                Some(Ok(file)) => Some(Mutex::new(file)),
                // Staged file vanished; fall through to the cloud download
                // path, which will report the real problem.
                _ => None,
            }
        } else {
            // Downloads are deferred to the first read.
            None
        };
        populate_file_info(file_info.as_mut(), &entry);
        Ok(CloudHandle {
            relative_path: Mutex::new(path),
            entry: RwLock::new(entry),
            file,
            read_file: Mutex::new(None),
            pending_upload: Mutex::new(pending_upload),
            delete_requested: std::sync::atomic::AtomicBool::new(false),
            delete_handled: std::sync::atomic::AtomicBool::new(false),
            delete_succeeded: std::sync::atomic::AtomicBool::new(false),
            delete_error: Mutex::new(None),
            dir_buffer: DirBuffer::new(),
        })
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: FILE_ACCESS_RIGHTS,
        file_attributes: winfsp_sys::FILE_FLAGS_AND_ATTRIBUTES,
        _security_descriptor: Option<&[std::ffi::c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        let path = fs_path(file_name).map_err(|e| map_lookup_error(&e))?;
        if path.is_empty() {
            return Err(FspError::WIN32(ERROR_ACCESS_DENIED.0));
        }
        if (create_options & CREATE_OPTION_DIRECTORY_FILE) != 0 || (file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            let session = self.session_snapshot().map_err(|e| map_io_error(&e))?;
            if session.cookie.is_none() {
                tracing::warn!("TeraBox 公開 Open Platform 沒有建立資料夾的端點，拒絕建立資料夾");
                return Err(FspError::WIN32(ERROR_ACCESS_DENIED.0));
            }
            let (parent, basename) = split_parent(&path);
            let existing = self.list_directory(parent).map_err(|e| map_io_error(&e))?;
            if existing.iter().any(|item| item.name.eq_ignore_ascii_case(basename)) {
                return Err(FspError::WIN32(ERROR_ACCESS_DENIED.0));
            }
            provider::create_remote_directory(&session, &self.app_root, &path).map_err(|e| map_io_error(&e))?;
            self.local_remove(&path);
            self.invalidate_directory(parent);
            let entry = RemoteEntry {
                name: basename.to_string(),
                fs_id: None,
                is_dir: true,
                size: 0,
                modified_unix: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64,
                md5: None,
            };
            populate_file_info(file_info.as_mut(), &entry);
            return Ok(CloudHandle {
                relative_path: Mutex::new(path),
                entry: RwLock::new(entry),
                file: None,
                read_file: Mutex::new(None),
                pending_upload: Mutex::new(None),
                delete_requested: std::sync::atomic::AtomicBool::new(false),
                delete_handled: std::sync::atomic::AtomicBool::new(false),
                delete_succeeded: std::sync::atomic::AtomicBool::new(false),
                delete_error: Mutex::new(None),
                dir_buffer: DirBuffer::new(),
            });
        }
        let (parent, basename) = split_parent(&path);
        let entries = self.list_directory(parent).map_err(|e| map_io_error(&e))?;
        if entries.iter().any(|entry| entry.name.eq_ignore_ascii_case(basename)) {
            return Err(FspError::WIN32(ERROR_ACCESS_DENIED.0));
        }
        let staged = self.cache_dir.join(format!("pending-{}.upload", uuid::Uuid::new_v4()));
        let file = OpenOptions::new().create_new(true).read(true).write(true).open(&staged)
            .map_err(|e| FspError::WIN32(e.raw_os_error().unwrap_or(ERROR_GEN_FAILURE.0 as i32) as u32))?;
        let entry = RemoteEntry {
            name: basename.to_string(),
            fs_id: None,
            is_dir: false,
            size: 0,
            modified_unix: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64,
            md5: None,
        };
        // Register immediately: from this moment the file must be visible
        // to lookup() and directory listings, long before its upload.
        self.local_insert(&path, LocalEntry { entry: entry.clone(), staged: Some(staged.clone()), is_new: true });
        populate_file_info(file_info.as_mut(), &entry);
        Ok(CloudHandle {
            relative_path: Mutex::new(path),
            entry: RwLock::new(entry),
            file: Some(Mutex::new(file)),
            read_file: Mutex::new(None),
            pending_upload: Mutex::new(Some(PendingUpload {
                path: staged,
                replace_existing: false,
                dirty: true,
                base: None,
            })),
            delete_requested: std::sync::atomic::AtomicBool::new(false),
            delete_handled: std::sync::atomic::AtomicBool::new(false),
            delete_succeeded: std::sync::atomic::AtomicBool::new(false),
            delete_error: Mutex::new(None),
            dir_buffer: DirBuffer::new(),
        })
    }

    fn flush(
        &self,
        context: Option<&Self::FileContext>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        if let Some(context) = context {
            self.flush_pending_upload(context).map_err(|e| map_io_error(&e))?;
            let mut entry = context.entry.read().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?.clone();
            if let Some(file) = context.file.as_ref() {
                if let Ok(file) = file.lock() {
                    if let Ok(metadata) = file.metadata() {
                        entry.size = metadata.len();
                    }
                }
            }
            populate_file_info(file_info, &entry);
        }
        Ok(())
    }

    fn write(
        &self,
        context: &Self::FileContext,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<u32> {
        let mut pending = context.pending_upload.lock().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
        let pending = pending.as_mut().ok_or_else(|| FspError::WIN32(ERROR_ACCESS_DENIED.0))?;
        let file = context.file.as_ref().ok_or_else(|| FspError::WIN32(ERROR_ACCESS_DENIED.0))?;
        let mut file = file.lock().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
        let current_size = file.metadata().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?.len();
        let target_offset = if write_to_eof { current_size } else { offset };
        if constrained_io && target_offset >= current_size {
            return Ok(0);
        }
        let write_len = if constrained_io {
            buffer.len().min(current_size.saturating_sub(target_offset) as usize)
        } else {
            buffer.len()
        };
        file.seek(SeekFrom::Start(target_offset)).map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
        let written = file.write(&buffer[..write_len]).map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
        pending.dirty = pending.dirty || written > 0;
        let size = file.metadata().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?.len();
        file_info.file_size = size;
        file_info.allocation_size = size;
        if let Ok(relative) = context.relative_path.lock() {
            self.local_update_size(relative.as_str(), size);
        }
        Ok(written.min(u32::MAX as usize) as u32)
    }

    fn overwrite(
        &self,
        context: &Self::FileContext,
        _file_attributes: winfsp_sys::FILE_FLAGS_AND_ATTRIBUTES,
        _replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let mut pending = context.pending_upload.lock().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
        let pending = pending.as_mut().ok_or_else(|| FspError::WIN32(ERROR_ACCESS_DENIED.0))?;
        let file = context.file.as_ref().ok_or_else(|| FspError::WIN32(ERROR_ACCESS_DENIED.0))?;
        let mut file = file.lock().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
        file.set_len(0).map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
        file.seek(SeekFrom::Start(0)).map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
        pending.dirty = true;
        file_info.file_size = 0;
        file_info.allocation_size = 0;
        if let Ok(relative) = context.relative_path.lock() {
            self.local_update_size(relative.as_str(), 0);
        }
        Ok(())
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let mut pending = context.pending_upload.lock().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
        let pending = pending.as_mut().ok_or_else(|| FspError::WIN32(ERROR_ACCESS_DENIED.0))?;
        let file = context.file.as_ref().ok_or_else(|| FspError::WIN32(ERROR_ACCESS_DENIED.0))?;
        let file = file.lock().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
        if !set_allocation_size {
            file.set_len(new_size).map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
            pending.dirty = true;
        }
        let actual_size = file.metadata().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?.len();
        file_info.file_size = actual_size;
        file_info.allocation_size = actual_size;
        if !set_allocation_size {
            if let Ok(relative) = context.relative_path.lock() {
                self.local_update_size(relative.as_str(), actual_size);
            }
        }
        Ok(())
    }

    fn set_delete(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        delete_file: bool,
    ) -> winfsp::Result<()> {
        context.delete_requested.store(delete_file, std::sync::atomic::Ordering::SeqCst);
        if !delete_file {
            context.delete_handled.store(false, std::sync::atomic::Ordering::SeqCst);
            context.delete_succeeded.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(())
    }

    fn cleanup(
        &self,
        context: &Self::FileContext,
        _file_name: Option<&U16CStr>,
        flags: u32,
    ) {
        // A delete can arrive two ways. DeleteFile/RemoveDirectory calls
        // SetDelete, which sets `delete_requested` above. But a file
        // opened with FILE_DELETE_ON_CLOSE — which is how Explorer
        // deletes in many flows — never gets a SetDelete call at all:
        // the WinFsp docs say so explicitly, and the delete is only
        // signalled by the FspCleanupDelete flag on Cleanup. The old
        // code ignored `flags` entirely, so every such delete was
        // silently dropped: Explorer reported success, `close()` saw no
        // delete requested, and the file came back on the next refresh.
        // Only the app's own delete button worked, because it calls the
        // cloud delete directly instead of going through WinFsp.
        // Setting the flag here makes `close()` treat a flag-delete
        // exactly like a SetDelete one (including reporting a failure).
        if winfsp::constants::FspCleanupFlags::FspCleanupDelete.is_flagged(flags) {
            context.delete_requested.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if !context.delete_requested.load(std::sync::atomic::Ordering::SeqCst)
            || context.delete_handled.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let pending = context.pending_upload.lock().ok().and_then(|value| value.clone());
        // A brand-new staged file that has never been uploaded has no remote
        // object to delete. `close` will discard its staged data.
        if pending.as_ref().map(|item| !item.replace_existing).unwrap_or(false) {
            let path = context.relative_path.lock().ok().map(|path| path.clone());
            if let Some(path) = path {
                self.local_remove(&path);
            }
            context.delete_succeeded.store(true, std::sync::atomic::Ordering::SeqCst);
            return;
        }
        let path = match context.relative_path.lock() {
            Ok(path) => path.clone(),
            Err(_) => return,
        };
        // A file that only exists in the overlay (deleted from another
        // handle before its upload) likewise has no cloud object.
        if self.local_get(&path).map(|local| local.is_new).unwrap_or(false) {
            self.local_remove(&path);
            let (parent, _) = split_parent(&path);
            self.invalidate_directory(parent);
            context.delete_succeeded.store(true, std::sync::atomic::Ordering::SeqCst);
            return;
        }
        match self.session_snapshot().and_then(|session| provider::delete_remote_path(&session, &self.app_root, &path)) {
            Ok(()) => {
                let (parent, _) = split_parent(&path);
                self.local_remove(&path);
                self.invalidate_directory(parent);
                context.delete_succeeded.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Err(error) => {
                // A failed delete used to be silent: WinFsp's cleanup has no
                // error return, Explorer removed the row, and the file
                // "came back" on the next refresh with no explanation.
                // Now the failure is shown on the account card, and the
                // directory cache is invalidated so the file reappears
                // immediately instead of looking deleted.
                let (parent, _) = split_parent(&path);
                self.invalidate_directory(parent);
                if let Ok(mut slot) = context.delete_error.lock() {
                    *slot = Some(format!("{error:#}"));
                }
                tracing::error!(error = %error, path = %path, "檔案總管刪除 TeraBox 項目失敗；檔案仍在雲端，本機暫存資料會保留");
                crate::manager::record_error(format!("刪除「{path}」失敗：{error:#}"));
            }
        }
    }

    fn close(&self, context: Self::FileContext) {
        let deleted = context.delete_requested.load(std::sync::atomic::Ordering::SeqCst);
        let delete_succeeded = context.delete_succeeded.load(std::sync::atomic::Ordering::SeqCst);
        if deleted && delete_succeeded {
            if let Ok(path) = context.relative_path.lock() {
                self.local_remove(path.as_str());
            }
        }
        if deleted && !delete_succeeded {
            let stage = context.pending_upload.lock().ok()
                .and_then(|pending| pending.as_ref().map(|item| item.path.display().to_string()))
                .unwrap_or_else(|| "<無暫存檔>".to_string());
            let remote_path = context.relative_path.lock().map(|path| path.clone()).unwrap_or_else(|_| "<路徑鎖失敗>".to_string());
            let detail = context.delete_error.lock().ok()
                .and_then(|slot| slot.clone())
                .unwrap_or_else(|| "原因不明".to_string());
            let (parent, _) = split_parent(&remote_path);
            self.invalidate_directory(parent);
            tracing::error!(remote_path = %remote_path, staged_file = %stage, detail = %detail,
                "TeraBox 刪除未確認成功；檔案仍在雲端，保留本機暫存檔以便人工處理");
            crate::manager::record_error(format!("刪除「{remote_path}」失敗：{detail}。檔案仍在雲端，請稍後再試或用 CLI remote-delete 刪除"));
            return;
        }
        let flush_result = if deleted { Ok(()) } else { self.flush_pending_upload(&context) };
        let staged_path = context.pending_upload.lock().ok()
            .and_then(|pending| pending.as_ref().map(|item| item.path.clone()));
        if let Err(error) = flush_result {
            let remote_path = context.relative_path.lock().map(|path| path.clone()).unwrap_or_else(|_| "<路徑鎖失敗>".to_string());
            let stage = staged_path.as_deref().map(|path| path.display().to_string()).unwrap_or_else(|| "<無暫存檔>".to_string());
            tracing::error!(error = %error, remote_path = %remote_path, staged_file = %stage,
                "關閉檔案時上傳 TeraBox 失敗；暫存檔已保留。請先備份該檔案，再使用 CLI upload 手動重新上傳");
            crate::manager::record_error(format!("上傳「{remote_path}」失敗：{error:#}"));
            return;
        }
        // Drop the file handle before deleting its staging file (required on Windows).
        drop(context);
        if let Some(path) = staged_path {
            let _ = fs::remove_file(path);
        }
    }

    fn get_file_info(&self, context: &Self::FileContext, file_info: &mut FileInfo) -> winfsp::Result<()> {
        let mut entry = context.entry.read().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?.clone();
        if let Some(file) = context.file.as_ref() {
            if let Ok(file) = file.lock() {
                if let Ok(metadata) = file.metadata() {
                    entry.size = metadata.len();
                }
            }
        }
        populate_file_info(file_info, &entry);
        Ok(())
    }

    fn read(&self, context: &Self::FileContext, buffer: &mut [u8], offset: u64) -> winfsp::Result<u32> {
        // A read-only handle has no file yet: fetch the cloud file into the
        // account cache on first use, then keep it open for the handle's life.
        if context.file.is_none() {
            let mut slot = context.read_file.lock().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
            if slot.is_none() {
                let relative = context.relative_path.lock().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?.clone();
                let entry = context.entry.read().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?.clone();
                // A not-yet-uploaded file has no cloud object to download;
                // read its staged copy instead.
                let cached = match self.local_staged(&relative) {
                    Some(staged) => staged,
                    None => self.cached_file(&relative, &entry).map_err(|e| map_io_error(&e))?,
                };
                let opened = File::open(cached).map_err(|e| FspError::WIN32(e.raw_os_error().unwrap_or(ERROR_GEN_FAILURE.0 as i32) as u32))?;
                *slot = Some(opened);
            }
            let file = slot.as_mut().ok_or_else(|| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
            file.seek(SeekFrom::Start(offset)).map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
            let read = file.read(buffer).map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
            return Ok(read.min(u32::MAX as usize) as u32);
        }
        let file = context.file.as_ref().ok_or_else(|| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
        let mut file = file.lock().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
        file.seek(SeekFrom::Start(offset)).map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
        let read = file.read(buffer).map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
        Ok(read.min(u32::MAX as usize) as u32)
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        pattern: Option<&U16CStr>,
        marker: winfsp::filesystem::DirMarker<'_>,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        if !context.entry.read().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?.is_dir {
            return Err(FspError::WIN32(ERROR_GEN_FAILURE.0));
        }
        if marker.is_none() {
            let relative = context.relative_path.lock().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?.clone();
            let entries = self.list_directory(&relative).map_err(|e| map_io_error(&e))?;
            let skipped = entries.iter().filter(|entry| !is_windows_component_representable(&entry.name)).count();
            if skipped > 0 {
                tracing::warn!(count = skipped, directory = %relative, "雲端目錄包含 Windows 無法表示的檔名，已略過這些項目");
            }
            let entries: Vec<_> = entries.into_iter().filter(|entry| is_windows_component_representable(&entry.name)).collect();
            let pattern_text = pattern.map(|value| value.to_string_lossy());
            let entries: Vec<_> = entries.into_iter().filter(|entry| {
                pattern_text.as_deref().map(|p| wildcard_matches(p, &entry.name)).unwrap_or(true)
            }).collect();
            let capacity = entries.len().min(u32::MAX as usize) as u32;
            let lock = context.dir_buffer.acquire(true, Some(capacity)).map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
            for entry in entries {
                let mut dir_info = DirInfo::<255>::new();
                dir_info.set_name(&entry.name).map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
                populate_file_info(dir_info.file_info_mut(), &entry);
                lock.write(&mut dir_info).map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?;
            }
            drop(lock);
        }
        Ok(context.dir_buffer.read(marker, buffer))
    }

    fn rename(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> winfsp::Result<()> {
        if replace_if_exists {
            return Err(FspError::WIN32(ERROR_ACCESS_DENIED.0));
        }
        let new_path = fs_path(new_file_name).map_err(|e| map_lookup_error(&e))?;
        let old_path = context.relative_path.lock()
            .map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?.clone();
        let (old_parent, _) = split_parent(&old_path);
        let (new_parent, new_name) = split_parent(&new_path);
        let new_name_owned = new_name.to_string();
        if new_name.is_empty() || !is_windows_component_representable(new_name) {
            return Err(FspError::WIN32(ERROR_ACCESS_DENIED.0));
        }
        match rename_plan(&old_path, &new_path) {
            RenamePlan::SamePath => return Ok(()),
            _ => {}
        }
        // The destination must not already hold an entry with that name.
        if self.list_directory(new_parent).map_err(|e| map_io_error(&e))?.iter()
            .any(|entry| entry.name.eq_ignore_ascii_case(new_name))
        {
            return Err(FspError::WIN32(ERROR_ACCESS_DENIED.0));
        }
        // A destination folder that does not exist yet is a real error,
        // not something to invent locally: the move below will fail
        // clearly if the parent is missing.
        let is_new_uncommitted_file = context.pending_upload.lock()
            .map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))?
            .as_ref()
            .map(|pending| !pending.replace_existing)
            .unwrap_or(false);
        if !is_new_uncommitted_file {
            let session = self.session_snapshot().map_err(|e| map_io_error(&e))?;
            match rename_plan(&old_path, &new_path) {
                RenamePlan::SamePath => {}
                RenamePlan::RenameInPlace => {
                    provider::rename_remote_path(&session, &self.app_root, &old_path, &new_name_owned)
                        .map_err(|e| map_io_error(&e))?;
                }
                RenamePlan::MoveOnly { new_parent } => {
                    provider::move_remote_path(&session, &self.app_root, &old_path, &new_parent)
                        .map_err(|e| map_io_error(&e))?;
                }
                RenamePlan::MoveAndRename { new_parent, new_name } => {
                    provider::move_remote_path(&session, &self.app_root, &old_path, &new_parent)
                        .map_err(|e| map_io_error(&e))?;
                    // After the move the entry keeps its old name in the
                    // new folder; rename it there.
                    let old_name = old_path.rsplit('/').next().unwrap_or(&old_path).to_string();
                    let moved_relative = if new_parent.is_empty() { old_name } else { format!("{new_parent}/{old_name}") };
                    provider::rename_remote_path(&session, &self.app_root, &moved_relative, &new_name)
                        .map_err(|e| map_io_error(&e))?;
                }
            }
        }
        *context.relative_path.lock().map_err(|_| FspError::WIN32(ERROR_GEN_FAILURE.0))? = new_path.clone();
        if let Ok(mut entry) = context.entry.write() {
            entry.name = new_name_owned;
        }
        // A not-yet-uploaded file is renamed purely by moving its overlay
        // entry; an edited cloud file's staged copy follows it as well.
        self.local_rename(&old_path, &new_path);
        self.invalidate_directory(old_parent);
        self.invalidate_directory(new_parent);
        Ok(())
    }

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> winfsp::Result<()> {
        let (total, used) = self.quota().map_err(|e| map_io_error(&e))?;
        out_volume_info.total_size = total;
        out_volume_info.free_size = total.saturating_sub(used);
        out_volume_info.set_volume_label(&self.volume_label);
        Ok(())
    }
}

/// CLI entry point: mounts one account and blocks until Ctrl+C.
pub fn run_mount(
    session: StoredSession,
    app_root: impl Into<String>,
    cache_dir: impl AsRef<Path>,
    label: impl Into<String>,
    drive_letter: char,
    persist_session: SessionPersister,
) -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};

    let stop = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&stop);
    ctrlc::set_handler(move || signal.store(true, Ordering::SeqCst))
        .map_err(|error| anyhow::anyhow!("設定 Ctrl+C 處理器失敗：{error}"))?;
    run_mount_until(
        session,
        app_root,
        cache_dir,
        label,
        drive_letter,
        persist_session,
        stop,
        Box::new(|| {}),
    )
}

/// Mounts one account and blocks until `stop` becomes true. Several of these can
/// run in one process (one thread per account) because every call builds its own
/// `FileSystemHost`.
pub fn run_mount_until(
    session: StoredSession,
    app_root: impl Into<String>,
    cache_dir: impl AsRef<Path>,
    label: impl Into<String>,
    drive_letter: char,
    persist_session: SessionPersister,
    stop: Arc<std::sync::atomic::AtomicBool>,
    on_mounted: Box<dyn FnOnce() + Send>,
) -> anyhow::Result<()> {
    use std::sync::atomic::Ordering;

    let label = label.into();
    let mount_point = format!("{}:", drive_letter.to_ascii_uppercase());
    let preload = crate::winfsp_loader::preload();
    let _init = winfsp::winfsp_init().map_err(|e| {
        let detail = match &preload {
            Ok(path) => format!("已載入 {}，但 WinFsp 初始化仍失敗", path.display()),
            Err(reason) => reason.clone(),
        };
        anyhow::anyhow!("初始化 WinFsp 失敗（{e:?}）：{detail}")
    })?;
    // Cookie logins have no refresh token, so they need no OAuth credentials.
    let refresh_config = if session.cookie.is_some() {
        None
    } else {
        Some(OAuthConfig::from_env().context("掛載期間需要 OAuth 憑證以自動刷新 Token")?)
    };
    let shared_session = Arc::new(RwLock::new(session));
    let filesystem = TeraBoxFileSystem::new(
        Arc::clone(&shared_session), app_root, cache_dir.as_ref(), label.clone()
    )?;

    let mut volume_params = VolumeParams::new();
    volume_params
        .filesystem_name("TeraBoxDrive")
        .sector_size(512)
        .sectors_per_allocation_unit(1)
        .max_component_length(255)
        .volume_serial_number(u32::from(drive_letter.to_ascii_uppercase()))
        .unicode_on_disk(true)
        .case_preserved_names(true)
        .pass_query_directory_pattern(true)
        .read_only_volume(false)
        .file_info_timeout(8_000)
        .dir_info_timeout(8_000);

    let mut host = FileSystemHost::<TeraBoxFileSystem, winfsp::host::FineGuard>::new(volume_params, filesystem)
        .map_err(|e| anyhow::anyhow!("建立 WinFsp Host 失敗：{e}"))?;
    host.mount(mount_point.as_str())
        .map_err(|e| anyhow::anyhow!("掛載 {mount_point} 失敗。請確認磁碟代號未使用，且已安裝 WinFsp Runtime：{e}"))?;
    if let Err(error) = host.start() {
        host.unmount();
        return Err(anyhow::anyhow!("啟動 WinFsp dispatcher 失敗：{error}"));
    }

    let (refresh_stop_tx, refresh_stop_rx) = std::sync::mpsc::channel();
    let refresh_worker = refresh_config.map(|config| {
        start_token_refresh_worker(Arc::clone(&shared_session), persist_session, config, refresh_stop_rx)
    });

    tracing::info!("TeraBox 已掛載至 {mount_point}");
    println!("TeraBox 已掛載至 {mount_point}（支援檔案建立、讀寫、上傳、刪除與同資料夾重新命名；資料夾建立暫不支援）。\n首次開啟檔案時會先完整下載至帳號快取資料夾，因此大型檔案需要足夠本機空間。\n檔案變更會在 WinFsp flush 時上傳；上傳失敗會保留暫存檔並記錄路徑。\n跨資料夾移動請使用 CLI remote-move。按 Ctrl+C 卸載。\n");
    on_mounted();
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(250));
    }

    host.stop();
    let _ = refresh_stop_tx.send(());
    if let Some(worker) = refresh_worker {
        if worker.join().is_err() {
            tracing::warn!("Token 自動刷新背景工作執行緒異常結束");
        }
    }
    host.unmount();
    tracing::info!("已卸載 {mount_point}");
    Ok(())
}

fn start_token_refresh_worker(
    session: Arc<RwLock<StoredSession>>,
    persist_session: SessionPersister,
    config: OAuthConfig,
    stop_rx: std::sync::mpsc::Receiver<()>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut info_refresh_pending = false;
        let mut persistence_pending = false;
        loop {
            match stop_rx.recv_timeout(Duration::from_secs(20)) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }

            let mut updated = match session.read() {
                Ok(current) => current.clone(),
                Err(_) => {
                    tracing::error!("TeraBox Session 鎖已中毒，停止 Token 自動刷新");
                    break;
                }
            };

            if persistence_pending {
                match persist_session(&updated) {
                    Ok(()) => persistence_pending = false,
                    Err(error) => {
                        tracing::error!(error = %error, "重試保存 TeraBox Session 失敗；在成功持久化前暫停其他 Token API 請求");
                        continue;
                    }
                }
            }

            if info_refresh_pending {
                match oauth::update_token_info(&mut updated) {
                    Ok(()) => {
                        if let Ok(mut current) = session.write() {
                            *current = updated.clone();
                        }
                        match persist_session(&updated) {
                            Ok(()) => {
                                info_refresh_pending = false;
                                tracing::info!("TeraBox Token 資訊已更新並保存");
                            }
                            Err(error) => {
                                persistence_pending = true;
                                tracing::warn!(error = %error, "Token 資訊已更新，但保存失敗，稍後重試");
                            }
                        }
                    }
                    Err(error) => tracing::warn!(error = %error, "更新 TeraBox Token 網域資訊失敗；稍後重試"),
                }
                continue;
            }

            match oauth::refresh_if_needed(&config, &mut updated) {
                Ok(false) => continue,
                Err(error) => {
                    tracing::warn!(error = %error, "TeraBox Token 自動刷新失敗；將於下一輪重試");
                    continue;
                }
                Ok(true) => {}
            }

            // TeraBox refresh tokens are single-use: save the rotated pair before
            // making the separate token-info request.
            if let Err(error) = persist_session(&updated) {
                persistence_pending = true;
                tracing::error!(error = %error, "新 Refresh Token 已取得，但無法加密保存到帳號設定；目前掛載會繼續使用記憶體中的新 Token");
            }
            if let Ok(mut current) = session.write() {
                *current = updated.clone();
            } else {
                tracing::error!("無法更新記憶體中的 TeraBox Session");
                break;
            }

            info_refresh_pending = true;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{is_windows_component_representable, rename_plan, wildcard_matches, RemoteFingerprint, RenamePlan};
    use crate::provider::RemoteEntry;

    #[test]
    fn fsp_cleanup_delete_flag_is_the_documented_delete_signal() {
        // WinFsp signals a FILE_DELETE_ON_CLOSE delete only through
        // this Cleanup flag (SetDelete is never called for it). The
        // flag value is part of the WinFsp ABI; if the crate ever
        // renames it, this test fails loudly instead of deletes
        // silently stopping working again.
        assert!(winfsp::constants::FspCleanupFlags::FspCleanupDelete.is_flagged(0x01));
        assert!(!winfsp::constants::FspCleanupFlags::FspCleanupDelete.is_flagged(0x00));
        assert!(!winfsp::constants::FspCleanupFlags::FspCleanupDelete.is_flagged(0x02));
    }

    #[test]
    fn directory_patterns_support_common_windows_wildcards() {
        assert!(wildcard_matches("*", "report.txt"));
        assert!(wildcard_matches("*.*", "README"));
        assert!(wildcard_matches("*.TXT", "report.txt"));
        assert!(wildcard_matches("file?.dat", "file1.dat"));
        assert!(!wildcard_matches("*.png", "report.txt"));
    }

    #[test]
    fn windows_filename_validation_rejects_reserved_names_and_characters() {
        for invalid in ["CON", "nul.txt", "report?.txt", "trailing.", "trailing ", "bad|name"] {
            assert!(!is_windows_component_representable(invalid), "{invalid}");
        }
        for valid in ["report.txt", "中文檔案.zip", "COM10.txt", "README"] {
            assert!(is_windows_component_representable(valid), "{valid}");
        }
    }

    #[test]
    fn rename_plan_covers_same_folder_and_cross_folder_moves() {
        assert_eq!(rename_plan("a/b.txt", "a/b.txt"), RenamePlan::SamePath);
        assert_eq!(rename_plan("a/b.txt", "a/c.txt"), RenamePlan::RenameInPlace);
        assert_eq!(
            rename_plan("a/b.txt", "x/b.txt"),
            RenamePlan::MoveOnly { new_parent: "x".to_string() }
        );
        assert_eq!(
            rename_plan("a/b.txt", "x/c.txt"),
            RenamePlan::MoveAndRename { new_parent: "x".to_string(), new_name: "c.txt".to_string() }
        );
        assert_eq!(
            rename_plan("b.txt", "x/b.txt"),
            RenamePlan::MoveOnly { new_parent: "x".to_string() }
        );
    }

    #[test]
    fn remote_fingerprint_detects_cloud_changes() {
        let original = RemoteEntry {
            name: "file.txt".to_string(), fs_id: Some(12), is_dir: false,
            size: 10, modified_unix: 100, md5: Some("abc".to_string()),
        };
        let fingerprint = RemoteFingerprint::from_entry(&original);
        assert!(fingerprint.matches(&original));
        let changed = RemoteEntry { md5: Some("xyz".to_string()), ..original.clone() };
        assert!(!fingerprint.matches(&changed));
        let changed_size = RemoteEntry { size: 11, ..original.clone() };
        assert!(!fingerprint.matches(&changed_size));
    }
}
