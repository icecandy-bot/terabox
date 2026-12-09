//! Cookie-based client for TeraBox's *web* API.
//!
//! WARNING: unlike `provider.rs` (documented Open Platform), these endpoints are
//! the undocumented ones the TeraBox website itself uses. They can change or be
//! rate-limited at any time, and using them may be against TeraBox's terms. This
//! module exists for people who cannot obtain Open Platform credentials.

use crate::{oauth::StoredSession, provider::RemoteEntry};
use anyhow::{Context, Result};
use reqwest::{blocking::Client, Method};
use serde_json::{json, Value};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const APP_ID: &str = "250528";
pub const DEFAULT_HOST: &str = "www.terabox.com";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
/// Free accounts only accept 4 MiB upload blocks; larger blocks are for VIP.
const CHUNK_SIZE: u64 = 4 * 1024 * 1024;

/// Per-login state the undocumented web API needs besides the cookie: the
/// regional host TeraBox may redirect us to, the upload endpoint it hands out,
/// and the short-lived `jsToken` that write operations require.
#[derive(Default, Clone)]
struct WebState {
    host: Option<String>,
    upload_prefix: Option<String>,
    upload_host: Option<String>,
    js_token: Option<String>,
    js_token_checked: Option<Instant>,
    bdstoken: Option<String>,
    bdstoken_checked: Option<Instant>,
}

static WEB_STATE: Mutex<Vec<(String, WebState)>> = Mutex::new(Vec::new());

fn with_state<R>(cookie: &str, f: impl FnOnce(&mut WebState) -> R) -> R {
    let mut states = WEB_STATE.lock().unwrap_or_else(|e| e.into_inner());
    let index = match states.iter().position(|(c, _)| c == cookie) {
        Some(index) => index,
        None => {
            states.push((cookie.to_string(), WebState::default()));
            states.len() - 1
        }
    };
    f(&mut states[index].1)
}

fn cached_state<R>(cookie: &str, f: impl FnOnce(&WebState) -> R) -> R {
    let state = WEB_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(c, _)| c == cookie)
        .map(|(_, state)| state.clone())
        .unwrap_or_default();
    f(&state)
}

// ------------------------------------------------------------ validation

/// Accepts a full `Cookie:` header value or just the value of the `ndus` cookie.
pub fn normalize_cookie(input: &str) -> Result<String> {
    let mut value = input.trim();
    if let Some(rest) = value.strip_prefix("Cookie:").or_else(|| value.strip_prefix("cookie:")) {
        value = rest.trim();
    }
    value = value.trim_matches('"');
    anyhow::ensure!(!value.is_empty(), "Cookie 不可為空");
    anyhow::ensure!(
        value.len() <= 8192 && value.chars().all(|c| !c.is_control() && c.is_ascii()),
        "Cookie 只能是單行 ASCII 文字（請不要貼入換行或中文）"
    );
    let cookie = if value.contains('=') { value.to_string() } else { format!("ndus={value}") };
    anyhow::ensure!(cookie.contains("ndus="), "Cookie 內必須包含 ndus（TeraBox 登入憑證）");
    Ok(cookie)
}

/// Hosts that may receive the login cookie.
fn is_terabox_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    ["terabox.com", "1024terabox.com", "1024tera.com", "terabox.app", "teraboxapp.com"]
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

fn checked_host(host: &str) -> Result<String> {
    let host = host.trim().to_ascii_lowercase();
    anyhow::ensure!(
        !host.is_empty() && host.len() <= 253
            && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
            && is_terabox_host(&host),
        "不允許的 TeraBox 網域：{host}"
    );
    Ok(host)
}

/// Web-mode root. Empty means the whole drive ("/").
fn resolve_web_path(root: &str, relative: &str) -> Result<String> {
    let root = root.trim();
    let mut path = String::new();
    let mut push = |part: &str| -> Result<()> {
        anyhow::ensure!(
            part != "." && part != ".." && !part.contains('\\') && !part.contains('?')
                && !part.contains('#') && !part.contains('\0'),
            "遠端路徑包含不允許的部分"
        );
        path.push('/');
        path.push_str(part);
        Ok(())
    };
    for part in root.split('/').filter(|p| !p.is_empty()) { push(part)?; }
    for part in relative.split('/').filter(|p| !p.is_empty()) { push(part)?; }
    if path.is_empty() { path.push('/'); }
    Ok(path)
}

fn root_path(root: &str) -> Result<String> { resolve_web_path(root, "") }

fn validate_name(name: &str) -> Result<()> {
    anyhow::ensure!(!name.trim().is_empty() && name != "." && name != "..", "名稱無效");
    anyhow::ensure!(
        !name.contains('/') && !name.contains('\\') && !name.contains('?') && !name.contains('#') && !name.contains('\0'),
        "新名稱只能是單一檔名，不可包含路徑或特殊字元"
    );
    Ok(())
}

// ------------------------------------------------------------- transport

fn cookie_of(session: &StoredSession) -> Result<&str> {
    session.cookie.as_deref().context("此帳號不是 Cookie 登入")
}

fn host_of(session: &StoredSession) -> Result<String> {
    let host = if session.api_domain.trim().is_empty() { DEFAULT_HOST } else { session.api_domain.as_str() };
    let host = checked_host(host)?;
    // Some accounts are served from a regional host; TeraBox reports it in the
    // `Url-Domain-Prefix` response header when the session hits the wrong one.
    if let Ok(cookie) = cookie_of(session) {
        if let Some(regional) = cached_state(cookie, |state| state.host.clone()) {
            return checked_host(&regional);
        }
    }
    Ok(host)
}

/// One shared client for every API call: building a fresh one per request threw
/// away the connection pool, so each call paid for a new TLS handshake (this was
/// most of the "everything feels slow"). Per-request timeouts are set by the
/// caller.
static SHARED_CLIENT: std::sync::OnceLock<Client> = std::sync::OnceLock::new();

fn client() -> Result<&'static Client> {
    if let Some(client) = SHARED_CLIENT.get() {
        return Ok(client);
    }
    let built = Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(15))
        .pool_idle_timeout(Duration::from_secs(90))
        .user_agent(USER_AGENT)
        .build()?;
    Ok(SHARED_CLIENT.get_or_init(|| built))
}

/// `dp-logid`: the device/log id the web client sends on every request.
/// The real web client builds it as digits only —
/// `<6-digit session><10-digit uk><4-digit counter>`, the counter
/// incrementing on every request. An earlier version sent
/// `{unix-seconds}-{8 hex chars}`; list/upload tolerated that, but
/// delete is the one call that kept 500ing, so match the browser's
/// format exactly. The server is believed to use it only for logging,
/// but there is no reason to differ from the browser here.
static DP_LOGID_PARTS: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
static DP_LOGID_COUNTER: AtomicU64 = AtomicU64::new(0);

fn random_digits(len: usize) -> String {
    // uuid v4 bytes, mapped to decimal digits — good enough for a log id.
    uuid::Uuid::new_v4()
        .as_bytes()
        .iter()
        .map(|b| char::from_digit((b % 10) as u32, 10).unwrap_or('0'))
        .take(len)
        .collect()
}

fn dp_logid() -> String {
    let (session, uk) = DP_LOGID_PARTS.get_or_init(|| {
        (random_digits(6), format!("00{}", random_digits(8)))
    });
    let count = DP_LOGID_COUNTER.fetch_add(1, Ordering::Relaxed) % 10_000;
    format!("{session}{uk}{count:04}")
}

fn common_query(extra: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut query = vec![
        ("app_id".to_string(), APP_ID.to_string()),
        ("web".to_string(), "1".to_string()),
        ("channel".to_string(), "dubox".to_string()),
        ("clienttype".to_string(), "0".to_string()),
        ("dp-logid".to_string(), dp_logid().to_string()),
    ];
    query.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    query
}

