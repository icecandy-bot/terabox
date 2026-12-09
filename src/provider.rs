use anyhow::{Context, Result};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Seek},
    path::Path,
    time::Duration,
};
use serde::Deserialize;
use crate::oauth::StoredSession;

#[derive(Debug, Clone)]
pub struct RemoteEntry {
    pub name: String,
    pub fs_id: Option<u64>,
    pub is_dir: bool,
    pub size: u64,
    pub modified_unix: i64,
    /// TeraBox file MD5 when the list API supplies it; directories omit it.
    pub md5: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ListEnvelope {
    errno: i64,
    #[serde(default)]
    show_msg: Option<String>,
    #[serde(default)]
    info: Vec<ListItem>,
    #[serde(default)]
    has_more: Option<i32>,
}

#[derive(Debug, Deserialize)]
struct ListItem {
    #[serde(alias = "filename")]
    server_filename: String,
    #[serde(default)]
    fs_id: Option<u64>,
    #[serde(default)]
    isdir: i32,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    server_mtime: i64,
    #[serde(default)]
    md5: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FileMetaEnvelope {
    errno: i64,
    #[serde(default)]
    show_msg: Option<String>,
    // The current Open Platform documentation names this field `info`.
    // Accept `list` as well for older response variants observed in integrations.
    #[serde(default, alias = "info")]
    list: Vec<FileMeta>,
    // The documented response may return download URLs in a separate top-level
    // `dlink` array instead of embedding them in info[0].
    #[serde(default)]
    dlink: Option<Vec<DownloadLink>>,
}

#[derive(Debug, Deserialize)]
struct DownloadLink {
    #[serde(default)]
    fs_id: Option<serde_json::Value>,
    dlink: String,
}

#[derive(Debug, Deserialize)]
struct DownloadEnvelope {
    errno: i64,
    #[serde(default)]
    show_msg: Option<String>,
    #[serde(default)]
    dlink: Vec<DownloadLink>,
}

#[derive(Debug, Deserialize)]
struct FileMeta {
    #[serde(default)]
    fs_id: Option<u64>,
    #[serde(default)]
    isdir: i32,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    dlink: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QuotaEnvelope {
    errno: i64,
    #[serde(default)]
    show_msg: Option<String>,
    #[serde(default)]
    total: u64,
    #[serde(default)]
    used: u64,
}

/// Returns the account's actual quota (total bytes, used bytes) from the
/// documented `/openapi/api/quota` endpoint.
pub fn query_quota(session: &StoredSession) -> Result<(u64, u64)> {
    if session.cookie.is_some() { return crate::webapi::query_quota(session); }
    let domain = normalized_host(&session.api_domain, "api_domain")?;
    let response = build_api_client(Duration::from_secs(45))?
        .get(format!("https://{domain}/openapi/api/quota"))
        .query(&[("access_tokens", session.access_token.as_str())])
        .send()?;
    let status = response.status();
    let body = response.text().context("讀取 TeraBox 容量回應失敗")?;
    anyhow::ensure!(status.is_success(), "TeraBox 容量查詢 HTTP {status}");
    let quota: QuotaEnvelope = serde_json::from_str(&body).context("TeraBox 容量回應格式錯誤")?;
    anyhow::ensure!(quota.errno == 0, "TeraBox 容量查詢錯誤 {}：{}", quota.errno, quota.show_msg.unwrap_or_default());
    anyhow::ensure!(quota.used <= quota.total, "TeraBox 回傳的已使用容量大於總容量");
    Ok((quota.total, quota.used))
}

/// Lists only within the application directory granted/configured for this app.
/// `relative_path` is deliberately restricted to ordinary path components.
pub fn list_remote_directory(
    session: &StoredSession,
    app_root: &str,
    relative_path: &str,
) -> Result<Vec<RemoteEntry>> {
    if session.cookie.is_some() { return crate::webapi::list_directory(session, app_root, relative_path); }
    let path = resolve_app_path(app_root, relative_path)?;

    let domain = normalized_host(&session.api_domain, "api_domain")?;
    let client = build_api_client(Duration::from_secs(45))?;

    let mut all_entries = Vec::new();
    let mut page = 1u32;
    const PAGE_SIZE: u32 = 100;
    const MAX_PAGES: u32 = 1000;
    loop {
        anyhow::ensure!(page <= MAX_PAGES, "檔案數量超過安全查詢上限（{} 頁）；請縮小查詢目錄", MAX_PAGES);
        let page_text = page.to_string();
        let page_size_text = PAGE_SIZE.to_string();
        let response = client.get(format!("https://{domain}/openapi/api/list"))
            .query(&[
                ("access_tokens", session.access_token.as_str()),
                ("page", page_text.as_str()),
                ("num", page_size_text.as_str()),
                ("dir", path.as_str()),
                ("order", "name"),
                ("desc", "0"),
            ])
            .send()?;
        let status = response.status();
        let body = response.text()?;
        anyhow::ensure!(status.is_success(), "TeraBox 檔案列表 HTTP {status}");
        let envelope: ListEnvelope = serde_json::from_str(&body).context("TeraBox 檔案列表回應格式錯誤")?;
        anyhow::ensure!(envelope.errno == 0, "TeraBox 檔案列表錯誤 {}：{}", envelope.errno, envelope.show_msg.unwrap_or_default());
        let count = envelope.info.len();
        all_entries.extend(envelope.info.into_iter().map(|item| RemoteEntry {
            name: item.server_filename,
            fs_id: item.fs_id,
            is_dir: item.isdir == 1,
            size: item.size,
            modified_unix: item.server_mtime,
            md5: item.md5,
        }));
        if !should_fetch_next_page(envelope.has_more, count, PAGE_SIZE) {
            break;
        }
        page += 1;
    }
    Ok(all_entries)
}

fn should_fetch_next_page(has_more: Option<i32>, count: usize, page_size: u32) -> bool {
    match has_more {
        Some(0) => false,
        Some(1) => count > 0,
        Some(_) | None => count == page_size as usize,
    }
}

fn encode_filemetas_target_path(path: &str) -> String {
    // TeraBox expects each slash in the JSON path string to be percent-encoded
    // before the whole JSON array is URL-encoded as the target query parameter.
    path.replace('%', "%25").replace('/', "%2F")
}


fn request_download_link(
    client: &reqwest::blocking::Client,
    api_domain: &str,
    access_token: &str,
    fs_id: u64,
) -> Result<String> {
    let fidlist = serde_json::to_string(&[fs_id])?;
    let response = client
        .get(format!("https://{api_domain}/openapi/api/download"))
        .query(&[
            ("access_tokens", access_token),
            ("fidlist", fidlist.as_str()),
            ("type", "dlink"),
        ])
        .send()?;
    let status = response.status();
    let body = response.text().context("讀取 TeraBox 下載連結回應失敗")?;
    anyhow::ensure!(status.is_success(), "TeraBox 下載連結 HTTP {status}");
    let envelope: DownloadEnvelope = serde_json::from_str(&body)
        .context("TeraBox 下載連結回應格式錯誤")?;
    anyhow::ensure!(
        envelope.errno == 0,
        "TeraBox 下載連結錯誤 {}：{}",
        envelope.errno,
        envelope.show_msg.unwrap_or_default()
    );
    let mut links = envelope.dlink;
    if let Some(index) = links.iter().position(|item| {
        item.fs_id.as_ref().map(|value| {
            value.as_u64() == Some(fs_id)
                || value.as_str().and_then(|text| text.parse::<u64>().ok()) == Some(fs_id)
        }).unwrap_or(false)
    }) {
        return Ok(links.swap_remove(index).dlink);
    }
    if links.len() == 1 && links[0].fs_id.is_none() {
        return Ok(links.remove(0).dlink);
    }
    anyhow::bail!("TeraBox 下載 API 沒有回傳指定檔案的 dlink")
}

fn download_url_with_token(dlink: &str, access_token: &str) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(dlink).context("TeraBox 下載連結格式錯誤")?;
    anyhow::ensure!(url.scheme() == "https", "TeraBox 下載連結不是 HTTPS，已拒絕下載");
    let host = url.host_str().context("TeraBox 下載連結缺少主機名稱")?.to_ascii_lowercase();
    anyhow::ensure!(
        host == "terabox.com" || host.ends_with(".terabox.com"),
        "TeraBox 下載連結網域不在官方下載網域範圍內，已拒絕傳送 access token"
    );
    anyhow::ensure!(url.username().is_empty() && url.password().is_none() && url.port().is_none(),
        "TeraBox 下載連結包含不允許的帳密或連接埠");
    let existing_pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| key.as_ref() != "access_tokens")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    {
        let mut query = url.query_pairs_mut();
        for (key, value) in existing_pairs {
            query.append_pair(&key, &value);
        }
        // Always use the current session token, and ensure exactly one token parameter.
        query.append_pair("access_tokens", access_token);
    }
    Ok(url)
}

fn resolve_app_path(app_root: &str, relative_path: &str) -> Result<String> {
    let root = app_root.trim();
    let normalized_root = root.trim_end_matches('/');
    let root_parts: Vec<_> = normalized_root.split('/').collect();
    anyhow::ensure!(
        root_parts.len() >= 3
            && root_parts[0].is_empty()
            && root_parts[1] == "From: Other Device"
            && root_parts[2..].iter().all(|part| !part.is_empty() && *part != "." && *part != "..")
            && !root.contains('\\'),
        "TERABOX_APP_ROOT 必須是 TeraBox 分配給此應用程式的 /From: Other Device/ 子目錄"
    );
    anyhow::ensure!(!root.contains('?') && !root.contains('#'), "TERABOX_APP_ROOT 含有不允許的字元");
    let mut path = normalized_root.to_string();
    for component in relative_path.split('/').filter(|part| !part.is_empty()) {
        anyhow::ensure!(component != "." && component != ".." && !component.contains('\\') && !component.contains('?') && !component.contains('#') && !component.contains('\0'), "遠端路徑包含不允許的部分");
        path.push('/');
        path.push_str(component);
    }
    Ok(path)
}

/// Downloads one file inside the application's granted directory. Existing local
/// files are never overwritten; data is streamed to a temporary sibling and then
/// renamed into place only after the response completes successfully.
pub fn download_file_to(
    session: &StoredSession,
    app_root: &str,
    relative_path: &str,
    destination: &Path,
) -> Result<u64> {
    if session.cookie.is_some() { return crate::webapi::download_file_to(session, app_root, relative_path, destination); }
    let remote_path = resolve_app_path(app_root, relative_path)?;
    anyhow::ensure!(remote_path != app_root.trim().trim_end_matches('/'), "請指定檔案路徑，不可直接下載應用程式根目錄");
    anyhow::ensure!(!destination.exists(), "本機目的檔案已存在，為避免覆寫已取消下載");
    let parent = destination.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;

    let domain = normalized_host(&session.api_domain, "api_domain")?;
    let client = build_api_client(Duration::from_secs(1800))?;

    let target_path = encode_filemetas_target_path(&remote_path);
    let target = serde_json::to_string(&vec![target_path])?;
    let meta_response = client.get(format!("https://{domain}/openapi/api/filemetas"))
        .query(&[("access_tokens", session.access_token.as_str()), ("target", target.as_str()), ("dlink", "1")])
        .send()?;
    let meta_status = meta_response.status();
    let meta_body = meta_response.text()?;
    anyhow::ensure!(meta_status.is_success(), "TeraBox 檔案資訊 HTTP {meta_status}");
    let metadata: FileMetaEnvelope = serde_json::from_str(&meta_body).context("TeraBox 檔案資訊回應格式錯誤")?;
    anyhow::ensure!(metadata.errno == 0, "TeraBox 檔案資訊錯誤 {}：{}", metadata.errno, metadata.show_msg.unwrap_or_default());
    let file = metadata.list.into_iter().next().context("TeraBox 沒有回傳檔案資訊")?;
    anyhow::ensure!(file.isdir == 0, "指定路徑是資料夾，不能以檔案下載方式處理");
    let expected_file_size = file.size;
    let file_id = file.fs_id;
    let dlink = file.dlink.or_else(|| {
        metadata.dlink.and_then(|links| links.into_iter().next().map(|item| item.dlink))
    });
    // The documented download endpoint is the authoritative fallback when
    // filemetas returns metadata but no inline dlink.
    let dlink = match dlink {
        Some(link) => link,
        None => {
            let file_id = file_id.context("TeraBox 檔案資訊缺少 fs_id，無法呼叫官方下載 API")?;
            request_download_link(&client, &domain, &session.access_token, file_id)?
        }
    };
    // The official Open Platform guide requires access_tokens to be appended
    // to the dlink URL before downloading.
    let download_url = download_url_with_token(&dlink, &session.access_token)?;

    let temp_path = parent.join(format!(".terabox-{}.part", uuid::Uuid::new_v4()));
    let result = (|| -> Result<u64> {
        let mut response = client.get(download_url).send()?;
        let status = response.status();
        anyhow::ensure!(status.is_success(), "TeraBox 下載 HTTP {status}");
        let expected_length = response.content_length();
        let mut output = OpenOptions::new().write(true).create_new(true).open(&temp_path)?;
        let bytes = std::io::copy(&mut response, &mut output)?;
        if let Some(expected) = expected_length {
            anyhow::ensure!(bytes == expected, "下載資料長度不完整：預期 {expected} bytes，實際 {bytes} bytes");
        }
        if let Some(expected) = expected_file_size {
            anyhow::ensure!(bytes == expected, "下載檔案大小與雲端中繼資料不一致：預期 {expected} bytes，實際 {bytes} bytes");
        }
        output.sync_all()?;
        drop(output);
        fs::rename(&temp_path, destination).context("下載完成，但無法將暫存檔移至目的地")?;
        Ok(bytes)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_item_deserializes_file_id_and_metadata() {
        let item: ListItem = serde_json::from_str(r#"{"server_filename":"demo.txt","fs_id":123,"isdir":0,"size":42,"server_mtime":1700000000,"md5":"abc123"}"#).unwrap();
        assert_eq!(item.fs_id, Some(123));
        assert_eq!(item.size, 42);
        assert_eq!(item.server_filename, "demo.txt");
        assert_eq!(item.md5.as_deref(), Some("abc123"));
    }

    #[test]
    fn app_path_rejects_parent_traversal() {
        assert!(resolve_app_path("/From: Other Device/App", "../outside.txt").is_err());
    }

    #[test]
    fn app_path_rejects_unscoped_cloud_roots() {
        assert!(resolve_app_path("/", "private.txt").is_err());
        assert!(resolve_app_path("/Documents", "private.txt").is_err());
        assert!(resolve_app_path("/From: Other Device//", "private.txt").is_err());
        assert!(resolve_app_path("/From: Other Device/App/../Other", "private.txt").is_err());
    }

    #[test]
    fn upload_chunk_indices_accept_numbers_and_strings() {
        let values = vec![serde_json::json!(0), serde_json::json!("2")];
        assert_eq!(parse_requested_chunks(values).unwrap(), vec![0, 2]);
        assert!(parse_requested_chunks(vec![serde_json::json!("bad")]).is_err());
    }

    #[test]
    fn app_path_stays_inside_application_root() {
        assert_eq!(resolve_app_path("/From: Other Device/App", "docs/readme.txt").unwrap(), "/From: Other Device/App/docs/readme.txt");
    }

    #[test]
    fn file_meta_reads_documented_info_and_legacy_list_fields() {
        let documented: FileMetaEnvelope = serde_json::from_str(r#"{"errno":0,"info":[{"isdir":0,"size":42,"dlink":"https://download.example/file"}]}"#).unwrap();
        let legacy: FileMetaEnvelope = serde_json::from_str(r#"{"errno":0,"list":[{"isdir":0,"dlink":"https://download.example/file"}]}"#).unwrap();
        let top_level_dlink: FileMetaEnvelope = serde_json::from_str(r#"{"errno":0,"info":[{"isdir":0,"size":42}],"dlink":[{"fs_id":"123","dlink":"https://download.example/top-level"}]}"#).unwrap();
        assert_eq!(documented.list.len(), 1);
        assert_eq!(legacy.list.len(), 1);
        assert_eq!(documented.list[0].dlink.as_deref(), Some("https://download.example/file"));
        assert_eq!(documented.list[0].size, Some(42));
        assert_eq!(top_level_dlink.dlink.unwrap()[0].dlink, "https://download.example/top-level");
    }

    #[test]
    fn documented_download_endpoint_response_supports_string_file_id() {
        let response: DownloadEnvelope = serde_json::from_str(
            r#"{"errno":0,"dlink":[{"fs_id":"12345","dlink":"https://d.terabox.com/file"}]}"#
        ).unwrap();
        let selected = response.dlink.into_iter().find(|item| {
            item.fs_id.as_ref().and_then(|value| value.as_str()) == Some("12345")
        }).unwrap();
        assert_eq!(selected.dlink, "https://d.terabox.com/file");
    }

    #[test]
    fn filemeta_reads_numeric_fs_id_for_documented_download_endpoint() {
        let response: FileMetaEnvelope = serde_json::from_str(
            r#"{"errno":0,"info":[{"fs_id":12345,"isdir":0,"size":42}]}"#
        ).unwrap();
        assert_eq!(response.list[0].fs_id, Some(12345));
    }

    #[test]
    fn quota_response_reads_total_and_used() {
        let quota: QuotaEnvelope = serde_json::from_str(r#"{"errno":0,"total":1000,"used":250}"#).unwrap();
        assert_eq!((quota.total, quota.used), (1000, 250));
    }

    #[test]
    fn list_envelope_reads_optional_has_more() {
        let response: ListEnvelope = serde_json::from_str(r#"{"errno":0,"info":[],"has_more":1}"#).unwrap();
        let without_flag: ListEnvelope = serde_json::from_str(r#"{"errno":0,"info":[]}"#).unwrap();
        assert_eq!(response.has_more, Some(1));
        assert_eq!(without_flag.has_more, None);
    }

    #[test]
    fn list_item_accepts_documented_filename_alias() {
        let item: ListItem = serde_json::from_str(r#"{"filename":"demo.txt","isdir":0}"#).unwrap();
        assert_eq!(item.server_filename, "demo.txt");
    }

    #[test]
    fn pagination_falls_back_to_page_length_if_has_more_is_missing() {
        assert!(should_fetch_next_page(None, 100, 100));
        assert!(!should_fetch_next_page(None, 99, 100));
        assert!(should_fetch_next_page(Some(1), 25, 100));
        assert!(!should_fetch_next_page(Some(0), 100, 100));
    }

    #[test]
    fn filemetas_target_path_encodes_slashes_before_query_encoding() {
        assert_eq!(
            encode_filemetas_target_path("/From: Other Device/App/中文 100%.txt"),
            "%2FFrom: Other Device%2FApp%2F中文 100%25.txt"
        );
    }

    #[test]
    fn download_url_appends_access_token_and_keeps_https() {
        let url = download_url_with_token("https://d.terabox.com/file?id=1", "test-token").unwrap();
        assert_eq!(url.query_pairs().find(|(key, _)| key.as_ref() == "access_tokens").unwrap().1.as_ref(), "test-token");
        let existing = download_url_with_token("https://d.terabox.com/file?access_tokens=old", "new").unwrap();
        let tokens: Vec<_> = existing.query_pairs().filter(|(key, _)| key.as_ref() == "access_tokens").map(|(_, value)| value.into_owned()).collect();
        assert_eq!(tokens, vec![String::from("new")]);
        assert!(download_url_with_token("http://d.terabox.com/file", "test-token").is_err());
        assert!(download_url_with_token("https://example.com/file", "test-token").is_err());
        assert!(download_url_with_token("https://d.terabox.com:8443/file", "test-token").is_err());
    }
}

const UPLOAD_CHUNK_SIZE: u64 = 32 * 1024 * 1024;

/// `errno` arrives as a number in most responses but as a quoted string
/// (e.g. `"31066"`) in a few. Reading it only as `i64` made serde reject
/// the whole response, or — worse — made a failure look like success.
fn errno_from_value(value: &serde_json::Value) -> i64 {
    match value.get("errno") {
        Some(serde_json::Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|n| n as i64)).unwrap_or(0),
        Some(serde_json::Value::String(text)) => text.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

#[derive(Debug, Deserialize)]
struct PrecreateEnvelope {
    #[serde(default)]
    errno: serde_json::Value,
    #[serde(default)]
    show_msg: Option<String>,
    #[serde(default)]
    uploadid: Option<String>,
    #[serde(default)]
    return_type: Option<i32>,
    #[serde(default)]
    block_list: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Deserialize)]
struct ActionEnvelope {
    #[serde(default)]
    errno: Option<serde_json::Value>,
    #[serde(default)]
    show_msg: Option<String>,
    #[serde(default)]
    info: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct PartUploadEnvelope {
    #[serde(default)]
    errno: Option<serde_json::Value>,
    #[serde(default)]
    show_msg: Option<String>,
    #[serde(default)]
    uploadid: Option<String>,
    #[serde(default)]
    partseq: Option<u64>,
}

fn parse_requested_chunks(values: Vec<serde_json::Value>) -> Result<Vec<u64>> {
    values
        .into_iter()
        .map(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|text| text.parse::<u64>().ok()))
                .context("TeraBox 預先上傳回傳無效的分片序號")
        })
        .collect()
}

fn normalized_host(value: &str, field: &str) -> Result<String> {
    let value = value.trim();
    anyhow::ensure!(!value.is_empty() && value.len() <= 512, "Session 的 {field} 無效");
    let candidate = if value.starts_with("https://") {
        value.to_string()
    } else {
        format!("https://{value}")
    };
    let url = reqwest::Url::parse(&candidate).with_context(|| format!("Session 的 {field} 不是有效 HTTPS 網域"))?;
    anyhow::ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none()
            && url.port().is_none(),
        "Session 的 {field} 必須是純 HTTPS 主機名稱，不可包含路徑、帳密、連接埠或查詢參數"
    );
    let host = url.host_str().context("Session 網域缺少主機名稱")?;
    anyhow::ensure!(host.len() <= 253 && host.contains('.'), "Session 的 {field} 無效");
    Ok(host.to_ascii_lowercase())
}

fn build_api_client(timeout: Duration) -> Result<reqwest::blocking::Client> {
    Ok(reqwest::blocking::Client::builder()
        .https_only(true)
        .timeout(timeout)
        .user_agent("TeraBox-Drive-Agent/0.6.1")
        .build()?)
}

fn checked_action_response(response: reqwest::blocking::Response, action: &str) -> Result<ActionEnvelope> {
    let status = response.status();
    let body = response.text().context("讀取 TeraBox 回應失敗")?;
    anyhow::ensure!(status.is_success(), "TeraBox {action} HTTP {status}");
    let envelope: ActionEnvelope = serde_json::from_str(&body)
        .with_context(|| format!("TeraBox {action} 回應格式錯誤"))?;
    if let Some(errno_value) = envelope.errno.as_ref() {
        let errno = errno_from_value(&serde_json::json!({ "errno": errno_value }));
        anyhow::ensure!(errno == 0, "TeraBox {action} 錯誤 {errno}：{}", envelope.show_msg.as_deref().unwrap_or(""));
    }
    if let Some(items) = envelope.info.as_ref().and_then(|v| v.as_array()) {
        for item in items {
            if item.get("errno").is_some() {
                let errno = errno_from_value(item);
                anyhow::ensure!(errno == 0, "TeraBox {action} 項目錯誤 {errno}：{}", item.get("path").and_then(|v| v.as_str()).unwrap_or(""));
            }
        }
    }
    Ok(envelope)
}

/// MD5 of an empty file. An empty upload is one empty chunk, not zero
/// chunks: sending `block_list: []` made TeraBox accept `precreate` and
/// then create nothing, so Explorer's "New > Text Document" (0 bytes)
/// and any genuinely empty file silently disappeared.
pub const EMPTY_FILE_MD5: &str = "d41d8cd98f00b204e9800998ecf8427e";

/// Look up one entry in its parent directory, bypassing nothing — callers
/// retry this themselves because a directory listing can lag `create` by
/// a moment.
fn lookup_remote_entry(
    session: &StoredSession,
    app_root: &str,
    relative_path: &str,
) -> Result<Option<RemoteEntry>> {
    let (parent, name) = match relative_path.rsplit_once('/') {
        Some((parent, name)) => (parent, name),
        None => ("", relative_path),
    };
    let entries = list_remote_directory(session, app_root, parent)?;
    Ok(entries.into_iter().find(|entry| entry.name == name || entry.name.eq_ignore_ascii_case(name)))
}

/// After a create/upload, confirm the file really appeared in the target
/// folder (and, when a size is known, that the size matches). TeraBox has
/// repeatedly answered `errno 0` while the object never showed up; without
/// this check the caller — CLI, GUI or WinFsp — reports success for a
/// file that does not exist.
/// Same as [`verify_remote_file`] but accepts a directory too; used
/// after rename / copy / move, which may target a folder.
pub fn verify_remote_entry(
    session: &StoredSession,
    app_root: &str,
    relative_path: &str,
) -> Result<RemoteEntry> {
    let mut last_error: Option<anyhow::Error> = None;
    for delay_ms in [0u64, 300, 700, 1500, 3000] {
        if delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
        match lookup_remote_entry(session, app_root, relative_path)? {
            Some(entry) => return Ok(entry),
            None => {
                last_error = Some(anyhow::anyhow!(
                    "TeraBox 回報成功，但雲端沒有出現「{relative_path}」"
                ));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("雲端沒有出現「{relative_path}」")))
}

pub fn verify_remote_file(
    session: &StoredSession,
    app_root: &str,
    relative_path: &str,
    expected_size: Option<u64>,
) -> Result<RemoteEntry> {
    let mut last_error: Option<anyhow::Error> = None;
    for delay_ms in [0u64, 300, 700, 1500, 3000] {
        if delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
        match lookup_remote_entry(session, app_root, relative_path)? {
            Some(entry) => {
                if entry.is_dir {
                    anyhow::bail!("雲端「{relative_path}」出現的是資料夾，不是檔案");
                }
                if let Some(expected) = expected_size {
                    if entry.size != expected {
                        last_error = Some(anyhow::anyhow!(
                            "雲端檔案大小不符：預期 {expected} bytes，實際 {} bytes", entry.size
                        ));
                        continue;
                    }
                }
                return Ok(entry);
            }
            None => {
                last_error = Some(anyhow::anyhow!(
                    "TeraBox 回報成功，但雲端沒有出現「{relative_path}」"
                ));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("雲端沒有出現「{relative_path}」")))
}

/// After a delete, confirm the entry is really gone. A filemanager call
/// can return top-level `errno 0` while deleting nothing (wrong payload
/// shape); without this check the UI removes the row and the file
/// "comes back" on the next refresh.
pub fn verify_remote_gone(
    session: &StoredSession,
    app_root: &str,
    relative_path: &str,
) -> Result<()> {
    // A folder delete is recursive on TeraBox's side and can take well
    // over 2 seconds to show up in listings. The old ~2.5s window turned
    // a slow-but-real delete into a reported failure, and Explorer then
    // showed the folder again as if nothing had happened.
    for delay_ms in [0u64, 300, 700, 1500, 3000, 5000, 8000] {
        if delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
        if lookup_remote_entry(session, app_root, relative_path)?.is_none() {
            return Ok(());
        }
    }
    anyhow::bail!("TeraBox 回報刪除成功，但約 18 秒後雲端仍有「{relative_path}」；刪除可能還在進行，或真的未生效，請重新整理確認後再試一次")
}

fn chunk_count(file_size: u64) -> u64 {
    if file_size == 0 { 1 } else { file_size.div_ceil(UPLOAD_CHUNK_SIZE) }
}

// Balance pieces evenly. This prevents a tiny last fragment from violating
// TeraBox's documented >4 MiB requirement when a file uses multiple parts.
fn actual_chunk_size(file_size: u64) -> u64 {
    if file_size == 0 { 0 } else { file_size.div_ceil(chunk_count(file_size)) }
}

fn validate_new_name(name: &str) -> Result<()> {
    anyhow::ensure!(!name.trim().is_empty(), "新名稱不可為空");
    anyhow::ensure!(name != "." && name != "..", "新名稱不可為 . 或 ..");
    anyhow::ensure!(
        !name.contains('/') && !name.contains('\\') && !name.contains('?')
            && !name.contains('#') && !name.contains('\0'),
        "新名稱只能是單一檔名，不可包含路徑或特殊字元"
    );
    Ok(())
}

/// Uploads a local file using TeraBox's documented precreate -> multipart chunk
/// upload -> create flow. The documented rtype=1 mode refuses name conflicts.
/// Uses the account-specific upload_domain returned by /oauth/tokeninfo.
pub fn upload_file_from(
    session: &StoredSession,
    app_root: &str,
    source: &Path,
    relative_destination: &str,
) -> Result<u64> {
    upload_file_from_mode(session, app_root, source, relative_destination, false)
}

/// Uploads a whole local folder, recursively: creates the remote folder
/// (skipped when it already exists), uploads every file inside it, and
/// recurses into subfolders. Symlinks are skipped — the cloud has no
/// symlink concept, and following one could loop forever. Returns
/// (files_uploaded, bytes_uploaded). A folder upload used to fail at the
/// first directory with "上傳來源必須是一般檔案", because only single
/// files were accepted.
pub fn upload_directory_from(
    session: &StoredSession,
    app_root: &str,
    source: &Path,
    relative_destination: &str,
) -> Result<(u64, u64)> {
    let metadata = fs::symlink_metadata(source)
        .with_context(|| format!("無法讀取本機資料夾：{}", source.display()))?;
    anyhow::ensure!(metadata.is_dir(), "上傳來源不是資料夾：{}", source.display());
    anyhow::ensure!(!relative_destination.trim().is_empty(), "請指定雲端目的資料夾名稱");
    // Create the remote folder unless it is already there (re-running a
    // folder upload must not fail on the folder itself).
    let (parent, name) = match relative_destination.rsplit_once('/') {
        Some((parent, name)) => (parent, name),
        None => ("", relative_destination),
    };
    let exists = list_remote_directory(session, app_root, parent)
        .map(|items| items.iter().any(|entry| entry.name == name && entry.is_dir))
        .unwrap_or(false);
    if !exists {
        create_remote_directory(session, app_root, relative_destination)?;
    }
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut entries: Vec<_> = fs::read_dir(source)
        .with_context(|| format!("無法列出本機資料夾：{}", source.display()))?
        .collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let child_remote = format!("{relative_destination}/{name}");
        if file_type.is_dir() {
            let (sub_files, sub_bytes) =
                upload_directory_from(session, app_root, &entry.path(), &child_remote)?;
            files += sub_files;
            bytes += sub_bytes;
        } else if file_type.is_file() {
            bytes += upload_file_from(session, app_root, &entry.path(), &child_remote)?;
            files += 1;
        }
    }
    Ok((files, bytes))
}

/// Downloads a whole cloud folder, recursively: creates the local folder,
/// downloads every file inside it, and recurses into subfolders. A file
/// that already exists locally with the same size is skipped, so a
/// re-run resumes instead of failing on the first file. Returns
/// (files_downloaded, bytes_downloaded). Downloading a folder as a single
/// file used to fail with "filemetas 沒有回傳下載連結 … 錯誤 113",
/// because folders have no download link.
pub fn download_directory_to(
    session: &StoredSession,
    app_root: &str,
    relative_path: &str,
    destination: &Path,
) -> Result<(u64, u64)> {
    anyhow::ensure!(
        !relative_path.trim().is_empty() && relative_path != "/",
        "請指定要下載的資料夾，不可直接下載根目錄"
    );
    fs::create_dir_all(destination)?;
    let mut files = 0u64;
    let mut bytes = 0u64;
    for entry in list_remote_directory(session, app_root, relative_path)? {
        let child_remote = format!("{relative_path}/{}", entry.name);
        let child_dest = destination.join(&entry.name);
        if entry.is_dir {
            let (sub_files, sub_bytes) =
                download_directory_to(session, app_root, &child_remote, &child_dest)?;
            files += sub_files;
            bytes += sub_bytes;
        } else if child_dest.exists()
            && fs::metadata(&child_dest).map(|m| m.len()).unwrap_or(u64::MAX) == entry.size
        {
            files += 1;
        } else {
            bytes += download_file_to(session, app_root, &child_remote, &child_dest)?;
            files += 1;
        }
    }
    Ok((files, bytes))
}

/// Replaces an existing cloud file using the documented `rtype=3` mode.
/// This is intentionally separate from `upload_file_from`, whose default is
/// create-only and refuses a name collision.
pub fn replace_file_from(
    session: &StoredSession,
    app_root: &str,
    source: &Path,
    relative_destination: &str,
) -> Result<u64> {
    upload_file_from_mode(session, app_root, source, relative_destination, true)
}

fn upload_file_from_mode(
    session: &StoredSession,
    app_root: &str,
    source: &Path,
    relative_destination: &str,
    replace_existing: bool,
) -> Result<u64> {
    if session.cookie.is_some() { return crate::webapi::upload_file(session, app_root, source, relative_destination, replace_existing); }
    let remote_path = resolve_app_path(app_root, relative_destination)?;
    anyhow::ensure!(remote_path != app_root.trim().trim_end_matches('/'), "雲端目的地必須包含檔名");

    let metadata = fs::symlink_metadata(source)
        .with_context(|| format!("無法讀取本機檔案：{}", source.display()))?;
    anyhow::ensure!(metadata.file_type().is_file(), "上傳來源必須是一般檔案，不接受資料夾或符號連結");
    let file_size = metadata.len();
    let api_host = normalized_host(&session.api_domain, "api_domain")?;
    // Some accounts get no upload_domain from /oauth/tokeninfo. The documented
    // precreate/create flow posts to the account's own API host anyway, so fall
    // back to it instead of refusing to upload.
    let upload_host = normalized_host(
        session.upload_domain.as_deref().unwrap_or(&session.api_domain),
        "upload_domain",
    )?;
    let client = build_api_client(Duration::from_secs(1800))?;

    // First pass: calculate each chunk MD5 without loading the whole file into memory.
    let mut input = fs::File::open(source)?;
    let total_chunks = chunk_count(file_size);
    anyhow::ensure!(total_chunks <= 100_000, "檔案分片數量超出安全上限");
    let mut block_hashes = Vec::with_capacity(total_chunks as usize);
    let part_size = actual_chunk_size(file_size);
    for index in 0..total_chunks {
        let offset = index * part_size;
        let chunk_len = file_size.saturating_sub(offset).min(part_size) as usize;
        let mut chunk = vec![0u8; chunk_len];
        if chunk_len > 0 {
            input.read_exact(&mut chunk).with_context(|| format!("讀取上傳分片 {index} 失敗"))?;
        }
        block_hashes.push(format!("{:x}", md5::compute(&chunk)));
    }
    anyhow::ensure!(input.metadata()?.len() == file_size, "上傳期間本機檔案大小發生變化，已取消上傳");
    let block_list_json = serde_json::to_string(&block_hashes)?;

    // Pre-create upload session. The real size and target folder must be
    // sent: without `size` TeraBox cannot validate the chunks, and a
    // placeholder/omitted size is one of the ways `create` ends up with
    // nothing to merge (errno 0, no file).
    let (parent_dir, _) = match remote_path.rsplit_once('/') {
        Some((parent, name)) => (parent.to_string(), name.to_string()),
        None => ("/".to_string(), remote_path.clone()),
    };
    let file_size_text_pre = file_size.to_string();
    let mtime_text_pre = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_string());
    let precreate_response = client
        .post(format!("https://{api_host}/openapi/api/precreate"))
        .query(&[("access_tokens", session.access_token.as_str())])
        .form(&[
            ("path", remote_path.as_str()),
            ("size", file_size_text_pre.as_str()),
            ("autoinit", "1"),
            ("target_path", parent_dir.as_str()),
            ("local_mtime", mtime_text_pre.as_str()),
            ("block_list", block_list_json.as_str()),
        ])
        .send()?;
    let status = precreate_response.status();
    let body = precreate_response.text()?;
    anyhow::ensure!(status.is_success(), "TeraBox 預先上傳 HTTP {status}");
    let precreate: PrecreateEnvelope = serde_json::from_str(&body).context("TeraBox 預先上傳回應格式錯誤")?;
    let precreate_errno = errno_from_value(&precreate.errno);
    anyhow::ensure!(precreate_errno == 0, "TeraBox 預先上傳錯誤 {precreate_errno}：{}", precreate.show_msg.as_deref().unwrap_or(""));
    // return_type=2 ("instant upload": this content already exists
    // somewhere) used to return Ok() immediately — even when the file
    // never appeared in the *target* folder. Verify it is really there;
    // if it is not, fall through and upload the chunks for real instead
    // of reporting a success that is not true.
    if precreate.return_type == Some(2) {
        if let Ok(found) = verify_remote_file(session, app_root, relative_destination, Some(file_size)) {
            let _ = found;
            return Ok(file_size);
        }
        if precreate.uploadid.is_none() {
            anyhow::bail!("TeraBox 判定此內容已存在（秒傳），但目標資料夾沒有出現「{relative_destination}」；請改用覆寫上傳或換一個檔名再試");
        }
        tracing::warn!("秒傳回報已存在，但目標資料夾沒有檔案，改為實際上傳分片");
    }
    anyhow::ensure!(
        precreate.return_type.unwrap_or(1) == 1 || precreate.return_type == Some(2),
        "TeraBox 預先上傳回傳未知 return_type"
    );
    let upload_id = precreate.uploadid.context("TeraBox 預先上傳回應缺少 uploadid")?;

    let parts_to_upload = match precreate.block_list {
        Some(parts) => parse_requested_chunks(parts)? ,
        None => (0..total_chunks).collect(),
    };
    let mut seen_parts = std::collections::HashSet::new();
    for part_seq in parts_to_upload {
        anyhow::ensure!(part_seq < total_chunks, "TeraBox 回傳無效分片序號 {part_seq}");
        anyhow::ensure!(seen_parts.insert(part_seq), "TeraBox 回傳重複分片序號 {part_seq}");

        let offset = part_seq * part_size;
        let chunk_len = file_size.saturating_sub(offset).min(part_size) as usize;
        let mut chunk = vec![0u8; chunk_len];
        let mut part_file = fs::File::open(source)?;
        part_file.seek(std::io::SeekFrom::Start(offset))?;
        if chunk_len > 0 {
            part_file.read_exact(&mut chunk).with_context(|| format!("讀取上傳分片 {part_seq} 失敗"))?;
        }
        anyhow::ensure!(
            format!("{:x}", md5::compute(&chunk)) == block_hashes[part_seq as usize],
            "本機檔案在上傳過程中被修改，已中止以避免產生損壞檔案"
        );

        // The chunk endpoint only stores the part under this uploadid
        // when `type=tmpfile` is present, the part carries the real file
        // name (a generic "part.bin" is rejected for some types), and the
        // request looks like a browser upload (Origin header). Missing any
        // of these made chunks vanish: precreate + create both returned
        // errno 0, but there was nothing to merge.
        let cloud_name = remote_path.rsplit('/').next().unwrap_or("part.bin").to_string();
        let part = reqwest::blocking::multipart::Part::bytes(chunk)
            .file_name(cloud_name)
            .mime_str("application/octet-stream")?;
        let form = reqwest::blocking::multipart::Form::new().part("file", part);
        let part_seq_text = part_seq.to_string();
        let part_response = client
            .post(format!("https://{upload_host}/rest/2.0/pcs/superfile2"))
            .query(&[
                ("method", "upload"),
                ("type", "tmpfile"),
                ("app_id", "250528"),
                ("channel", "dubox"),
                ("clienttype", "0"),
                ("web", "1"),
                ("path", remote_path.as_str()),
                ("uploadid", upload_id.as_str()),
                ("partseq", part_seq_text.as_str()),
                ("access_tokens", session.access_token.as_str()),
            ])
            .header(reqwest::header::ORIGIN, format!("https://{upload_host}"))
            .multipart(form)
            .send()?;
        let status = part_response.status();
        let body = part_response.text().context("讀取分片上傳回應失敗")?;
        anyhow::ensure!(status.is_success(), "TeraBox 分片上傳 HTTP {status}");
        let part_result: PartUploadEnvelope = serde_json::from_str(&body)
            .context("TeraBox 分片上傳回應格式錯誤")?;
        if let Some(errno_value) = part_result.errno.as_ref() {
            let errno = errno_from_value(&serde_json::json!({ "errno": errno_value }));
            anyhow::ensure!(errno == 0, "TeraBox 分片上傳錯誤 {errno}：{}", part_result.show_msg.as_deref().unwrap_or(""));
        }
        if let Some(returned_id) = part_result.uploadid.as_deref() {
            anyhow::ensure!(returned_id == upload_id, "TeraBox 回傳的分片 uploadid 不一致");
        }
        if let Some(returned_seq) = part_result.partseq {
            anyhow::ensure!(returned_seq == part_seq, "TeraBox 回傳的分片序號不一致");
        }
    }

    // Re-check the source before commit, including chunks the server did not request.
    let mut verify_file = fs::File::open(source)?;
    for index in 0..total_chunks {
        let offset = index * part_size;
        let chunk_len = file_size.saturating_sub(offset).min(part_size) as usize;
        let mut chunk = vec![0u8; chunk_len];
        if chunk_len > 0 {
            verify_file.read_exact(&mut chunk)?;
        }
        anyhow::ensure!(
            format!("{:x}", md5::compute(&chunk)) == block_hashes[index as usize],
            "本機檔案在上傳期間發生變化，未建立雲端檔案"
        );
    }
    anyhow::ensure!(verify_file.metadata()?.len() == file_size, "本機檔案在上傳期間大小發生變化，未建立雲端檔案");

    // Commit only after all requested parts were uploaded. The documented
    // default rtype=1 does not rename or overwrite a conflicting remote
    // file. rtype/isdir belong in the query string (the web client sends
    // them there); in the form body TeraBox ignored them, so a create
    // that should have been create-only silently behaved otherwise.
    let file_size_text = file_size.to_string();
    let create_once = |rtype: &str| -> Result<()> {
        let create_response = client
            .post(format!("https://{api_host}/openapi/api/create"))
            .query(&[
                ("access_tokens", session.access_token.as_str()),
                ("isdir", "0"),
                ("rtype", rtype),
            ])
            .form(&[
                ("path", remote_path.as_str()),
                ("size", file_size_text.as_str()),
                ("uploadid", upload_id.as_str()),
                ("block_list", block_list_json.as_str()),
                ("local_mtime", mtime_text_pre.as_str()),
                ("target_path", parent_dir.as_str()),
            ])
            .send()?;
        checked_action_response(create_response, "建立雲端檔案")?;
        Ok(())
    };
    let rtype = if replace_existing { "3" } else { "1" };
    match create_once(rtype) {
        Ok(()) => {}
        Err(first) if !replace_existing => {
            // A leftover entry from an earlier failed attempt (or a listing
            // that lags behind) can make the first create fail; retry once
            // in overwrite mode instead of losing the file.
            tracing::warn!("建立雲端檔案失敗，改用覆寫模式重試：{first:#}");
            create_once("3")?;
        }
        Err(error) => return Err(error),
    }
    // Do not trust `errno 0` alone: confirm the file is actually in the
    // target folder before reporting success.
    verify_remote_file(session, app_root, relative_destination, Some(file_size))?;
    Ok(file_size)
}

/// Same rule as the web path (`webapi::filemanager_async`): a delete
/// must be asynchronous (`async=2`). A synchronous folder delete makes
/// the server do the whole recursive delete inside one request and it
/// answers HTTP 500 instead of waiting for it.
fn filemanager_async(operation: &str) -> &'static str {
    if operation == "delete" { "2" } else { "0" }
}

fn filemanager_request(
    session: &StoredSession,
    operation: &str,
    file_list: serde_json::Value,
) -> Result<()> {
    let host = normalized_host(&session.api_domain, "api_domain")?;
    let response = build_api_client(Duration::from_secs(90))?
        .post(format!("https://{host}/openapi/api/filemanager"))
        .query(&[
            ("access_tokens", session.access_token.as_str()),
            ("opera", operation),
            ("async", filemanager_async(operation)),
        ])
        .form(&[("filelist", serde_json::to_string(&file_list)?.as_str())])
        .send()?;
    checked_action_response(response, operation)?;
    Ok(())
}

/// Creates a folder. Only the cookie (web) login supports this; the documented
/// Open Platform API has no folder-creation endpoint.
pub fn create_remote_directory(session: &StoredSession, app_root: &str, relative_path: &str) -> Result<()> {
    if session.cookie.is_some() {
        return crate::webapi::create_directory(session, app_root, relative_path);
    }
    anyhow::bail!("官方 Open Platform 沒有建立資料夾的介面")
}

/// Deletes a single file or directory under the configured application root.
pub fn delete_remote_path(session: &StoredSession, app_root: &str, relative_path: &str) -> Result<()> {
    if session.cookie.is_some() { return crate::webapi::delete_path(session, app_root, relative_path); }
    let path = resolve_app_path(app_root, relative_path)?;
    anyhow::ensure!(path != app_root.trim().trim_end_matches('/'), "禁止刪除應用程式根目錄");
    // filemanager expects a list of *objects* (`[{"path": ...}]`), not
    // bare strings. Sending `["/path"]` returned top-level errno 0 while
    // deleting nothing — the file then "came back" on the next refresh.
    filemanager_request(session, "delete", serde_json::json!([{ "path": path }]))?;
    verify_remote_gone(session, app_root, relative_path)
}

/// Renames a file or directory in its current parent directory. This intentionally
/// accepts only a new basename; use a separate move operation for cross-folder moves.
pub fn rename_remote_path(
    session: &StoredSession,
    app_root: &str,
    relative_path: &str,
    new_name: &str,
) -> Result<()> {
    if session.cookie.is_some() { return crate::webapi::rename_path(session, app_root, relative_path, new_name); }
    let path = resolve_app_path(app_root, relative_path)?;
    anyhow::ensure!(path != app_root.trim().trim_end_matches('/'), "禁止重新命名應用程式根目錄");
    validate_new_name(new_name)?;
    filemanager_request(
        session,
        "rename",
        serde_json::json!([{ "path": path, "newname": new_name }]),
    )?;
    let (parent, _) = match relative_path.rsplit_once('/') {
        Some((parent, name)) => (parent, name),
        None => ("", relative_path),
    };
    let new_relative = if parent.is_empty() { new_name.to_string() } else { format!("{parent}/{new_name}") };
    verify_remote_entry(session, app_root, &new_relative)?;
    verify_remote_gone(session, app_root, relative_path)
}

/// Copies a file or directory to another directory within the app's granted root.
pub fn copy_remote_path(
    session: &StoredSession,
    app_root: &str,
    relative_path: &str,
    relative_destination_dir: &str,
) -> Result<()> {
    if session.cookie.is_some() { return crate::webapi::copy_or_move(session, app_root, relative_path, relative_destination_dir, "copy"); }
    let source = resolve_app_path(app_root, relative_path)?;
    let destination = resolve_app_path(app_root, relative_destination_dir)?;
    anyhow::ensure!(source != app_root.trim().trim_end_matches('/'), "禁止複製應用程式根目錄");
    anyhow::ensure!(destination != source && !destination.starts_with(&format!("{source}/")), "不可將資料夾複製到自身或其子目錄");
    let basename = relative_path.rsplit('/').next().context("來源路徑缺少檔名")?;
    validate_new_name(basename)?;
    filemanager_request(
        session,
        "copy",
        serde_json::json!([{ "path": source, "dest": destination, "newname": basename }]),
    )?;
    let dest_relative = if relative_destination_dir.is_empty() {
        basename.to_string()
    } else {
        format!("{}/{}", relative_destination_dir.trim_end_matches('/'), basename)
    };
    verify_remote_entry(session, app_root, &dest_relative)?;
    Ok(())
}

/// Moves a file or directory to another directory within the app's granted root.
pub fn move_remote_path(
    session: &StoredSession,
    app_root: &str,
    relative_path: &str,
    relative_destination_dir: &str,
) -> Result<()> {
    if session.cookie.is_some() { return crate::webapi::copy_or_move(session, app_root, relative_path, relative_destination_dir, "move"); }
    let source = resolve_app_path(app_root, relative_path)?;
    let destination = resolve_app_path(app_root, relative_destination_dir)?;
    anyhow::ensure!(source != app_root.trim().trim_end_matches('/'), "禁止移動應用程式根目錄");
    anyhow::ensure!(destination != source && !destination.starts_with(&format!("{source}/")), "不可將資料夾移動到自身或其子目錄");
    let basename = relative_path.rsplit('/').next().context("來源路徑缺少檔名")?;
    validate_new_name(basename)?;
    filemanager_request(
        session,
        "move",
        serde_json::json!([{ "path": source, "dest": destination, "newname": basename }]),
    )?;
    let dest_relative = if relative_destination_dir.is_empty() {
        basename.to_string()
    } else {
        format!("{}/{}", relative_destination_dir.trim_end_matches('/'), basename)
    };
    verify_remote_entry(session, app_root, &dest_relative)?;
    verify_remote_gone(session, app_root, relative_path)
}

#[cfg(test)]
mod write_operation_tests {
    use super::*;

    #[test]
    fn empty_file_has_one_empty_chunk_md5() {
        assert_eq!(EMPTY_FILE_MD5, format!("{:x}", md5::compute(b"")));
        assert_eq!(chunk_count(0), 1);
    }

    #[test]
    fn string_errno_is_not_silently_zero() {
        assert_eq!(errno_from_value(&serde_json::json!({"errno": "31066"})), 31066);
        assert_eq!(errno_from_value(&serde_json::json!({"errno": 0})), 0);
        assert_eq!(errno_from_value(&serde_json::json!({"errno": "0"})), 0);
        assert_eq!(errno_from_value(&serde_json::json!({})), 0);
    }

    #[test]
    fn upload_chunk_layout_avoids_tiny_trailing_parts() {
        assert_eq!(chunk_count(0), 1);
        assert_eq!(chunk_count(UPLOAD_CHUNK_SIZE), 1);
        assert_eq!(chunk_count(UPLOAD_CHUNK_SIZE + 1), 2);
        let size = UPLOAD_CHUNK_SIZE + 1;
        let part_size = actual_chunk_size(size);
        let first = part_size;
        let second = size - part_size;
        assert!(first > 4 * 1024 * 1024);
        assert!(second > 4 * 1024 * 1024);
        assert_eq!(chunk_count(UPLOAD_CHUNK_SIZE * 2), 2);
    }

    #[test]
    fn remote_new_name_must_be_a_single_component() {
        assert!(validate_new_name("renamed.txt").is_ok());
        assert!(validate_new_name("../outside.txt").is_err());
        assert!(validate_new_name("folder/name.txt").is_err());
        assert!(validate_new_name("..").is_err());
    }

    #[test]
    fn api_domain_must_be_a_plain_https_host() {
        assert_eq!(normalized_host("api.terabox.com", "api_domain").unwrap(), "api.terabox.com");
        assert_eq!(normalized_host("https://upload.terabox.com/", "upload_domain").unwrap(), "upload.terabox.com");
        assert!(normalized_host("https://upload.terabox.com/evil", "upload_domain").is_err());
        assert!(normalized_host("https://user@upload.terabox.com", "upload_domain").is_err());
        assert!(normalized_host("https://upload.terabox.com:8443", "upload_domain").is_err());
        assert!(normalized_host("http://upload.terabox.com", "upload_domain").is_err());
    }
}
