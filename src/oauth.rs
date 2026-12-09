use anyhow::{Context, Result};
use base64::Engine as _;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use std::{fs, path::Path, sync::atomic::{AtomicBool, Ordering}, thread, time::{Duration, SystemTime, UNIX_EPOCH}};

const TERABOX_HOST: &str = "https://www.terabox.com";

#[derive(Clone)]
pub struct OAuthConfig {
    pub client_id: String,
    pub client_secret: String,
    pub private_secret: String,
}

impl OAuthConfig {
    pub fn from_env() -> Result<Self> {
        let get = |key: &str| -> Result<String> {
            crate::settings::var(key)
                .with_context(|| format!("缺少 {key}（請設定環境變數，或在圖形介面的「全域設定」填寫）"))
        };
        Ok(Self {
            client_id: get("TERABOX_CLIENT_ID")?,
            client_secret: get("TERABOX_CLIENT_SECRET")?,
            private_secret: get("TERABOX_PRIVATE_SECRET")?,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredSession {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: u64,
    pub obtained_at: u64,
    pub api_domain: String,
    #[serde(default)]
    pub upload_domain: Option<String>,
    pub user_id: Option<String>,
    /// Set for web-cookie logins (unofficial web API). Official OAuth sessions leave it empty.
    #[serde(default)]
    pub cookie: Option<String>,
}

impl StoredSession {
    /// A session that authenticates with a TeraBox web login cookie. It never
    /// expires on its own; TeraBox invalidates it server-side (then log in again).
    pub fn from_cookie(cookie: String, host: &str) -> Self {
        Self {
            access_token: String::new(),
            refresh_token: String::new(),
            expires_in: 10 * 365 * 24 * 3600,
            obtained_at: now_unix().unwrap_or(0),
            api_domain: host.to_string(),
            upload_domain: None,
            user_id: None,
            cookie: Some(cookie),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ApiEnvelope<T> {
    errno: i64,
    #[serde(default)]
    show_msg: Option<String>,
    data: Option<T>,
}

#[derive(Debug, Deserialize)]
struct DeviceCodeData {
    device_code: String,
    qrcode_url: String,
    expires_in: u64,
    interval: u64,
}

#[derive(Debug, Deserialize)]
struct TokenData {
    access_token: String,
    refresh_token: String,
    expires_in: u64,
}

#[derive(Debug, Deserialize)]
struct TokenInfoData {
    api_domain: String,
    #[serde(default)]
    upload_domain: Option<String>,
    #[serde(default)]
    user_id: Option<serde_json::Value>,
    #[serde(default)]
    expires_in: Option<u64>,
}

fn normalize_domain(value: &str) -> Result<String> {
    let value = value.trim();
    anyhow::ensure!(!value.is_empty() && value.len() <= 512, "TeraBox 回傳無效網域");
    let candidate = if value.starts_with("https://") {
        value.to_string()
    } else {
        format!("https://{value}")
    };
    let url = reqwest::Url::parse(&candidate).context("TeraBox 回傳的網域格式錯誤")?;
    anyhow::ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none()
            && url.port().is_none(),
        "TeraBox 回傳的網域必須是純 HTTPS 主機名稱"
    );
    let host = url.host_str().context("TeraBox 回傳的網域缺少主機名稱")?;
    anyhow::ensure!(host.len() <= 253 && host.contains('.'), "TeraBox 回傳無效網域");
    Ok(host.to_ascii_lowercase())
}

fn token_info(client: &Client, access_token: &str) -> Result<TokenInfoData> {
    unpack(client.post(format!("{TERABOX_HOST}/oauth/tokeninfo"))
        .form(&[("access_token", access_token)])
        .send()?)
}

/// Refreshes an access token only when it is close to expiry. TeraBox refresh
/// tokens are single-use, so callers must persist the returned session promptly.
pub fn refresh_if_needed(config: &OAuthConfig, session: &mut StoredSession) -> Result<bool> {
    if session.cookie.is_some() {
        return Ok(false);
    }
    let now = now_unix()?;
    let expires_at = session.obtained_at.saturating_add(session.expires_in);
    if expires_at > now.saturating_add(300) {
        return Ok(false);
    }
    anyhow::ensure!(!session.refresh_token.trim().is_empty(), "缺少 refresh_token，請重新授權");

    let client = Client::builder()
        .https_only(true)
        .user_agent("TeraBox-Drive-Agent/0.6.1")
        .timeout(Duration::from_secs(30))
        .build()?;
    let (timestamp, sign) = signed_params(config)?;
    let token: TokenData = unpack(client.post(format!("{TERABOX_HOST}/oauth/refreshtoken"))
        .form(&[
            ("client_id", config.client_id.as_str()),
            ("client_secret", config.client_secret.as_str()),
            ("refresh_token", session.refresh_token.as_str()),
            ("timestamp", timestamp.as_str()),
            ("sign", sign.as_str()),
        ])
        .send()?)?;

    // Rotate the one-time refresh token in memory first. The caller must save this
    // session immediately before making any additional network request.
    session.access_token = token.access_token;
    session.refresh_token = token.refresh_token;
    session.expires_in = token.expires_in;
    session.obtained_at = now_unix()?;
    Ok(true)
}

/// Refreshes cached account-specific API/upload domains after the rotated tokens
/// have been persisted. Keeping this separate prevents losing a one-use refresh
/// token if token-info lookup temporarily fails.
pub fn update_token_info(session: &mut StoredSession) -> Result<()> {
    let client = Client::builder()
        .https_only(true)
        .user_agent("TeraBox-Drive-Agent/0.6.1")
        .timeout(Duration::from_secs(30))
        .build()?;
    let info = token_info(&client, &session.access_token)?;
    session.api_domain = normalize_domain(&info.api_domain)?;
    session.upload_domain = info.upload_domain.as_deref().map(normalize_domain).transpose()?;
    session.expires_in = info.expires_in.unwrap_or(session.expires_in);
    session.user_id = info.user_id.map(json_value_to_text).or_else(|| session.user_id.clone());
    Ok(())
}

fn json_value_to_text(value: serde_json::Value) -> String {
    value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string())
}

fn now_unix() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn signed_params(config: &OAuthConfig) -> Result<(String, String)> {
    let timestamp = now_unix()?.to_string();
    let raw = format!("{}_{}_{}_{}", config.client_id, timestamp, config.client_secret, config.private_secret);
    let sign = format!("{:x}", md5::compute(raw.as_bytes()));
    Ok((timestamp, sign))
}

fn unpack<T: for<'de> Deserialize<'de>>(response: reqwest::blocking::Response) -> Result<T> {
    let status = response.status();
    let body = response.text().context("讀取 TeraBox 回應失敗")?;
    anyhow::ensure!(status.is_success(), "TeraBox HTTP {status}: {}", body.chars().take(500).collect::<String>());
    let envelope: ApiEnvelope<T> = serde_json::from_str(&body).context("TeraBox 回應不是預期 JSON")?;
    anyhow::ensure!(envelope.errno == 0, "TeraBox API 錯誤 {}：{}", envelope.errno, envelope.show_msg.unwrap_or_default());
    envelope.data.context("TeraBox 回應缺少 data")
}

/// Runs the documented device-code flow (CLI): prints progress to the console.
pub fn authorize_device(config: &OAuthConfig, qr_output: &Path) -> Result<StoredSession> {
    let never_cancel = AtomicBool::new(false);
    authorize_device_with(config, qr_output, &never_cancel, &|message| println!("{message}"))
}

/// Same flow with a cancel flag and a progress callback, so a GUI can show the
/// QR image (the callback receives the QR path in `qr_output` once written) and
/// let the user abort. The short-lived device code is exchanged only while its
/// server-provided lifetime remains.
pub fn authorize_device_with(
    config: &OAuthConfig,
    qr_output: &Path,
    cancel: &AtomicBool,
    notify: &dyn Fn(&str),
) -> Result<StoredSession> {
    let client = Client::builder()
        .https_only(true)
        .user_agent("TeraBox-Drive-Agent/0.7.0")
        .timeout(Duration::from_secs(30))
        .build()?;

    let device: DeviceCodeData = unpack(client
        .get(format!("{TERABOX_HOST}/oauth/devicecode"))
        .query(&[("client_id", &config.client_id)])
        .send()?)?;

    let data_url = device.qrcode_url.strip_prefix("data:image/png;base64,")
        .context("TeraBox 回傳的 QR code 不是 PNG data URL")?;
    let png = base64::engine::general_purpose::STANDARD.decode(data_url)
        .context("解碼 TeraBox QR code 失敗")?;
    if let Some(parent) = qr_output.parent() { fs::create_dir_all(parent)?; }
    fs::write(qr_output, png).context("儲存 QR code 圖片失敗")?;

    notify(&format!("請使用 TeraBox App 掃描 QR Code：{}", qr_output.display()));
    notify(&format!("授權有效期限約 {} 秒，程式會依官方間隔輪詢。", device.expires_in));

    let interval = Duration::from_secs(device.interval.max(1));
    let deadline = now_unix()?.saturating_add(device.expires_in);
    let token: TokenData = loop {
        if cancel.load(Ordering::SeqCst) {
            anyhow::bail!("已取消登入");
        }
        if now_unix()? >= deadline {
            anyhow::bail!("裝置授權碼已過期，請重新執行 auth");
        }
        // Sleep in short slices so cancel stays responsive.
        let mut waited = Duration::ZERO;
        while waited < interval && !cancel.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(250));
            waited += Duration::from_millis(250);
        }
        if cancel.load(Ordering::SeqCst) {
            anyhow::bail!("已取消登入");
        }
        let (timestamp, sign) = signed_params(config)?;
        let response = client.post(format!("{TERABOX_HOST}/oauth/gettoken"))
            .form(&[
                ("client_id", config.client_id.as_str()),
                ("client_secret", config.client_secret.as_str()),
                ("grant_type", "device_code"),
                ("code", device.device_code.as_str()),
                ("timestamp", timestamp.as_str()),
                ("sign", sign.as_str()),
            ])
            .send()?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            anyhow::bail!("TeraBox token endpoint HTTP {status}: {}", body.chars().take(300).collect::<String>());
        }
        match unpack::<TokenData>(response) {
            Ok(token) => break token,
            Err(error) if error.to_string().contains("400001") => {
                notify("尚未完成授權，繼續等待…");
            }
            Err(error) => return Err(error),
        }
    };

    let info = token_info(&client, &token.access_token)?;
    let api_domain = normalize_domain(&info.api_domain)?;

    Ok(StoredSession {
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        expires_in: info.expires_in.unwrap_or(token.expires_in),
        obtained_at: now_unix()?,
        api_domain,
        upload_domain: info.upload_domain.as_deref().map(normalize_domain).transpose()?,
        user_id: info.user_id.map(json_value_to_text),
        cookie: None,
    })
}

#[cfg(test)]
mod tests {
    use super::{json_value_to_text, normalize_domain};

    #[test]
    fn token_info_user_id_string_is_not_json_quoted() {
        assert_eq!(json_value_to_text(serde_json::json!("user-123")), "user-123");
        assert_eq!(json_value_to_text(serde_json::json!(123)), "123");
    }

    #[test]
    fn token_info_domain_must_be_plain_https_host() {
        assert_eq!(normalize_domain("api.terabox.com").unwrap(), "api.terabox.com");
        assert!(normalize_domain("https://api.terabox.com/path").is_err());
        assert!(normalize_domain("http://api.terabox.com").is_err());
        assert!(normalize_domain("https://user@api.terabox.com").is_err());
    }
}