/// Errnos that mean the short-lived `jsToken` went stale. TeraBox expects the
/// client to fetch a fresh one and retry the call.
fn is_stale_token(errno: i64) -> bool {
    matches!(errno, 4000020 | 4000023 | 400141 | 400810 | 450016)
}

fn errno_message(errno: i64, message: &str) -> String {
    let hint = match errno {
        -6 | 104 => "Cookie 已失效或尚未登入，請重新登入 TeraBox",
        4000020 | 4000023 | 400141 | 400810 | 450016 => {
            "登入驗證碼（jsToken）已過期；程式已自動更新並重試，若仍失敗請重新登入"
        }
        9000 => "TeraBox 在此地區尚未開放（可能需要 VPN 或改用地區網域）",
        -9 | 31066 | 36010 => "檔案或資料夾不存在",
        -8 | -7 => "路徑已存在或名稱不合法",
        31034 | 31299 => "操作太頻繁或被 TeraBox 限制，請稍後再試",
        -10 | 31062 | 36009 => "雲端空間不足",
        _ => "",
    };
    format!("TeraBox 錯誤 {errno}：{}{}", hint, if message.is_empty() { String::new() } else { format!("（{message}）") })
}

/// Whether an error message is TeraBox saying the item (or its parent)
/// does not exist: -9 / 31066 / 36010, or the plain "雲端項目不存在".
/// Callers use it to tell "already gone" apart from a real failure.
pub fn is_not_found_message(message: &str) -> bool {
    message.contains("雲端項目不存在")
        || message.contains("錯誤 -9：")
        || message.contains("錯誤 31066：")
        || message.contains("錯誤 36010：")
}

/// `errno` is a number in most responses but a quoted string in a few; reading
/// only numbers silently turned those failures into successes.
fn errno_of(value: &Value) -> i64 {
    match value.get("errno") {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|n| n as i64)).unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn check_errno(value: &Value) -> Result<()> {
    let errno = errno_of(value);
    if errno != 0 {
        let message = value.get("show_msg").or_else(|| value.get("errmsg")).and_then(Value::as_str).unwrap_or("");
        anyhow::bail!("{}", errno_message(errno, message));
    }
    Ok(())
}

fn request_json(
    session: &StoredSession,
    method: Method,
    path: &str,
    query: Vec<(String, String)>,
    form: Option<Vec<(String, String)>>,
    timeout: Duration,
) -> Result<Value> {
    let mut refreshed = false;
    loop {
        let host = host_of(session)?;
        let mut query = query.clone();
        // Every web-API call carries the page's jsToken; writes are rejected
        // with errno 4000023/450016 once it goes stale.
        if let Some(token) = js_token(session) {
            query.push(("jsToken".to_string(), token));
        }
        let mut request = client()?
            .request(method.clone(), format!("https://{host}{path}"))
            .timeout(timeout)
            .query(&query)
            .header(reqwest::header::COOKIE, cookie_of(session)?)
            .header(reqwest::header::REFERER, format!("https://{host}/main"))
            .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
            .header(reqwest::header::ORIGIN, format!("https://{host}"))
            .header("X-Requested-With", "XMLHttpRequest")
            .header("sec-fetch-site", "same-origin")
            .header("sec-fetch-mode", "cors")
            .header("sec-fetch-dest", "empty");
        if let Some(form) = &form {
            request = request.form(form);
        }
        let response = request.send().with_context(|| format!("連線 TeraBox 失敗：{path}"))?;
        let status = response.status();
        let domain_prefix = response
            .headers()
            .get("url-domain-prefix")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let body = response.text().context("讀取 TeraBox 回應失敗")?;
        let snippet: String = body.chars().take(200).collect();
        anyhow::ensure!(status.is_success(), "TeraBox HTTP {status}（{path}）：{snippet}");
        let value: Value = serde_json::from_str(&body)
            .with_context(|| format!("TeraBox 回應不是 JSON（{path}）。Cookie 可能已失效，或請求被 TeraBox 擋下。回應開頭：{snippet}"))?;
        let errno = errno_of(&value);
        // errno -6 with a `Url-Domain-Prefix` header means "this account lives on
        // another regional host", not "logged out".
        if !refreshed && (is_stale_token(errno) || (errno == -6 && domain_prefix.is_some())) {
            refreshed = true;
            refresh_web_state(session, domain_prefix.as_deref());
            tracing::info!("TeraBox 要求更新 jsToken／地區網域（errno {errno}），重新取得後重試 {path}");
            continue;
        }
        check_errno(&value)?;
        return Ok(value);
    }
}

fn is_host_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Drops the cached web tokens (and adopts a regional host when TeraBox sends
/// one) so the next request is built from fresh values.
fn refresh_web_state(session: &StoredSession, domain_prefix: Option<&str>) {
    let Ok(cookie) = cookie_of(session) else { return };
    with_state(cookie, |state| {
        state.js_token = None;
        state.js_token_checked = None;
        state.bdstoken = None;
        state.bdstoken_checked = None;
        state.upload_host = None;
        if let Some(prefix) = domain_prefix.map(str::trim).filter(|value| is_host_label(value)) {
            state.upload_prefix = Some(prefix.to_string());
            state.host = Some(format!("{prefix}.terabox.com"));
        }
    });
}

/// The `jsToken` is embedded in the logged-in page, in both encoded
/// (`fn%28%22…%22%29`) and plain (`fn("…")`) forms. It rotates, so it is cached
/// per login and re-read whenever TeraBox reports it as stale.
fn js_token(session: &StoredSession) -> Option<String> {
    let cookie = cookie_of(session).ok()?.to_string();
    let (cached, checked) = cached_state(&cookie, |state| (state.js_token.clone(), state.js_token_checked));
    if let Some(token) = cached {
        return Some(token);
    }
    // Do not hammer the site when a cookie simply has no token (e.g. logged out).
    if checked.map(|at| at.elapsed() < Duration::from_secs(60)).unwrap_or(false) {
        return None;
    }
    with_state(&cookie, |state| state.js_token_checked = Some(Instant::now()));
    for path in ["/home", "/main", "/"] {
        let Ok(html) = fetch_page(session, path) else { continue };
        if let Some(token) = extract_js_token(&html) {
            with_state(&cookie, |state| state.js_token = Some(token.clone()));
            return Some(token);
        }
    }
    tracing::warn!("取不到 jsToken；上傳／刪除／改名可能被 TeraBox 拒絕（errno 4000023）");
    None
}

fn extract_js_token(html: &str) -> Option<String> {
    const KEY: &str = "jsToken";
    let mut from = 0;
    while let Some(found) = html[from..].find(KEY) {
        let start = from + found + KEY.len();
        let window = &html[start..html.len().min(start + 512)];
        for opener in ["%22", "\""] {
            let Some(at) = window.find(opener) else { continue };
            let token: String = window[at + opener.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect();
            if token.len() >= 16 {
                return Some(token);
            }
        }
        from = start;
    }
    None
}

/// `bdstoken` is the web client's CSRF token for filemanager calls
/// (delete / rename / copy / move). Upload and create work without it,
/// which is why only filemanager operations failed with a bare
/// `HTTP 500` while everything else worked. It is read from the
/// logged-in page, exactly where the web client reads it
/// (`window.__INITIAL_STATE__.bdstoken` or `window.templateData.bdstoken`),
/// and cached per login, like `jsToken`. The web client never calls
/// `gettemplatevariable` for it, so neither do we.
fn bdstoken(session: &StoredSession) -> Option<String> {
    let cookie = cookie_of(session).ok()?.to_string();
    let (cached, checked) = cached_state(&cookie, |state| (state.bdstoken.clone(), state.bdstoken_checked));
    if let Some(token) = cached {
        return Some(token);
    }
    if checked.map(|at| at.elapsed() < Duration::from_secs(60)).unwrap_or(false) {
        return None;
    }
    with_state(&cookie, |state| state.bdstoken_checked = Some(Instant::now()));
    for path in ["/main", "/home", "/"] {
        let Ok(html) = fetch_page(session, path) else { continue };
        if let Some(token) = extract_bdstoken_from_html(&html) {
            with_state(&cookie, |state| state.bdstoken = Some(token.clone()));
            return Some(token);
        }
    }
    tracing::warn!("取不到 bdstoken；刪除／改名／複製／移動可能被 TeraBox 以 HTTP 500 拒絕");
    None
}

/// Reads `bdstoken` from a page that embeds it as JSON
/// (`"bdstoken":"<token>"`, in `__INITIAL_STATE__` or `templateData`).
/// Only the value right after the key counts: a loose scan would
/// mistake the next long string (e.g. `pcftoken`) for the token when
/// `bdstoken` is empty, as on a logged-out page.
fn extract_bdstoken_from_html(html: &str) -> Option<String> {
    const KEY: &str = "\"bdstoken\"";
    let mut from = 0;
    while let Some(found) = html[from..].find(KEY) {
        let after_key = html[from + found + KEY.len()..].trim_start();
        let Some(after_colon) = after_key.strip_prefix(':') else {
            from += found + KEY.len();
            continue;
        };
        let Some(after_quote) = after_colon.trim_start().strip_prefix('"') else {
            from += found + KEY.len();
            continue;
        };
        let token: String = after_quote
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if token.len() >= 16 {
            return Some(token);
        }
        from += found + KEY.len();
    }
    None
}

fn get_json(session: &StoredSession, path: &str, extra: &[(&str, &str)]) -> Result<Value> {
    request_json(session, Method::GET, path, common_query(extra), None, Duration::from_secs(45))
}

fn fetch_page(session: &StoredSession, path: &str) -> Result<String> {
    let host = host_of(session)?;
    let response = client()?
        .get(format!("https://{host}{path}"))
        .timeout(Duration::from_secs(45))
        .header(reqwest::header::COOKIE, cookie_of(session)?)
        .header(reqwest::header::ACCEPT, "text/html,application/xhtml+xml")
        .send()?;
    anyhow::ensure!(response.status().is_success(), "HTTP {}", response.status());
    Ok(response.text()?)
}

/// Query pairs for write operations. Only `jsToken` (added by
/// `request_json`) is sent here; `bdstoken` is added by `filemanager`
/// alone, because that is the one write endpoint that requires it.
/// Sending a guessed token made TeraBox reject otherwise valid writes,
/// so it is only ever sent when actually fetched from TeraBox.
fn write_query(extra: &[(&str, &str)]) -> Vec<(String, String)> { common_query(extra) }

fn number(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().map(|n| n.max(0.0) as u64)),
        Value::String(s) => s.trim().replace(',', "").parse().ok(),
        _ => None,
    }
}

