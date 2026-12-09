//! Embedded-browser login. Runs in its own short-lived process
//! (`terabox-drive-manager.exe --login <result.json> <profile-dir>`) because the
//! web view needs its own event loop. The user logs in on the real TeraBox site
//! (captcha, Google/Apple login and 2FA all work); once the login cookie
//! appears, the full cookie set is written to the result file.

use anyhow::{Context, Result};
use std::{path::PathBuf, time::{Duration, Instant}};
use tao::{
    dpi::LogicalSize,
    event::{Event, StartCause, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::WindowBuilder,
};
use wry::{WebContext, WebViewBuilder};

const LOGIN_URL: &str = "https://www.terabox.com/login";

pub fn run(result_file: PathBuf, profile_dir: PathBuf) -> Result<()> {
    std::fs::create_dir_all(&profile_dir).context("建立登入資料資料夾失敗")?;
    let event_loop = EventLoopBuilder::new().build();
    let window = WindowBuilder::new()
        .with_title("登入 TeraBox（登入成功後視窗會自動關閉）")
        .with_inner_size(LogicalSize::new(520.0, 780.0))
        .build(&event_loop)
        .context("建立登入視窗失敗")?;
    // A per-account profile keeps accounts from sharing one browser session.
    let mut context = WebContext::new(Some(profile_dir));
    let webview = WebViewBuilder::new_with_web_context(&mut context)
        .with_url(LOGIN_URL)
        .build(&window)
        .context("無法啟動內建瀏覽器。請確認已安裝 Microsoft Edge WebView2 Runtime")?;

    let poll = Duration::from_millis(1000);
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::WaitUntil(Instant::now() + poll);
        match event {
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) | Event::NewEvents(StartCause::Poll) => {
                let Ok(url) = webview.url() else { return };
                let Ok(parsed) = url::Url::parse(&url) else { return };
                // Still on the login form: TeraBox may already have handed out an
                // `ndus` cookie there, and that one is not a usable session yet.
                if parsed.path().contains("login") || parsed.path().contains("signin") {
                    return;
                }
                let Some(host) = parsed.host_str().map(str::to_string) else { return };
                // TeraBox redirects to a regional domain after login; the API only
                // accepts its own hosts, so ignore anything else.
                if !is_terabox_host(&host) {
                    return;
                }
                let Ok(cookies) = webview.cookies_for_url(&url) else { return };
                if !cookies.iter().any(|c| c.name() == "ndus" && !c.value().is_empty()) {
                    return;
                }
                let header = cookies.iter().map(|c| format!("{}={}", c.name(), c.value())).collect::<Vec<_>>().join("; ");
                let body = serde_json::json!({ "host": host, "cookie": header });
                if std::fs::write(&result_file, body.to_string()).is_ok() {
                    *control_flow = ControlFlow::Exit;
                }
            }
            _ => {}
        }
    });
}

/// Mirrors the host allow-list in `webapi`: login cookies may only be sent to
/// TeraBox's own domains.
fn is_terabox_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    ["terabox.com", "1024terabox.com", "1024tera.com", "terabox.app", "teraboxapp.com"]
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}