// ------------------------------------------------------------- public API

/// Checks that the cookie really is logged in. Returns (total, used) bytes.
pub fn verify_cookie(session: &StoredSession) -> Result<(u64, u64)> {
    // /api/check/login is the lightest endpoint that proves the session is live.
    // Quota is only informational, so a quota hiccup must not fail a good login.
    let login = get_json(session, "/api/check/login", &[]);
    let quota = query_quota(session);
    if let (Err(login_error), Err(_)) = (&login, &quota) {
        anyhow::bail!("Cookie 驗證失敗：{login_error:#}");
    }
    if let Err(error) = &login {
        tracing::warn!("TeraBox /api/check/login 失敗，但容量查詢成功，視為已登入：{error:#}");
    }
    match quota {
        Ok(quota) => Ok(quota),
        Err(error) => {
            tracing::warn!("登入成功，但讀取雲端容量失敗：{error:#}");
            Ok((0, 0))
        }
    }
}

pub fn query_quota(session: &StoredSession) -> Result<(u64, u64)> {
    let first = get_json(session, "/api/quota", &[("checkfree", "1"), ("checkexpire", "1")])
        .and_then(|value| parse_quota(&value));
    match first {
        Ok(quota) => Ok(quota),
        Err(quota_error) => {
            // TeraBox keeps a second (Baidu-derived) quota endpoint around; it
            // wraps the numbers in `quota` and is worth a try before giving up.
            let fallback = get_json(session, "/rest/2.0/xpan/nas", &[("method", "uinfo")])
                .and_then(|value| parse_quota(value.get("quota").unwrap_or(&value)));
            match (fallback, quota_error) {
                (Ok(quota), _) => Ok(quota),
                (Err(_), error) => Err(error),
            }
        }
    }
}

/// `/api/quota` reports `total`/`used` in bytes. A few responses wrap the
/// numbers in a `data` object, report them as strings, or only report `free`
/// (in which case the total is what is free plus what is already used).
fn parse_quota(value: &Value) -> Result<(u64, u64)> {
    let root = match value.get("data") {
        Some(data) if data.get("total").is_some() || data.get("used").is_some() => data,
        _ => value,
    };
    let free = number(root.get("free"));
    let total = number(root.get("total"))
        .or_else(|| free.map(|free| free.saturating_add(number(root.get("used")).unwrap_or(0))))
        .context("TeraBox 容量回應缺少 total")?;
    // Some responses leave `used` out and only report `free`, which made the card
    // claim the account was empty.
    let used = number(root.get("used"))
        .or_else(|| free.map(|free| total.saturating_sub(free)))
        .unwrap_or(0);
    Ok((total, used.min(total)))
}

fn parse_entry(item: &Value) -> Option<RemoteEntry> {
    let name = item.get("server_filename").and_then(Value::as_str)
        .or_else(|| item.get("path").and_then(Value::as_str).and_then(|p| p.rsplit('/').next()))?
        .to_string();
    Some(RemoteEntry {
        name,
        fs_id: number(item.get("fs_id")),
        is_dir: number(item.get("isdir")).unwrap_or(0) == 1,
        size: number(item.get("size")).unwrap_or(0),
        modified_unix: number(item.get("server_mtime")).unwrap_or(0) as i64,
        md5: item.get("md5").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string),
    })
}

pub fn list_directory(session: &StoredSession, root: &str, relative: &str) -> Result<Vec<RemoteEntry>> {
    let dir = resolve_web_path(root, relative)?;
    list_path(session, &dir).map(|items| items.into_iter().map(|(entry, _)| entry).collect())
}

/// Entries plus each file's `dlink` when the list response includes one.
fn list_path(session: &StoredSession, dir: &str) -> Result<Vec<(RemoteEntry, Option<String>)>> {
    const PAGE_SIZE: usize = 100;
    let mut all = Vec::new();
    for page in 1..=1000u32 {
        let page_text = page.to_string();
        let value = get_json(session, "/api/list", &[
            ("dir", dir), ("num", "100"), ("page", page_text.as_str()),
            ("order", "name"), ("desc", "0"), ("showempty", "0"),
        ])?;
        let items = value.get("list").and_then(Value::as_array).cloned().unwrap_or_default();
        let count = items.len();
        all.extend(items.iter().filter_map(|item| {
            let dlink = item.get("dlink").and_then(Value::as_str).map(str::to_string);
            parse_entry(item).map(|entry| (entry, dlink))
        }));
        if count < PAGE_SIZE { return Ok(all); }
    }
    anyhow::bail!("檔案數量超過安全查詢上限；請縮小查詢目錄")
}

/// Standard RC4 keystream XOR, base64-encoded: the `sign` the web client computes
/// from the template variables (sign = rc4(key = sign3, data = sign1)).
fn rc4_sign(key: &str, data: &str) -> String {
    let key = key.as_bytes();
    let mut state: Vec<u8> = (0..=255u8).collect();
    let mut j = 0usize;
    if !key.is_empty() {
        for i in 0..256 {
            j = (j + state[i] as usize + key[i % key.len()] as usize) % 256;
            state.swap(i, j);
        }
    }
    let (mut i, mut j) = (0usize, 0usize);
    let mut out = Vec::with_capacity(data.len());
    for byte in data.bytes() {
        i = (i + 1) % 256;
        j = (j + state[i] as usize) % 256;
        state.swap(i, j);
        out.push(byte ^ state[(state[i] as usize + state[j] as usize) % 256]);
    }
    base64_encode(&out)
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[n as usize & 63] as char } else { '=' });
    }
    out
}

/// Tries three ways to get a download link, because the web interface is
/// undocumented: the listing's own dlink, filemetas, and the signed /api/download.
fn dlink_for(session: &StoredSession, remote_path: &str) -> Result<(String, Option<u64>)> {
    let (parent, name) = remote_path.rsplit_once('/').context("路徑格式錯誤")?;
    let parent = if parent.is_empty() { "/" } else { parent };
    let mut failures: Vec<String> = Vec::new();

    // /api/filemetas is a single request that returns a usable link for most
    // accounts, so it is tried before the (paged) directory listing.
    let target = serde_json::to_string(&[remote_path])?;
    match get_json(session, "/api/filemetas", &[("target", target.as_str()), ("dlink", "1"), ("origin", "dlna")]) {
        Ok(value) => {
            let first = value.get("info").or_else(|| value.get("list")).and_then(Value::as_array).and_then(|a| a.first());
            if let Some(link) = first.and_then(|i| i.get("dlink")).and_then(Value::as_str).filter(|l| !l.is_empty()) {
                let size = first.and_then(|i| number(i.get("size")));
                return Ok((link.to_string(), size));
            }
            failures.push("filemetas 沒有回傳下載連結".into());
        }
        Err(error) => failures.push(format!("filemetas：{error:#}")),
    }

    let (entry, listed_dlink) = list_path(session, parent)?
        .into_iter()
        .find(|(entry, _)| entry.name == name)
        .with_context(|| format!("雲端找不到檔案：{remote_path}"))?;
    anyhow::ensure!(
        !entry.is_dir,
        "「{remote_path}」是資料夾，沒有單一檔案的下載連結；請下載整個資料夾，或從檔案總管把檔案複製出來"
    );
    let size = Some(entry.size);
    if let Some(link) = listed_dlink.filter(|l| !l.is_empty()) {
        return Ok((link, size));
    }
    failures.push("列表沒有附下載連結".into());

    let signed = (|| -> Result<String> {
        let fs_id = entry.fs_id.context("缺少 fs_id")?;
        let vars = get_json(session, "/api/home/info", &[])
            .or_else(|_| get_json(session, "/api/gettemplatevariable", &[("fields", r#"["sign1","sign2","sign3","timestamp"]"#)]))?;
        let field = |key: &str| vars.pointer(&format!("/result/{key}")).or_else(|| vars.pointer(&format!("/data/{key}"))).or_else(|| vars.get(key)).map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        });
        let (sign1, sign3) = (field("sign1"), field("sign3"));
        let (sign1, sign3) = (sign1.context("缺少 sign1")?, sign3.context("缺少 sign3")?);
        let sign = rc4_sign(&sign3, &sign1);
        // The signed request needs the *current* timestamp; the one embedded in
        // the page data is only key material and is often already expired.
        let timestamp = now().to_string();
        let fidlist = format!("[{fs_id}]");
        let value = get_json(session, "/api/download", &[
            ("type", "dlink"), ("fidlist", fidlist.as_str()), ("sign", sign.as_str()),
            ("timestamp", timestamp.as_str()), ("need_speed", "1"), ("vip", "2"),
        ])?;
        value.get("dlink").and_then(Value::as_array).and_then(|a| a.first())
            .and_then(|i| i.get("dlink")).and_then(Value::as_str).filter(|l| !l.is_empty())
            .map(str::to_string).context("回應沒有 dlink")
    })();
    match signed {
        Ok(link) => Ok((link, size)),
        Err(error) => {
            failures.push(format!("簽名下載介面：{error:#}"));
            anyhow::bail!("無法取得下載連結（{}）", failures.join("；"))
        }
    }
}

/// Resolves a TeraBox download link. TeraBox answers with a redirect to a signed
/// CDN URL, so redirects are followed by hand: the login cookie is attached only
/// to TeraBox hosts and never to the CDN the link finally points at.
fn open_download(session: &StoredSession, start: reqwest::Url, timeout: Duration) -> Result<reqwest::blocking::Response> {
    // The link may already point at a CDN host; that is fine, because the login
    // cookie is only ever attached to TeraBox hosts below.
    anyhow::ensure!(start.scheme() == "https", "下載連結不是 HTTPS，已拒絕下載");
    let client = Client::builder()
        .https_only(true)
        .timeout(timeout)
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let referer = format!("https://{}/main", host_of(session)?);
    let mut url = start;
    for _ in 0..6 {
        anyhow::ensure!(url.scheme() == "https", "下載重新導向到非 HTTPS 網址，已拒絕");
        let mut request = client.get(url.clone()).header(reqwest::header::REFERER, &referer);
        if url.host_str().map(is_terabox_host).unwrap_or(false) {
            request = request.header(reqwest::header::COOKIE, cookie_of(session)?);
        }
        let response = request.send()?;
        if response.status().is_redirection() {
            let location = response.headers().get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok()).context("重新導向缺少 Location")?;
            url = url.join(location).context("重新導向網址格式錯誤")?;
            continue;
        }
        return Ok(response);
    }
    anyhow::bail!("下載重新導向次數過多")
}

pub fn download_file_to(session: &StoredSession, root: &str, relative: &str, destination: &Path) -> Result<u64> {
    let remote_path = resolve_web_path(root, relative)?;
    anyhow::ensure!(remote_path != root_path(root)?, "請指定檔案路徑");
    anyhow::ensure!(!destination.exists(), "本機目的檔案已存在，為避免覆寫已取消下載");
    let parent = destination.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;

    let (dlink, expected_size) = dlink_for(session, &remote_path)?;
    let url = reqwest::Url::parse(&dlink).context("下載連結格式錯誤")?;

    let temp_path = parent.join(format!(".terabox-{}.part", uuid::Uuid::new_v4()));
    let result = (|| -> Result<u64> {
        let mut response = open_download(session, url, Duration::from_secs(1800))?;
        let status = response.status();
        anyhow::ensure!(status.is_success(), "TeraBox 下載 HTTP {status}");
        let expected_length = response.content_length();
        let mut output = OpenOptions::new().write(true).create_new(true).open(&temp_path)?;
        // A larger buffer matters here: the drive hands the whole file through
        // this copy on first open, and the default 8 KiB copy loop is slow for
        // large media files.
        let bytes = copy_with_buffer(&mut response, &mut output)?;
        if let Some(expected) = expected_length {
            anyhow::ensure!(bytes == expected, "下載資料長度不完整：預期 {expected} bytes，實際 {bytes} bytes");
        }
        if let Some(expected) = expected_size {
            anyhow::ensure!(bytes == expected, "下載檔案大小與雲端不一致：預期 {expected} bytes，實際 {bytes} bytes");
        }
        output.sync_all()?;
        drop(output);
        fs::rename(&temp_path, destination).context("下載完成，但無法將暫存檔移至目的地")?;
        Ok(bytes)
    })();
    if result.is_err() { let _ = fs::remove_file(&temp_path); }
    result
}

fn copy_with_buffer(reader: &mut impl Read, writer: &mut impl std::io::Write) -> Result<u64> {
    let mut buffer = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            return Ok(total);
        }
        writer.write_all(&buffer[..read])?;
        total += read as u64;
    }
}

fn read_chunk(file: &mut File, index: u64, size: u64) -> Result<Vec<u8>> {
    let offset = index * CHUNK_SIZE;
    let length = CHUNK_SIZE.min(size.saturating_sub(offset)) as usize;
    file.seek(SeekFrom::Start(offset))?;
    let mut buffer = vec![0u8; length];
    file.read_exact(&mut buffer)?;
    Ok(buffer)
}

/// Asks TeraBox which upload host to use. The answer is per account/region and
/// cached for the session; the web client asks `{prefix}-data.terabox.com`
/// (prefix from the `Url-Domain-Prefix` header, "jp" when unknown).
fn upload_host(session: &StoredSession) -> String {
    let Ok(cookie) = cookie_of(session).map(str::to_string) else {
        return DEFAULT_HOST.to_string();
    };
    if let Some(host) = cached_state(&cookie, |state| state.upload_host.clone()) {
        return host;
    }
    let Ok(api_host) = host_of(session) else { return DEFAULT_HOST.to_string() };
    let prefix = cached_state(&cookie, |state| state.upload_prefix.clone())
        .unwrap_or_else(|| "jp".to_string());
    let mut candidates = vec![format!("{prefix}-data.terabox.com"), api_host.clone()];
    if candidates[0] == api_host {
        candidates.pop();
    }
    for candidate in candidates {
        let located = (|| -> Result<String> {
            // The web client only sends `method`; extra parameters made the
            // endpoint answer with an error instead of a host.
            let response = client()?
                .get(format!("https://{candidate}/rest/2.0/pcs/file"))
                .timeout(Duration::from_secs(30))
                .query(&[("method", "locateupload")])
                .header(reqwest::header::COOKIE, cookie_of(session)?)
                .header(reqwest::header::REFERER, format!("https://{api_host}/main"))
                .send()?;
            anyhow::ensure!(response.status().is_success(), "HTTP {}", response.status());
            let value: Value = response.json().context("locateupload 回應不是 JSON")?;
            let host = value.get("host").and_then(Value::as_str).context("locateupload 沒有 host")?;
            checked_host(host)
        })();
        match located {
            Ok(host) => {
                with_state(&cookie, |state| state.upload_host = Some(host.clone()));
                return host;
            }
            Err(error) => tracing::warn!("{candidate} 取得上傳主機失敗（{error:#}）"),
        }
    }
    tracing::warn!("取得上傳主機失敗，改用 {api_host}");
    api_host
}

pub fn upload_file(session: &StoredSession, root: &str, source: &Path, relative: &str, replace: bool) -> Result<u64> {
    let remote_path = resolve_web_path(root, relative)?;
    anyhow::ensure!(remote_path != root_path(root)?, "雲端目的地必須包含檔名");
    let metadata = fs::symlink_metadata(source).with_context(|| format!("無法讀取本機檔案：{}", source.display()))?;
    anyhow::ensure!(metadata.file_type().is_file(), "上傳來源必須是一般檔案");
    // Empty files take the same path with an empty block list; rejecting them
    // aborted whole folder copies (Explorer creates "New > Text Document" as a
    // 0-byte file first).
    let size = metadata.len();
    let mtime = metadata.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);

    // An empty file is one empty chunk, not zero chunks. Sending
    // `block_list: []` made precreate succeed and create nothing, so a
    // 0-byte file (Explorer creates one first for "New > Text Document",
    // and for every empty file) silently disappeared.
    let chunks = if size == 0 { 1 } else { size.div_ceil(CHUNK_SIZE) };
    let mut file = File::open(source)?;
    let mut md5s = Vec::with_capacity(chunks as usize);
    if size == 0 {
        md5s.push(crate::provider::EMPTY_FILE_MD5.to_string());
    } else {
        for index in 0..chunks {
            md5s.push(format!("{:x}", md5::compute(read_chunk(&mut file, index, size)?)));
        }
    }
    let block_list = serde_json::to_string(&md5s)?;
    let rtype = if replace { "3" } else { "1" };
    let parent = remote_path.rsplit_once('/').map(|(p, _)| if p.is_empty() { "/".to_string() } else { p.to_string() }).unwrap_or_else(|| "/".into());
    let size_text = size.to_string();
    let mtime_text = mtime.to_string();

    // `precreate` has to be given the real size and the real chunk hashes: the
    // shard upload is validated against them (Baidu's documentation lists a
    // "分片缺失" error when the size or the block list disagree), and a placeholder
    // list made `create` believe every block was already stored, so nothing was
    // assembled and the file never showed up.
    let pre = request_json(
        session, Method::POST, "/api/precreate",
        write_query(&[]),
        Some(vec![
            ("path".into(), remote_path.clone()), ("size".into(), size_text.clone()),
            ("autoinit".into(), "1".into()),
            ("target_path".into(), parent.clone()), ("block_list".into(), block_list.clone()),
            ("local_mtime".into(), mtime_text.clone()), ("file_limit_switch_v34".into(), "true".into()),
        ]),
        Duration::from_secs(60),
    )?;
    // `return_type: 2` means TeraBox already stores this content. It used
    // to return Ok() immediately — even when the file never appeared in
    // the *target* folder (duplicate/common content, e.g. a small .js /
    // .html / empty file that already exists elsewhere). Verify it is
    // really there; if it is not, upload the chunks for real.
    if number(pre.get("return_type")) == Some(2) {
        match verify_remote_entry(session, root, relative) {
            Ok(found) if found.size == size => {
                tracing::info!("TeraBox 判定 {remote_path} 為秒傳，且已確認在目標資料夾");
                return Ok(size);
            }
            _ => {
                if pre.get("uploadid").and_then(Value::as_str).is_none() {
                    anyhow::bail!("TeraBox 判定此內容已存在（秒傳），但目標資料夾沒有出現「{remote_path}」；請改用覆寫上傳或換一個檔名再試");
                }
                tracing::warn!("秒傳回報已存在，但目標資料夾沒有檔案，改為實際上傳分片");
            }
        }
    }
    let upload_id = pre.get("uploadid").and_then(Value::as_str).context("precreate 沒有回傳 uploadid")?.to_string();
    // Upload every block instead of trusting the response's `block_list`: its
    // shape differs between responses and misreading it silently skipped all
    // chunks, so the final create failed with a missing-content error.
    let host = upload_host(session);
    let referer = format!("https://{}/main", host_of(session)?);
    // The multipart filename is the cloud file name (not a generic "blob");
    // TeraBox's chunk endpoint rejects some uploads when the part is unnamed.
    let cloud_name = remote_path.rsplit('/').next().unwrap_or("blob").to_string();

    let mut block_md5s: Vec<String> = Vec::with_capacity(chunks as usize);
    for index in 0..chunks {
        let data = read_chunk(&mut file, index, size)?;
        let expected_md5 = md5s[index as usize].clone();
        let mut uploaded_md5 = expected_md5.clone();
        let mut last_error = None;
        for attempt in 1..=3u32 {
            let part = reqwest::blocking::multipart::Part::bytes(data.clone())
                .file_name(cloud_name.clone())
                .mime_str("application/octet-stream")
                .context("建立分片上傳內容失敗")?;
            let form = reqwest::blocking::multipart::Form::new().part("file", part);
            let index_text = index.to_string();
            let outcome = (|| -> Result<String> {
                let response = client()?
                    .post(format!("https://{host}/rest/2.0/pcs/superfile2"))
                    .timeout(Duration::from_secs(300))
                    .query(&[
                        ("method", "upload"), ("type", "tmpfile"), ("app_id", APP_ID),
                        ("channel", "dubox"), ("clienttype", "0"), ("web", "1"),
                        ("path", remote_path.as_str()), ("uploadid", upload_id.as_str()), ("partseq", index_text.as_str()),
                    ])
                    .header(reqwest::header::COOKIE, cookie_of(session)?)
                    .header(reqwest::header::REFERER, &referer)
                    .header(reqwest::header::ORIGIN, format!("https://{host}"))
                    .header("X-Requested-With", "XMLHttpRequest")
                    .multipart(form)
                    .send()?;
                anyhow::ensure!(response.status().is_success(), "分片上傳 HTTP {}", response.status());
                let body = response.text().context("讀取分片上傳回應失敗")?;
                let value: Value = serde_json::from_str(&body)
                    .with_context(|| format!("分片上傳回應不是 JSON：{}", body.chars().take(200).collect::<String>()))?;
                check_errno(&value)?;
                // `create` must be given the hashes the server actually stored,
                // so the value returned for each chunk wins over the local one.
                match value.get("md5").and_then(Value::as_str).filter(|md5| !md5.is_empty()) {
                    Some(actual) => {
                        if !actual.eq_ignore_ascii_case(&expected_md5) {
                            tracing::warn!("分片 {index} 的 MD5 與雲端回傳值不同（{expected_md5} / {actual}）");
                        }
                        Ok(actual.to_string())
                    }
                    None => Ok(expected_md5.clone()),
                }
            })();
            match outcome {
                Ok(md5) => { uploaded_md5 = md5; last_error = None; break; }
                Err(error) => {
                    tracing::warn!("分片 {index} 上傳失敗（第 {attempt} 次）：{error:#}");
                    last_error = Some(error);
                    std::thread::sleep(Duration::from_secs(2 * attempt as u64));
                }
            }
        }
        if let Some(error) = last_error { return Err(error); }
        block_md5s.push(uploaded_md5);
    }

    let after = fs::metadata(source)?;
    anyhow::ensure!(after.len() == size, "上傳期間來源檔案大小改變，已取消建立雲端檔案");
    let created_block_list = serde_json::to_string(&block_md5s)?;
    let create = |rtype: &str| -> Result<Value> {
        request_json(
            session, Method::POST, "/api/create",
            // `isdir`/`rtype` are query parameters for /api/create; the file
            // details travel in the form body.
            write_query(&[("isdir", "0"), ("rtype", rtype)]),
            Some(vec![
                ("path".into(), remote_path.clone()), ("size".into(), size_text.clone()),
                ("uploadid".into(), upload_id.clone()), ("block_list".into(), created_block_list.clone()),
                ("local_mtime".into(), mtime_text.clone()), ("target_path".into(), parent.clone()),
            ]),
            Duration::from_secs(60),
        )
    };
    match create(rtype) {
        Ok(created) => {
            let path = created.get("path").and_then(Value::as_str).unwrap_or(&remote_path).to_string();
            tracing::info!("TeraBox 已建立雲端檔案：{path}（{size} bytes）");
        }
        // A create that collides with an entry TeraBox still has (a leftover
        // from an earlier failed attempt, or a listing that lags behind) is
        // retried once in overwrite mode instead of leaving the file missing.
        Err(first) if !replace => {
            tracing::warn!("建立雲端檔案失敗，改用覆寫模式重試：{first:#}");
            create("3")?;
        }
        Err(error) => return Err(error),
    }
    // Do not trust `errno 0` alone, on either path: confirm the file is
    // actually in the target folder before reporting success.
    let found = verify_remote_entry(session, root, relative)?;
    if found.size != size {
        anyhow::bail!("雲端檔案大小不符：預期 {size} bytes，實際 {} bytes", found.size);
    }
    Ok(size)
}


/// Query pairs for a filemanager call, matching the web client:
/// `opera`/`onnest`/`async`/`bdstoken` all in the query string, and the
/// body carries only `filelist` (plus `ondup` for copy/move).
fn filemanager_query(session: &StoredSession, operation: &str, async_value: &str) -> Vec<(String, String)> {
    let mut query = write_query(&[
        ("opera", operation),
        ("onnest", "fail"),
        ("async", async_value),
    ]);
    // filemanager is the one write endpoint that requires bdstoken;
    // without it TeraBox answers a bare HTTP 500 for delete/rename/
    // copy/move while every other operation works. The web client
    // always sends the parameter, even when its value is empty, so
    // send it empty rather than omitting it when the fetch failed.
    query.push(("bdstoken".to_string(), bdstoken(session).unwrap_or_default()));
    query
}

/// A filemanager failure without a bdstoken is almost certainly the
/// token fetch failing (e.g. the login session cannot read the page),
/// so say so instead of leaving the user with a bare HTTP 500.
/// (bdstoken present, jsToken present), read from the cache only — no
/// network fetch. Used to annotate filemanager failures so a stale
/// build or a failed token fetch is visible in the GUI log instead of
/// leaving the user with a bare HTTP 500 and no clue which version ran.
fn tokens_status(session: &StoredSession) -> (bool, bool) {
    let Ok(cookie) = cookie_of(session) else { return (false, false) };
    cached_state(&cookie, |state| (state.bdstoken.is_some(), state.js_token.is_some()))
}

fn filemanager_error(error: anyhow::Error, tokens: (bool, bool)) -> anyhow::Error {
    let (has_bds, has_js) = tokens;
    let mut note = format!(
        "（v{}，bdstoken={}，jsToken={}）",
        env!("CARGO_PKG_VERSION"),
        if has_bds { "有" } else { "無" },
        if has_js { "有" } else { "無" },
    );
    if !has_bds {
        note.push_str("未取得 bdstoken：請重新登入帳號再試；若仍失敗請回報");
    }
    error.context(note)
}

fn filemanager(session: &StoredSession, operation: &str, list: Value) -> Result<()> {
    // The web client keeps `opera`/`onnest`/`async` in the query string
    // and posts a url-encoded body carrying only `filelist` (plus
    // `ondup` for copy/move). `async` in the form body is ignored by
    // the server, so delete silently ran synchronously and a recursive
    // folder delete timed out as a bare HTTP 500. `ondup` is only
    // meaningful for copy/move; sending it with delete/rename made
    // some of those calls silently do nothing. `errno` inside `info`
    // can be a quoted string, so it is read with the string-aware
    // helper — `as_i64` turned `"31066"` into 0.
    let form = {
        let mut form = vec![("filelist".to_string(), serde_json::to_string(&list)?)];
        if operation == "copy" || operation == "move" {
            form.push(("ondup".to_string(), "newcopy".to_string()));
        }
        form
    };
    // Delete tries async=2 first (what the web client sends). If the
    // server answers a bare HTTP 500, fall back to async=1 and then
    // async=0: some regional servers may not accept async=2, and a
    // single-file delete is fast enough to run synchronously. Each
    // attempt refreshes the tokens first, so a stale token is also
    // retried rather than reported.
    let async_values = filemanager_async_values(operation);
    let mut last_error: Option<anyhow::Error> = None;
    for (index, async_value) in async_values.iter().enumerate() {
        if index > 0 {
            refresh_web_state(session, None);
        }
        let query = filemanager_query(session, operation, async_value);
        match request_json(
            session, Method::POST, "/api/filemanager",
            query,
            Some(form.clone()),
            Duration::from_secs(90),
        ) {
            Ok(value) => {
                check_filemanager_info(&value)?;
                return Ok(());
            }
            Err(error) if error.to_string().contains("HTTP 500") && index + 1 < async_values.len() => {
                tracing::warn!("filemanager {operation} async={async_value} 回 HTTP 500，改試 async={}", async_values[index + 1]);
                last_error = Some(error);
            }
            Err(error) => {
                last_error = Some(error);
                break;
            }
        }
    }
    Err(filemanager_error(last_error.unwrap_or_else(|| anyhow::anyhow!("filemanager 未回應")), tokens_status(session)))
}

/// Per-item errors inside a filemanager response (`info` array).
fn check_filemanager_info(value: &Value) -> Result<()> {
    if let Some(items) = value.get("info").and_then(Value::as_array) {
        for item in items {
            if item.get("errno").is_some() {
                let errno = errno_of(item);
                anyhow::ensure!(errno == 0, "{}", errno_message(errno, item.get("path").and_then(Value::as_str).unwrap_or("")));
            }
        }
    }
    Ok(())
}

/// `async` values to try for a filemanager operation, in order. Delete
/// starts async (the web client uses async=2) and falls back to sync;
/// other operations are fast enough to stay synchronous.
fn filemanager_async_values(operation: &str) -> &'static [&'static str] {
    if operation == "delete" { &["2", "1", "0"] } else { &["0"] }
}

pub fn create_directory(session: &StoredSession, root: &str, relative: &str) -> Result<()> {
    let path = resolve_web_path(root, relative)?;
    anyhow::ensure!(path != root_path(root)?, "不可建立根目錄");
    request_json(
        session, Method::POST, "/api/create",
        // `a=commit` is what the web client sends for directory creation.
        write_query(&[("a", "commit")]),
        Some(vec![
            ("path".into(), path), ("isdir".into(), "1".into()), ("block_list".into(), "[]".into()),
        ]),
        Duration::from_secs(60),
    )?;
    verify_remote_entry(session, root, relative)?;
    Ok(())
}

/// The `filelist` for a web filemanager **delete**: plain path strings,
/// `["/a/b.txt"]`, exactly as the web client sends it (`doDelete` maps
/// each entry to `e.path`, and `doManage` passes the string array
/// through). Rename/copy/move take objects (`[{"path": ..., ...}]`),
/// but delete does not — sending objects for delete is the prime
/// suspect for the bare HTTP 500 that survived the async and bdstoken
/// fixes. (The old comment claiming strings returned errno 0 while
/// deleting nothing predates the bdstoken fix, when delete 500'd for
/// lack of a token; it is not evidence against strings.)
fn delete_filelist(path: &str) -> Value {
    json!([path])
}

pub fn delete_path(session: &StoredSession, root: &str, relative: &str) -> Result<()> {
    let path = resolve_web_path(root, relative)?;
    anyhow::ensure!(path != root_path(root)?, "禁止刪除根目錄");
    filemanager(session, "delete", delete_filelist(&path))?;
    verify_remote_gone(session, root, relative)
}

pub fn rename_path(session: &StoredSession, root: &str, relative: &str, new_name: &str) -> Result<()> {
    let path = resolve_web_path(root, relative)?;
    anyhow::ensure!(path != root_path(root)?, "禁止重新命名根目錄");
    validate_name(new_name)?;
    filemanager(session, "rename", json!([{ "path": path, "newname": new_name }]))?;
    let (parent, _) = match relative.rsplit_once('/') {
        Some((parent, name)) => (parent, name),
        None => ("", relative),
    };
    let new_relative = if parent.is_empty() { new_name.to_string() } else { format!("{parent}/{new_name}") };
    verify_remote_entry(session, root, &new_relative)?;
    verify_remote_gone(session, root, relative)
}

pub fn copy_or_move(session: &StoredSession, root: &str, relative: &str, dest_dir: &str, operation: &str) -> Result<()> {
    let source = resolve_web_path(root, relative)?;
    let destination = resolve_web_path(root, dest_dir)?;
    anyhow::ensure!(source != root_path(root)?, "禁止操作根目錄");
    anyhow::ensure!(destination != source && !destination.starts_with(&format!("{source}/")), "不可將資料夾放進自身或其子目錄");
    let name = relative.rsplit('/').next().context("來源路徑缺少檔名")?;
    validate_name(name)?;
    filemanager(session, operation, json!([{ "path": source, "dest": destination, "newname": name }]))?;
    let dest_relative = if dest_dir.is_empty() {
        name.to_string()
    } else {
        format!("{}/{}", dest_dir.trim_end_matches('/'), name)
    };
    verify_remote_entry(session, root, &dest_relative)?;
    if operation == "move" {
        verify_remote_gone(session, root, relative)?;
    }
    Ok(())
}

fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }

/// Confirm an entry really appeared in its parent folder. TeraBox answers
/// `errno 0` for creates that never materialise (and for instant-upload
/// hits that never land in the target folder); without this, success is
/// reported for a file that does not exist.
fn verify_remote_entry(session: &StoredSession, root: &str, relative: &str) -> Result<RemoteEntry> {
    let remote_path = resolve_web_path(root, relative)?;
    let (parent, name) = remote_path.rsplit_once('/').context("路徑格式錯誤")?;
    let parent = if parent.is_empty() { "/" } else { parent };
    let mut last_error: Option<anyhow::Error> = None;
    for delay_ms in [0u64, 300, 700, 1500, 3000] {
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
        match list_path(session, parent) {
            Ok(items) => {
                if let Some((entry, _)) = items.into_iter().find(|(entry, _)| entry.name == name) {
                    return Ok(entry);
                }
                last_error = Some(anyhow::anyhow!("TeraBox 回報成功，但雲端沒有出現「{remote_path}」"));
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("雲端沒有出現「{remote_path}」")))
}

fn verify_remote_gone(session: &StoredSession, root: &str, relative: &str) -> Result<()> {
    let remote_path = resolve_web_path(root, relative)?;
    let (parent, name) = remote_path.rsplit_once('/').context("路徑格式錯誤")?;
    let parent = if parent.is_empty() { "/" } else { parent };
    // Same longer window as the provider path: a folder delete is
    // recursive server-side and can take well over 2 seconds to show
    // up in listings; the old ~2.5s window turned slow-but-real
    // deletes into reported failures.
    for delay_ms in [0u64, 300, 700, 1500, 3000, 5000, 8000] {
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
        match list_path(session, parent) {
            Ok(items) => {
                if items.iter().all(|(entry, _)| entry.name != name) {
                    return Ok(());
                }
            }
            // The parent itself is gone (e.g. its own delete landed
            // first): the item is gone with it, so the delete succeeded.
            Err(error) if is_not_found_message(&format!("{error:#}")) => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    anyhow::bail!("TeraBox 回報刪除成功，但約 18 秒後雲端仍有「{remote_path}」；刪除可能還在進行，或真的未生效，請重新整理確認後再試一次")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_is_one_empty_chunk() {
        // The empty-file MD5 is the hash of zero bytes, and it must be the
        // single block sent to precreate — never an empty block list.
        assert_eq!(crate::provider::EMPTY_FILE_MD5, format!("{:x}", md5::compute(b"")));
        assert_eq!(crate::provider::EMPTY_FILE_MD5, "d41d8cd98f00b204e9800998ecf8427e");
    }

    #[test]
    fn bdstoken_is_read_from_the_logged_in_page() {
        // Real page shape: __INITIAL_STATE__ / templateData JSON.
        let html = r#"window.__INITIAL_STATE__={"bdstoken":"page-token-abcdef1234567890","pcftoken":"fef79655427034ef1911ffc5f76b8d08"}"#;
        assert_eq!(extract_bdstoken_from_html(html).as_deref(), Some("page-token-abcdef1234567890"));
        // Logged-out page: empty bdstoken followed by a long pcftoken must
        // NOT be mistaken for the token.
        let logged_out = r#"window.__INITIAL_STATE__={"bdstoken":"","pcftoken":"fef79655427034ef1911ffc5f76b8d08"};var templateData = {"bdstoken":""}"#;
        assert_eq!(extract_bdstoken_from_html(logged_out), None);
        assert_eq!(extract_bdstoken_from_html("no token here"), None);
    }

    #[test]
    fn not_found_errors_are_recognised() {
        // A lookup of a deleted path must be FILE_NOT_FOUND, not a
        // recorded failure: Explorer looks deleted paths up constantly
        // while refreshing, and "TeraBox 錯誤 -9" used to fill the GUI's
        // "最近一次操作失敗" and fail the lookup as a generic error.
        assert!(is_not_found_message("TeraBox 錯誤 -9：檔案或資料夾不存在"));
        assert!(is_not_found_message("TeraBox 錯誤 31066：檔案或資料夾不存在"));
        assert!(is_not_found_message("雲端項目不存在：discord"));
        assert!(!is_not_found_message("TeraBox HTTP 500 Internal Server Error（/api/filemanager）："));
        assert!(!is_not_found_message("TeraBox 錯誤 -6：Cookie 已失效"));
    }

    #[test]
    fn filemanager_query_always_carries_bdstoken_even_when_empty() {
        // The web client always sends the parameter, even with an empty
        // value; omitting it was one of the differences from the browser.
        let session = StoredSession::from_cookie("ndus=test".to_string(), "www.terabox.com");
        let query = filemanager_query(&session, "delete", "2");
        assert!(query.iter().any(|(k, _)| k == "bdstoken"));
    }

    #[test]
    fn filemanager_query_puts_async_in_the_query_not_the_form() {
        // The server ignores `async` in the form body, so a delete whose
        // async=2 only lived in the body ran synchronously and timed out
        // as a bare HTTP 500. The query must carry it.
        let session = StoredSession::from_cookie("ndus=test".to_string(), "www.terabox.com");
        let query = filemanager_query(&session, "delete", "2");
        let get = |k: &str| query.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str());
        assert_eq!(get("opera"), Some("delete"));
        assert_eq!(get("onnest"), Some("fail"));
        assert_eq!(get("async"), Some("2"));
        let rename = filemanager_query(&session, "rename", "0");
        assert_eq!(rename.iter().find(|(k, _)| k == "async").map(|(_, v)| v.as_str()), Some("0"));
        assert_eq!(filemanager_async_values("delete"), &["2", "1", "0"]);
        assert_eq!(filemanager_async_values("rename"), &["0"]);
        // dp-logid looks like the browser's: digits only,
        // <6-digit session><10-digit uk><4-digit counter>.
        let logid = dp_logid();
        assert_eq!(logid.len(), 20);
        assert!(logid.chars().all(|c| c.is_ascii_digit()));
        // The counter increments, so two calls in a row differ.
        assert_ne!(logid, dp_logid());
    }

    #[test]
    fn delete_is_async_but_other_filemanager_ops_stay_sync() {
        // Regression test for "delete returns HTTP 500": a synchronous
        // folder delete times out server-side, so delete must start async.
        assert_eq!(filemanager_async_values("delete"), &["2", "1", "0"]);
        assert_eq!(filemanager_async_values("rename"), &["0"]);
        assert_eq!(filemanager_async_values("copy"), &["0"]);
        assert_eq!(filemanager_async_values("move"), &["0"]);
    }

    #[test]
    fn filemanager_delete_payload_is_plain_path_strings() {
        // Regression test for "delete returns HTTP 500": the web client
        // sends filelist as plain strings (["/a/b.txt"]), not objects.
        // Objects are only for rename/copy/move. A string errno like
        // "31066" must still not be read as 0.
        let payload = delete_filelist("/a/b.txt");
        assert!(payload[0].is_string());
        assert_eq!(payload[0].as_str(), Some("/a/b.txt"));
        assert_eq!(errno_of(&json!({"errno": "31066"})), 31066);
        assert_eq!(errno_of(&json!({"errno": 0})), 0);
    }

    #[test]
    fn cookie_accepts_bare_value_and_header_form() {
        assert_eq!(normalize_cookie("abc123").unwrap(), "ndus=abc123");
        assert_eq!(normalize_cookie("Cookie: ndus=abc; lang=en").unwrap(), "ndus=abc; lang=en");
        assert!(normalize_cookie("lang=en").is_err());
        assert!(normalize_cookie("ndus=a\r\nX-Evil: 1").is_err());
        assert!(normalize_cookie("  ").is_err());
    }

    #[test]
    fn cookie_only_goes_to_terabox_hosts() {
        assert!(checked_host("www.terabox.com").is_ok());
        assert!(checked_host("d.1024terabox.com").is_ok());
        assert!(checked_host("evil-terabox.com").is_err());
        assert!(checked_host("terabox.com.evil.com").is_err());
        assert!(is_terabox_host("data.terabox.com"));
        assert!(!is_terabox_host("example.com"));
    }

    #[test]
    fn web_paths_are_confined_to_root() {
        assert_eq!(resolve_web_path("", "").unwrap(), "/");
        assert_eq!(resolve_web_path("/", "a/b.txt").unwrap(), "/a/b.txt");
        assert_eq!(resolve_web_path("/TeraBoxDrive", "docs/中文.txt").unwrap(), "/TeraBoxDrive/docs/中文.txt");
        assert!(resolve_web_path("/", "../x").is_err());
        assert!(resolve_web_path("/a/../b", "x").is_err());
    }

    #[test]
    fn list_item_accepts_string_or_number_fields() {
        let entry = parse_entry(&json!({"server_filename":"a.txt","fs_id":"123","isdir":"0","size":"42","server_mtime":1700000000,"md5":"abc"})).unwrap();
        assert_eq!((entry.fs_id, entry.is_dir, entry.size), (Some(123), false, 42));
        let dir = parse_entry(&json!({"path":"/x/folder","isdir":1,"fs_id":9})).unwrap();
        assert!(dir.is_dir);
        assert_eq!(dir.name, "folder");
    }

    #[test]
    fn quota_accepts_flat_wrapped_and_free_only_responses() {
        assert_eq!(parse_quota(&json!({"total": 1000, "used": 250})).unwrap(), (1000, 250));
        assert_eq!(parse_quota(&json!({"data": {"total": "2000", "used": "500"}})).unwrap(), (2000, 500));
        assert_eq!(parse_quota(&json!({ "free": 750, "used": 250 })).unwrap(), (1000, 250));
        // Only `free` is reported: the used size is derived from it.
        assert_eq!(parse_quota(&json!({ "total": 1000, "free": 750 })).unwrap(), (1000, 250));
        assert!(parse_quota(&json!({"errno": 0})).is_err());
    }

    #[test]
    fn rc4_and_base64_match_known_vectors() {
        // RFC 6229-style classic vector: RC4("Key","Plaintext") = BBF316E8D940AF0AD3
        let key = "Key";
        let data = "Plaintext";
        let encoded = rc4_sign(key, data);
        let expected = base64_encode(&[0xBB, 0xF3, 0x16, 0xE8, 0xD9, 0x40, 0xAF, 0x0A, 0xD3]);
        assert_eq!(encoded, expected);
        assert_eq!(base64_encode(b"Man"), "TWFu");
        assert_eq!(base64_encode(b"Ma"), "TWE=");
        assert_eq!(base64_encode(b"M"), "TQ==");
    }

    #[test]
    fn js_token_is_read_from_the_logged_in_page() {
        let token = "C88A6D0FC91310EC3CDE0683D6C48BD2AFF21104D5056C5C6ABF3F9F4A6DF248";
        let encoded = format!(
            "<script>try {{eval(decodeURIComponent(`function%20fn%28a%29%7Bwindow.jsToken%20%3D%20a%7D%3Bfn%28%22{token}%22%29`)) }} catch(ex) {{}}</script>"
        );
        assert_eq!(extract_js_token(&encoded).as_deref(), Some(token));
        let plain = format!(r#"<script>window.jsToken = a}};fn("{token}")</script>"#);
        assert_eq!(extract_js_token(&plain).as_deref(), Some(token));
        assert_eq!(extract_js_token("<script>jsToken unavailable</script>"), None);
    }

    #[test]
    fn stale_token_errnos_are_recognised() {
        for errno in [4000020, 4000023, 400141, 400810, 450016] {
            assert!(is_stale_token(errno), "{errno}");
        }
        for errno in [0, -6, -8, -9, 31034] {
            assert!(!is_stale_token(errno), "{errno}");
        }
    }

    #[test]
    fn expired_login_gives_clear_message() {
        let error = check_errno(&json!({"errno": -6})).unwrap_err().to_string();
        assert!(error.contains("Cookie 已失效"));
        assert!(check_errno(&json!({"errno": 0})).is_ok());
    }
}
