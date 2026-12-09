//! TeraBox Drive Manager: GUI + system-tray background mode.
//!
//!   terabox-drive-manager.exe               open the window
//!   terabox-drive-manager.exe --background  start hidden in the tray and
//!                                           auto-mount every logged-in account
#![cfg_attr(windows, windows_subsystem = "windows")]

// The WebView2 login window only builds on Windows; the rest of the GUI stays
// portable so the layout and logic can be checked anywhere.
#[cfg(windows)]
#[path = "manager/login_window.rs"]
mod login_window;

use eframe::egui::{self, Color32, RichText};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use terabox_drive_agent::{
    accounts::AccountManager,
    manager::{MountManager, MountStatus},
    oauth,
    settings::Settings,
    startup,
};
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
};
use uuid::Uuid;

const ACCENT: Color32 = Color32::from_rgb(99, 102, 241);
const GREY: Color32 = Color32::from_rgb(148, 163, 184);
const TEXT: Color32 = Color32::from_rgb(230, 237, 243);
const DARK_TEXT: Color32 = Color32::from_rgb(255, 255, 255);
const RED: Color32 = Color32::from_rgb(248, 113, 113);
const AMBER: Color32 = Color32::from_rgb(251, 191, 36);
const BG: Color32 = Color32::from_rgb(11, 17, 32);
const CARD_BG: Color32 = Color32::from_rgb(19, 27, 46);
const SURFACE: Color32 = Color32::from_rgb(27, 39, 64);
const CHIP_BG: Color32 = Color32::from_rgb(30, 42, 68);
const CARD_STROKE: Color32 = Color32::from_rgb(42, 58, 87);
const SELECTED_BG: Color32 = Color32::from_rgb(99, 102, 241);

/// Cached cloud usage shown on each account card.
#[derive(Clone, Debug)]
enum QuotaState {
    Loading,
    Ready { total: u64, used: u64 },
    Failed(String),
}

type QuotaMap = Arc<Mutex<HashMap<Uuid, QuotaState>>>;

/// Queries every logged-in account's quota on a worker thread so the UI never
/// blocks on a network call.
fn spawn_quota_refresh(ctx: egui::Context, mounts: MountManager, quotas: QuotaMap) {
    let ids: Vec<Uuid> = {
        let manager = mounts.accounts().lock().unwrap_or_else(|e| e.into_inner());
        manager.accounts().iter()
            .filter(|account| account.encrypted_session.is_some())
            .map(|account| account.id)
            .collect()
    };
    if ids.is_empty() {
        return;
    }
    {
        let mut map = quotas.lock().unwrap_or_else(|e| e.into_inner());
        for id in &ids {
            map.insert(*id, QuotaState::Loading);
        }
    }
    ctx.request_repaint();
    std::thread::spawn(move || {
        for id in ids {
            let result = (|| -> anyhow::Result<(u64, u64)> {
                // Take the session out and release the account lock before the
                // network call: holding it kept the UI (which locks the same
                // mutex every frame) frozen for the whole request.
                let session = {
                    let mut manager = mounts.accounts().lock()
                        .map_err(|_| anyhow::anyhow!("帳號設定鎖已中毒"))?;
                    terabox_drive_agent::session::session_for_account(&mut manager, id)?
                };
                terabox_drive_agent::provider::query_quota(&session)
            })();
            let state = match result {
                Ok((total, used)) => QuotaState::Ready { total, used },
                Err(error) => QuotaState::Failed(format!("{error:#}")),
            };
            quotas.lock().unwrap_or_else(|e| e.into_inner()).insert(id, state);
            ctx.request_repaint();
        }
    });
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--login") && args.len() >= 4 {
        // Helper mode: show the TeraBox login page, write the cookies, exit.
        let result_file = PathBuf::from(&args[2]);
        #[cfg(windows)]
        let result = login_window::run(result_file.clone(), PathBuf::from(&args[3]));
        #[cfg(not(windows))]
        let result: anyhow::Result<()> = Err(anyhow::anyhow!("內建瀏覽器登入只支援 Windows"));
        if let Err(error) = result {
            let _ = std::fs::write(&result_file, serde_json::json!({ "error": format!("{error:#}") }).to_string());
        }
        return Ok(());
    }
    let background = args.iter().any(|a| a == "--background");

    if !startup::acquire_single_instance() {
        // Another copy is already running (probably hidden in the tray):
        // ask it to show its window instead of silently exiting.
        startup::signal_existing_instance();
        return Ok(());
    }
    let signals = Arc::new(TraySignals::default());
    init_logging();

    let settings = Settings::load().unwrap_or_default();
    settings.apply_stored();

    let accounts = match AccountManager::load_default() {
        Ok(manager) => Arc::new(Mutex::new(manager)),
        Err(error) => {
            tracing::error!("讀取帳號設定失敗：{error:#}");
            eprintln!("讀取帳號設定失敗：{error:#}");
            return Ok(());
        }
    };
    let mounts = MountManager::new(Arc::clone(&accounts));

    // Auto-mount runs on worker threads, independent of the window.
    if settings.auto_mount_on_start {
        for (label, result) in mounts.mount_all_enabled() {
            if let Err(error) = result {
                tracing::warn!("自動掛載 {label} 失敗：{error:#}");
            }
        }
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("TeraBox Drive Manager")
        .with_inner_size([1120.0, 780.0])
        .with_min_inner_size([880.0, 620.0])
        .with_icon(Arc::new(app_icon_data()))
        .with_visible(!background);
    if background {
        viewport = viewport.with_taskbar(false);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };

    let quotas: QuotaMap = Arc::new(Mutex::new(HashMap::new()));
    let mounts_for_app = mounts.clone();
    let quotas_for_app = Arc::clone(&quotas);
    let result = eframe::run_native(
        "TeraBox Drive Manager",
        options,
        Box::new(move |cc| {
            egui_extras::install_image_loaders(&cc.egui_ctx);
            setup_fonts(&cc.egui_ctx);
            setup_style(&cc.egui_ctx);
            let tray = build_tray(&cc.egui_ctx, mounts_for_app.clone(), Arc::clone(&signals));
            // A second launch writes a signal file; watch for it and
            // show the window. (Polling a tiny file is cheaper than a
            // second event loop, and it works even while hidden.)
            let signals_for_watcher = Arc::clone(&signals);
            let ctx_for_watcher = cc.egui_ctx.clone();
            std::thread::spawn(move || loop {
                std::thread::sleep(Duration::from_millis(400));
                let Some(path) = startup::show_signal_path() else { return };
                if path.exists() {
                    let _ = std::fs::remove_file(&path);
                    reveal_window_native(&signals_for_watcher, &ctx_for_watcher);
                }
            });
            Ok(Box::new(App::new(mounts_for_app, settings, tray, quotas_for_app, signals)))
        }),
    );
    mounts.unmount_all();
    result
}

// ---------------------------------------------------------------- logging

fn init_logging() {
    let Some(dirs) = directories::ProjectDirs::from("tw", "EricHu", "TeraBoxDrive") else { return };
    let dir = dirs.data_dir().to_path_buf();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("manager.log");
    // Start a fresh log when the old one gets big.
    if std::fs::metadata(&path).map(|m| m.len() > 2_000_000).unwrap_or(false) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("info")
            .with_ansi(false)
            .with_writer(Mutex::new(file))
            .try_init();
    }
}

// ---------------------------------------------------------- icon + styling

fn icon_rgba() -> (Vec<u8>, u32, u32) {
    const N: u32 = 64;
    let mut px = vec![0u8; (N * N * 4) as usize];
    let circles = [(22.0f32, 38.0f32, 11.0f32), (34.0, 30.0, 14.0), (45.0, 38.0, 10.0)];
    for y in 0..N {
        for x in 0..N {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            // Rounded-square background.
            let (dx, dy) = ((fx - 32.0).abs() - 24.0, (fy - 32.0).abs() - 24.0);
            let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt() - 8.0;
            if outside > 0.0 { continue; }
            let mut color = [99u8, 102, 241, 255];
            let in_cloud = circles.iter().any(|(cx, cy, r)| (fx - cx).hypot(fy - cy) <= *r)
                || (fx > 22.0 && fx < 45.0 && fy > 36.0 && fy < 48.0);
            if in_cloud { color = [255, 255, 255, 255]; }
            let i = ((y * N + x) * 4) as usize;
            px[i..i + 4].copy_from_slice(&color);
        }
    }
    (px, N, N)
}

fn app_icon_data() -> egui::IconData {
    let (rgba, width, height) = icon_rgba();
    egui::IconData { rgba, width, height }
}

fn setup_fonts(ctx: &egui::Context) {
    // egui's built-in fonts have no CJK glyphs; borrow one from Windows.
    let candidates = [
        r"C:\Windows\Fonts\msjh.ttc",   // Microsoft JhengHei (Traditional Chinese)
        r"C:\Windows\Fonts\msjhl.ttc",
        r"C:\Windows\Fonts\mingliu.ttc",
        r"C:\Windows\Fonts\msyh.ttc",   // Microsoft YaHei
        r"C:\Windows\Fonts\simsun.ttc",
    ];
    let Some(bytes) = candidates.iter().find_map(|p| std::fs::read(p).ok()) else { return };
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert("cjk".to_owned(), Arc::new(egui::FontData::from_owned(bytes)));
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts.families.entry(family).or_default().insert(0, "cjk".to_owned());
    }
    ctx.set_fonts(fonts);
}

fn setup_style(ctx: &egui::Context) {
    // Modern dark theme: deep navy background, slate cards, indigo accent.
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = Color32::from_rgb(13, 19, 34);
    visuals.extreme_bg_color = CARD_BG;
    visuals.faint_bg_color = SURFACE;
    visuals.override_text_color = Some(TEXT);
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, CARD_STROKE);
    visuals.widgets.inactive.weak_bg_fill = CHIP_BG;
    visuals.widgets.inactive.bg_fill = SURFACE;
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(38, 50, 66);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(38, 50, 66);
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);
    visuals.widgets.active.weak_bg_fill = ACCENT.gamma_multiply(0.25);
    visuals.widgets.active.bg_fill = ACCENT.gamma_multiply(0.25);
    visuals.selection.bg_fill = ACCENT;
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, ACCENT);
    ctx.set_visuals(visuals);
    ctx.style_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(14.0, 8.0);
    });
}

/// One of the header's statistic tiles: big number, small caption.
fn stat_tile(ui: &mut egui::Ui, value: &str, label: &str, color: Color32) {
    egui::Frame::new()
        .fill(CARD_BG)
        .stroke(egui::Stroke::new(1.0_f32, CARD_STROKE))
        .corner_radius(12)
        .inner_margin(egui::Margin::symmetric(14, 8))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new(value).size(18.0).strong().color(color));
                ui.label(RichText::new(label).small().color(GREY));
            });
        });
}

/// Modern capacity bar: rounded track, accent fill, percentage on top,
/// used / remaining / total underneath. Red past 90%, amber past 75%.
fn quota_bar(ui: &mut egui::Ui, used: u64, total: u64) {
    let ratio = (used as f32 / total as f32).clamp(0.0, 1.0);
    let percent = (ratio * 100.0).round() as u32;
    let color = if ratio >= 0.9 { RED } else if ratio >= 0.75 { AMBER } else { ACCENT };
    ui.horizontal(|ui| {
        ui.label(RichText::new("雲端容量").small().strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(format!("已用 {percent}%")).small().strong().color(color));
        });
    });
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 10.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 5.0, SURFACE);
    if ratio > 0.0 {
        let mut fill = rect;
        fill.max.x = rect.min.x + rect.width() * ratio;
        ui.painter().rect_filled(fill, 5.0, color);
    }
    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("已用 {}", format_bytes(used))).small().color(GREY));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(format!("剩餘 {} · 共 {}", format_bytes(total.saturating_sub(used)), format_bytes(total))).small().color(GREY));
        });
    });
}

// ------------------------------------------------------------------- tray

struct Tray {
    _icon: tray_icon::TrayIcon,
}

/// Flags shared between the tray-icon handlers (which run on the tray
/// crate's thread) and the UI thread. The old code only sent viewport
/// commands from the tray thread; if that one shot got lost while the
/// window was hidden, the icon was dead until restart. The flag makes
/// the next `update()` retry the reveal, and the quit flag lets the
/// window actually close instead of hiding again.
#[derive(Default)]
struct TraySignals {
    /// The tray icon, a tray-menu item, or a second copy asked for the window.
    reveal: AtomicBool,
    /// The tray menu asked to quit for real (not hide to the tray).
    quit: AtomicBool,
    /// Set once `update()` has let a quit close through, so the
    /// safety-net thread below knows not to force-exit.
    quit_done: AtomicBool,
    /// The main window's native handle (HWND as `isize`, 0 = unknown).
    /// Captured from the first `update()` frame; the tray thread needs it
    /// to show the window directly (see `reveal_window_native`).
    hwnd: std::sync::atomic::AtomicIsize,
}

fn build_tray(ctx: &egui::Context, mounts: MountManager, signals: Arc<TraySignals>) -> Option<Tray> {
    let show = MenuItem::new("顯示視窗", true, None);
    let mount_all = MenuItem::new("掛載全部帳號", true, None);
    let unmount_all = MenuItem::new("卸載全部帳號", true, None);
    let quit = MenuItem::new("結束（並卸載所有磁碟）", true, None);
    let menu = Menu::new();
    menu.append_items(&[&show, &mount_all, &unmount_all, &PredefinedMenuItem::separator(), &quit]).ok()?;

    let (rgba, w, h) = icon_rgba();
    let icon = tray_icon::Icon::from_rgba(rgba, w, h).ok()?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("TeraBox Drive Manager")
        .with_icon(icon)
        .build()
        .map_err(|error| tracing::warn!("建立系統匣圖示失敗：{error}"))
        .ok()?;

    let (show_id, mount_id, unmount_id, quit_id) =
        (show.id().clone(), mount_all.id().clone(), unmount_all.id().clone(), quit.id().clone());
    let ctx_menu = ctx.clone();
    let signals_menu = Arc::clone(&signals);
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        if event.id == show_id {
            reveal_window_native(&signals_menu, &ctx_menu);
        } else if event.id == mount_id {
            let mounts = mounts.clone();
            std::thread::spawn(move || { let _ = mounts.mount_all_enabled(); });
        } else if event.id == unmount_id {
            let mounts = mounts.clone();
            std::thread::spawn(move || mounts.unmount_all());
        } else if event.id == quit_id {
            // Graceful quit: let the window close for real so `run_native`
            // returns, main unmounts the drives, and the tray icon is
            // dropped (no ghost icon left behind). `process::exit` used
            // to skip all of that, leaving a dead icon in the tray.
            // A hidden window never runs a frame (see `reveal_window_native`),
            // so show it natively first or the Close command below would
            // never land and only the safety net would exit.
            show_window_native(&signals_menu);
            signals_menu.quit.store(true, Ordering::SeqCst);
            ctx_menu.send_viewport_cmd(egui::ViewportCommand::Close);
            ctx_menu.request_repaint();
            // Safety net: if the graceful close never lands (e.g. the
            // event loop never woke), unmount and exit anyway — but only
            // if `update()` has not already let the close through.
            let signals_net = Arc::clone(&signals_menu);
            let mounts = mounts.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                if !signals_net.quit_done.load(Ordering::SeqCst) {
                    mounts.unmount_all();
                    std::process::exit(0);
                }
            });
        }
    }));
    let ctx_tray = ctx.clone();
    let signals_tray = Arc::clone(&signals);
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        // Left click and double-click both reveal. (Some Windows setups
        // deliver a double-click where a single click is expected.)
        let reveal = match event {
            TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } => true,
            TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => true,
            _ => false,
        };
        if reveal {
            reveal_window_native(&signals_tray, &ctx_tray);
        }
    }));
    Some(Tray { _icon: tray })
}

fn reveal_window(ctx: &egui::Context) {
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    ctx.request_repaint();
}

/// Show the window from a non-UI thread (tray icon/menu, second launch).
///
/// The old code only queued egui viewport commands and set the reveal
/// flag for the next `update()`. That can never work while the window is
/// hidden: winit delivers `RedrawRequested` from `WM_PAINT`, and Windows
/// never sends `WM_PAINT` to a hidden window, so no frame ever runs and
/// the queued `Visible(true)` is never applied — the icon looks dead
/// until restart. Showing the window with the native Win32 call first
/// unblocks painting; the egui commands and the `update()` retry then
/// run on the next frame as usual.
fn reveal_window_native(signals: &Arc<TraySignals>, ctx: &egui::Context) {
    signals.reveal.store(true, Ordering::SeqCst);
    show_window_native(signals);
    reveal_window(ctx);
}

/// The native half of the reveal: `ShowWindow(SW_RESTORE)` makes a
/// hidden window visible again (and un-minimizes it), then brings it to
/// the front. The HWND is captured from `update()`; when it is still
/// unknown (e.g. the app started with `--background`, so no frame ever
/// ran while hidden) the window is found by its title — the
/// single-instance guard guarantees there is only one.
#[cfg(windows)]
fn show_window_native(signals: &Arc<TraySignals>) {
    use windows::{core::w, Win32::Foundation::HWND, Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE}};
    let hwnd = signals.hwnd.load(Ordering::SeqCst);
    let hwnd = if hwnd != 0 {
        HWND(hwnd as *mut core::ffi::c_void)
    } else {
        let found = unsafe { FindWindowW(None, w!("TeraBox Drive Manager")) };
        let Ok(found) = found else { return };
        signals.hwnd.store(found.0 as isize, Ordering::SeqCst);
        found
    };
    if hwnd.is_invalid() { return; }
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(hwnd);
    }
}

#[cfg(not(windows))]
fn show_window_native(_signals: &Arc<TraySignals>) {}

// -------------------------------------------------------------------- app

enum Dialog {
    None,
    Add { label: String, letter: char },
    Edit { id: Uuid, label: String, letter: char, enabled: bool, confirm_remove: bool },
    Settings { web_root: String, autostart: bool, auto_mount: bool },
    Cookie { account_id: Uuid, text: String, busy: Option<Arc<Mutex<Option<Result<(), String>>>>> },
    ConfirmDelete { account_id: Uuid, path: String, is_dir: bool },
    Rename { account_id: Uuid, path: String, new_name: String },
    NewFolder { account_id: Uuid, name: String },
}

/// One cloud operation (upload / download / delete / rename / mkdir) run on
/// a worker thread. The UI polls `slot` and logs the outcome; the operation
/// itself verifies against the cloud (see provider/webapi), so a reported
/// success means the file is really there — or really gone.
#[derive(Clone, Debug)]
enum CloudOp {
    Upload { local: String, remote: String },
    UploadDir { local: String, remote: String },
    Download { remote: String, dest_dir: String },
    DownloadDir { remote: String, dest_dir: String },
    Delete { remote: String },
    Rename { remote: String, new_name: String },
    Mkdir { remote: String },
}

#[derive(Clone, Debug)]
struct OpResult {
    ok: bool,
    message: String,
}

fn format_unix_time(seconds: i64) -> String {
    if seconds <= 0 {
        return String::new();
    }
    // Civil-date conversion (Howard Hinnant's algorithm); no extra crate.
    let days = seconds.div_euclid(86_400);
    let secs = seconds.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{:02}-{:02} {:02}:{:02}", m, d, secs / 3600, (secs % 3600) / 60)
}

struct App {
    mounts: MountManager,
    settings: Settings,
    dialog: Dialog,
    toast: Option<(String, bool)>,
    quotas: QuotaMap,
    quota_started: bool,
    _tray: Option<Tray>,
    signals: Arc<TraySignals>,
    /// The window was hidden to the tray (not closed). While set, a stale
    /// close request must not hide it again — that re-hide race is what
    /// made the tray icon look dead after one close.
    hidden_to_tray: bool,
    /// Lowercase names of `browser_entries`, computed once per listing
    /// (the old code lowercased every name on every frame for sorting
    /// and filtering).
    browser_lower: Vec<String>,
    /// Indices into `browser_entries` matching the current search filter.
    browser_filtered: Vec<usize>,
    /// The filter text `browser_filtered` was built for.
    browser_filter_applied: String,
    // --- v0.8 cloud browser (right pane) ---
    browser_account: Option<Uuid>,
    browser_path: String,
    browser_entries: Vec<terabox_drive_agent::provider::RemoteEntry>,
    browser_filter: String,
    browser_selected: Option<String>,
    browser_loading: bool,
    browser_error: Option<String>,
    browser_slot: Option<Arc<Mutex<Option<Result<Vec<terabox_drive_agent::provider::RemoteEntry>, String>>>>>,
    op_slot: Option<Arc<Mutex<Option<OpResult>>>>,
    op_busy: Option<String>,
    upload_input: String,
    download_dir_input: String,
    log_lines: Vec<String>,
    show_log: bool,
}

impl App {
    fn new(mounts: MountManager, settings: Settings, tray: Option<Tray>, quotas: QuotaMap, signals: Arc<TraySignals>) -> Self {
        Self {
            mounts,
            settings,
            dialog: Dialog::None,
            toast: None,
            quotas,
            quota_started: false,
            _tray: tray,
            signals,
            hidden_to_tray: false,
            browser_lower: Vec::new(),
            browser_filtered: Vec::new(),
            browser_filter_applied: String::new(),
            browser_account: None,
            browser_path: String::new(),
            browser_entries: Vec::new(),
            browser_filter: String::new(),
            browser_selected: None,
            browser_loading: false,
            browser_error: None,
            browser_slot: None,
            op_slot: None,
            op_busy: None,
            upload_input: String::new(),
            download_dir_input: String::new(),
            log_lines: vec!["就緒：選擇左邊的帳號，即可在右邊瀏覽雲端檔案。".to_string()],
            show_log: true,
        }
    }

    fn log(&mut self, message: impl Into<String>) {
        self.log_lines.push(message.into());
        if self.log_lines.len() > 200 {
            let excess = self.log_lines.len() - 200;
            self.log_lines.drain(..excess);
        }
    }

    /// Start (or restart) a cloud listing for the browser pane.
    fn refresh_browser(&mut self, ctx: &egui::Context) {
        let Some(account_id) = self.browser_account else { return };
        let path = self.browser_path.clone();
        let mounts = self.mounts.clone();
        let slot: Arc<Mutex<Option<Result<Vec<terabox_drive_agent::provider::RemoteEntry>, String>>>> =
            Arc::new(Mutex::new(None));
        let slot_for_thread = Arc::clone(&slot);
        let ctx = ctx.clone();
        self.browser_slot = Some(slot);
        self.browser_loading = true;
        self.browser_error = None;
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<Vec<terabox_drive_agent::provider::RemoteEntry>> {
                let session = {
                    let mut manager = mounts.accounts().lock()
                        .map_err(|_| anyhow::anyhow!("帳號設定鎖已中毒"))?;
                    terabox_drive_agent::session::session_for_account(&mut manager, account_id)?
                };
                let app_root = terabox_drive_agent::settings::root_for_session(&session)?;
                terabox_drive_agent::provider::list_remote_directory(&session, &app_root, &path)
            })()
            .map_err(|e| format!("{e:#}"));
            *slot_for_thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
            ctx.request_repaint();
        });
    }

    fn poll_browser(&mut self) {
        let Some(slot) = self.browser_slot.clone() else { return };
        let taken = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(result) = taken {
            self.browser_slot = None;
            self.browser_loading = false;
            match result {
                Ok(entries) => {
                    // Folders first, then by name — the order Explorer users expect.
                    // Lowercase names are computed once here, not on every
                    // comparison and not again on every frame for filtering.
                    let mut keyed: Vec<(bool, String, usize)> = entries.iter().enumerate()
                        .map(|(i, e)| (e.is_dir, e.name.to_lowercase(), i))
                        .collect();
                    keyed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                    let mut sorted = Vec::with_capacity(entries.len());
                    for (_, _, i) in &keyed {
                        sorted.push(entries[*i].clone());
                    }
                    self.browser_lower = keyed.into_iter().map(|(_, lower, _)| lower).collect();
                    self.browser_entries = sorted;
                    self.browser_error = None;
                    self.apply_browser_filter();
                }
                Err(error) => {
                    self.browser_error = Some(error.clone());
                    self.log(format!("雲端列表失敗：{error}"));
                }
            }
        }
    }

    /// Rebuild the filtered index list. Only runs when the listing or the
    /// search text actually changed — never once per frame.
    fn apply_browser_filter(&mut self) {
        self.browser_filter_applied = self.browser_filter.clone();
        let filter = self.browser_filter_applied.to_lowercase();
        self.browser_filtered = self.browser_lower.iter().enumerate()
            .filter(|(_, name)| filter.is_empty() || name.contains(&filter))
            .map(|(i, _)| i)
            .collect();
    }

    fn poll_op(&mut self, ctx: &egui::Context) {
        let Some(slot) = self.op_slot.clone() else { return };
        let taken = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(result) = taken {
            self.op_slot = None;
            self.op_busy = None;
            self.log(result.message.clone());
            self.toast = Some((result.message.clone(), !result.ok));
            if result.ok {
                self.refresh_browser(ctx);
            }
        }
    }

    /// Run one cloud operation on a worker thread. `remote` is relative to
    /// the browser's current folder unless it already contains a path.
    fn start_op(&mut self, ctx: &egui::Context, label: &str, op: CloudOp) {
        // `label` is a borrowed &str (callers pass &format!(...), a
        // temporary). The worker thread outlives this call, so the label
        // must be owned before it is moved into the thread (E0521).
        let label = label.to_string();
        if self.op_busy.is_some() {
            self.toast = Some(("已有操作進行中，請稍候".into(), true));
            return;
        }
        let Some(account_id) = self.browser_account else {
            self.toast = Some(("請先選擇左邊的帳號".into(), true));
            return;
        };
        let mounts = self.mounts.clone();
        let slot: Arc<Mutex<Option<OpResult>>> = Arc::new(Mutex::new(None));
        let slot_for_thread = Arc::clone(&slot);
        let ctx = ctx.clone();
        self.op_slot = Some(slot);
        self.op_busy = Some(label.clone());
        self.log(format!("開始：{label}"));
        std::thread::spawn(move || {
            let outcome = (|| -> anyhow::Result<String> {
                let session = {
                    let mut manager = mounts.accounts().lock()
                        .map_err(|_| anyhow::anyhow!("帳號設定鎖已中毒"))?;
                    terabox_drive_agent::session::session_for_account(&mut manager, account_id)?
                };
                let app_root = terabox_drive_agent::settings::root_for_session(&session)?;
                match op {
                    CloudOp::Upload { local, remote } => {
                        let bytes = terabox_drive_agent::provider::upload_file_from(
                            &session, &app_root, std::path::Path::new(&local), &remote,
                        )?;
                        Ok(format!("上傳完成：{remote}（{}，已在雲端確認出現）", format_bytes(bytes)))
                    }
                    CloudOp::UploadDir { local, remote } => {
                        let (files, bytes) = terabox_drive_agent::provider::upload_directory_from(
                            &session, &app_root, std::path::Path::new(&local), &remote,
                        )?;
                        Ok(format!("上傳資料夾完成：{remote}（{files} 個檔案，{}）", format_bytes(bytes)))
                    }
                    CloudOp::Download { remote, dest_dir } => {
                        let name = remote.rsplit('/').next().unwrap_or("download").to_string();
                        let dest = if dest_dir.trim().is_empty() {
                            let base = std::env::var("USERPROFILE").unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into_owned());
                            std::path::PathBuf::from(base).join("Downloads").join(&name)
                        } else {
                            std::path::PathBuf::from(&dest_dir).join(&name)
                        };
                        let bytes = terabox_drive_agent::provider::download_file_to(
                            &session, &app_root, &remote, &dest,
                        )?;
                        Ok(format!("下載完成：{}（{}）→ {}", remote, format_bytes(bytes), dest.display()))
                    }
                    CloudOp::DownloadDir { remote, dest_dir } => {
                        let name = remote.rsplit('/').next().unwrap_or("download").to_string();
                        let dest = if dest_dir.trim().is_empty() {
                            let base = std::env::var("USERPROFILE").unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into_owned());
                            std::path::PathBuf::from(base).join("Downloads").join(&name)
                        } else {
                            std::path::PathBuf::from(&dest_dir).join(&name)
                        };
                        let (files, bytes) = terabox_drive_agent::provider::download_directory_to(
                            &session, &app_root, &remote, &dest,
                        )?;
                        Ok(format!("下載資料夾完成：{}（{files} 個檔案，{}）→ {}", remote, format_bytes(bytes), dest.display()))
                    }
                    CloudOp::Delete { remote } => {
                        terabox_drive_agent::provider::delete_remote_path(&session, &app_root, &remote)?;
                        Ok(format!("已刪除：{remote}（已確認雲端不再有此項目）"))
                    }
                    CloudOp::Rename { remote, new_name } => {
                        terabox_drive_agent::provider::rename_remote_path(&session, &app_root, &remote, &new_name)?;
                        Ok(format!("已重新命名：{remote} → {new_name}"))
                    }
                    CloudOp::Mkdir { remote } => {
                        terabox_drive_agent::provider::create_remote_directory(&session, &app_root, &remote)?;
                        Ok(format!("已建立資料夾：{remote}"))
                    }
                }
            })();
            let result = match outcome {
                Ok(message) => OpResult { ok: true, message },
                Err(error) => OpResult { ok: false, message: format!("{label}失敗：{error:#}") },
            };
            *slot_for_thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
            ctx.request_repaint();
        });
    }

    fn browser_remote_path(&self, name: &str) -> String {
        if self.browser_path.is_empty() { name.to_string() } else { format!("{}/{}", self.browser_path, name) }
    }

    fn select_browser_account(&mut self, ctx: &egui::Context, account_id: Uuid) {
        if self.browser_account != Some(account_id) {
            self.browser_account = Some(account_id);
            self.browser_path = String::new();
            self.browser_selected = None;
            self.browser_entries = Vec::new();
        }
        self.refresh_browser(ctx);
    }

    fn used_letters(&self, except: Option<Uuid>) -> Vec<char> {
        let manager = self.mounts.accounts().lock().unwrap_or_else(|e| e.into_inner());
        manager.accounts().iter().filter(|a| Some(a.id) != except).map(|a| a.drive_letter).collect()
    }

    fn free_letter(&self) -> char {
        let used = self.used_letters(None);
        ('D'..='Z').rev()
            .find(|c| !used.contains(c) && !PathBuf::from(format!("{c}:\\")).exists())
            .unwrap_or('Z')
    }

    /// `web_login`: open the embedded browser instead of using pasted text.
    fn start_cookie_login(&self, ctx: &egui::Context, account_id: Uuid, raw: String, web_login: bool) -> Arc<Mutex<Option<Result<(), String>>>> {
        let slot: Arc<Mutex<Option<Result<(), String>>>> = Arc::new(Mutex::new(None));
        let slot_for_thread = Arc::clone(&slot);
        let mounts = self.mounts.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<()> {
                let (raw, host) = if web_login {
                    browser_login(&mounts, account_id)?
                } else {
                    (raw, terabox_drive_agent::webapi::DEFAULT_HOST.to_string())
                };
                let cookie = terabox_drive_agent::webapi::normalize_cookie(&raw)?;
                let session = oauth::StoredSession::from_cookie(cookie, &host);
                // Proves the cookie is really logged in before anything is saved.
                terabox_drive_agent::webapi::verify_cookie(&session)?;
                let json = serde_json::to_string(&session)?;
                mounts.accounts().lock().map_err(|_| anyhow::anyhow!("帳號設定鎖已中毒"))?
                    .save_account_session(account_id, &json)?;
                mounts.unmount(account_id);
                mounts.mount(account_id)
            })();
            *slot_for_thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(result.map_err(|e| format!("{e:#}")));
            ctx.request_repaint();
        });
        slot
    }

    fn account_snapshot(&self) -> Vec<terabox_drive_agent::AccountProfile> {
        self.mounts.accounts().lock().unwrap_or_else(|e| e.into_inner()).accounts().to_vec()
    }

    fn header(&mut self, ui: &mut egui::Ui, accounts: &[terabox_drive_agent::AccountProfile], statuses: &[MountStatus]) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            egui::Frame::new()
                .fill(ACCENT.gamma_multiply(0.18))
                .stroke(egui::Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.5)))
                .corner_radius(12)
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.label(RichText::new("☁").size(22.0).color(ACCENT));
                });
            ui.vertical(|ui| {
                ui.label(RichText::new("TeraBox Drive").size(20.0).strong());
                ui.label(
                    RichText::new(format!("多帳號虛擬磁碟 · v{}", env!("CARGO_PKG_VERSION")))
                        .small()
                        .color(GREY),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("📄 記錄檔").clicked() {
                    if let Some(dirs) = directories::ProjectDirs::from("tw", "EricHu", "TeraBoxDrive") {
                        let _ = std::process::Command::new("explorer").arg(dirs.data_dir()).spawn();
                    }
                }
                if ui.small_button("⚙ 選項").clicked() {
                    self.dialog = Dialog::Settings {
                        web_root: self.settings.web_root.clone(),
                        autostart: startup::is_autostart_enabled(),
                        auto_mount: self.settings.auto_mount_on_start,
                    };
                }
                if ui.small_button("↻ 容量")
                    .on_hover_text("重新查詢每個帳號的雲端容量")
                    .clicked()
                {
                    spawn_quota_refresh(ui.ctx().clone(), self.mounts.clone(), Arc::clone(&self.quotas));
                }
            });
        });

        let mounted = statuses.iter().filter(|s| **s == MountStatus::Mounted).count();
        let logged_in = accounts.iter().filter(|a| a.encrypted_session.is_some()).count();
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            stat_tile(ui, &format!("{}", accounts.len()), "帳號", TEXT);
            stat_tile(ui, &format!("{logged_in}"), "已登入", if logged_in > 0 { ACCENT } else { AMBER });
            stat_tile(ui, &format!("{mounted}"), "已掛載", if mounted > 0 { ACCENT } else { GREY });
        });
        ui.add_space(4.0);
    }

    fn account_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, account: &terabox_drive_agent::AccountProfile, status: MountStatus) {
        let logged_in = account.encrypted_session.is_some();
        let quota = self.quotas.lock().unwrap_or_else(|e| e.into_inner()).get(&account.id).cloned();
        let cloud_root = if self.settings.web_root.trim().is_empty() {
            "整個雲端空間".to_string()
        } else {
            self.settings.web_root.trim().to_string()
        };
        egui::Frame::new()
            .fill(CARD_BG)
            .stroke(egui::Stroke::new(1.0_f32, CARD_STROKE))
            .corner_radius(16)
            .inner_margin(16)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    // Drive tile: a big rounded letter badge, like a disk icon.
                    egui::Frame::new()
                        .fill(ACCENT.gamma_multiply(0.16))
                        .stroke(egui::Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.45)))
                        .corner_radius(14)
                        .inner_margin(egui::Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!("{}:", account.drive_letter))
                                    .size(24.0)
                                    .strong()
                                    .color(ACCENT),
                            );
                        });
                    ui.vertical(|ui| {
                        ui.label(RichText::new(&account.label).size(16.0).strong());
                        ui.label(RichText::new(format!("☁ {cloud_root}")).small().color(GREY));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        match (&status, logged_in, account.enabled) {
                            (_, _, false) => badge(ui, "已停用", GREY),
                            (MountStatus::Mounted, _, _) => badge(ui, "已掛載", ACCENT),
                            (MountStatus::Mounting, _, _) => badge(ui, "掛載中…", AMBER),
                            (MountStatus::Error(_), _, _) => badge(ui, "錯誤", RED),
                            (_, false, _) => badge(ui, "未登入", AMBER),
                            _ => badge(ui, "未掛載", GREY),
                        }
                    });
                });

                ui.add_space(8.0);
                match &quota {
                    Some(QuotaState::Ready { total, used }) if *total > 0 => {
                        quota_bar(ui, *used, *total);
                    }
                    Some(QuotaState::Loading) => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(RichText::new("正在查詢雲端容量…").small().color(GREY));
                        });
                    }
                    Some(QuotaState::Failed(error)) => {
                        ui.label(RichText::new(format!("容量查詢失敗：{error}")).small().color(AMBER));
                    }
                    _ => {
                        let hint = if logged_in { "容量：按上方「↻ 容量」查詢" } else { "尚未登入 TeraBox" };
                        ui.label(RichText::new(hint).small().color(GREY));
                    }
                }

                if let MountStatus::Error(message) = &status {
                    ui.add_space(8.0);
                    egui::Frame::new()
                        .fill(RED.gamma_multiply(0.12))
                        .stroke(egui::Stroke::new(1.0_f32, RED.gamma_multiply(0.5)))
                        .corner_radius(10)
                        .inner_margin(10)
                        .show(ui, |ui| {
                            ui.label(RichText::new(message).color(RED).small());
                            if ui.small_button("📋 複製錯誤").clicked() {
                                ctx.copy_text(message.clone());
                            }
                        });
                }
                if status == MountStatus::Mounted {
                    if let Some(message) = terabox_drive_agent::manager::last_error() {
                        ui.label(RichText::new(format!("最近一次操作失敗：{message}")).color(RED).small());
                    }
                }
                ui.add_space(10.0);
                // Primary action: one wide teal button. Secondary actions
                // sit in a wrapped row underneath it.
                let primary = |text: &str| {
                    egui::Button::new(RichText::new(text).strong().color(DARK_TEXT))
                        .fill(ACCENT)
                        .corner_radius(10)
                };
                let settings_button = |app: &mut App, ui: &mut egui::Ui, account: &terabox_drive_agent::AccountProfile| {
                    if ui.button("⚙ 設定").clicked() {
                        app.dialog = Dialog::Edit {
                            id: account.id, label: account.label.clone(), letter: account.drive_letter,
                            enabled: account.enabled, confirm_remove: false,
                        };
                    }
                };
                match (&status, logged_in) {
                    (MountStatus::Mounted, _) => {
                        if ui.add_sized([ui.available_width(), 38.0], primary("📂 開啟磁碟")).clicked() {
                            let _ = std::process::Command::new("explorer").arg(format!("{}:\\", account.drive_letter)).spawn();
                        }
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("⏸ 卸載磁碟").clicked() {
                                let mounts = self.mounts.clone();
                                let id = account.id;
                                let ctx = ctx.clone();
                                std::thread::spawn(move || { mounts.unmount(id); ctx.request_repaint(); });
                            }
                            if ui.button("☁ 瀏覽雲端").clicked() {
                                let id = account.id;
                                self.select_browser_account(ctx, id);
                            }
                            settings_button(self, ui, account);
                        });
                    }
                    (MountStatus::Mounting, _) => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(RichText::new("掛載中…").color(AMBER));
                        });
                    }
                    (_, false) => {
                        if ui.add_sized([ui.available_width(), 38.0], primary("🔑 登入 TeraBox")).clicked() {
                            self.dialog = Dialog::Cookie { account_id: account.id, text: String::new(), busy: None };
                        }
                        ui.horizontal_wrapped(|ui| {
                            settings_button(self, ui, account);
                        });
                    }
                    _ => {
                        ui.add_enabled_ui(account.enabled, |ui| {
                            if ui.add_sized([ui.available_width(), 38.0], primary("▶ 掛載磁碟")).clicked() {
                                // Clear a stale error entry, then mount on a worker
                                // thread so the window stays responsive.
                                let mounts = self.mounts.clone();
                                let id = account.id;
                                let ctx = ctx.clone();
                                std::thread::spawn(move || {
                                    mounts.unmount(id);
                                    if let Err(error) = mounts.mount(id) {
                                        tracing::error!("掛載失敗：{error:#}");
                                    }
                                    ctx.request_repaint();
                                });
                            }
                        });
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("🔑 重新登入").clicked() {
                                self.dialog = Dialog::Cookie { account_id: account.id, text: String::new(), busy: None };
                            }
                            if ui.button("登出")
                                .on_hover_text("忘記本機儲存的登入資料（雲端檔案與本機快取都會保留）")
                                .clicked()
                            {
                                // Unmounting waits for the WinFsp dispatcher, so do
                                // it off the UI thread; doing it here froze the window.
                                let mounts = self.mounts.clone();
                                let id = account.id;
                                let ctx = ctx.clone();
                                std::thread::spawn(move || {
                                    mounts.unmount(id);
                                    let result = mounts
                                        .accounts()
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .clear_account_session(id);
                                    if let Err(error) = result {
                                        tracing::error!("登出失敗：{error:#}");
                                    }
                                    ctx.request_repaint();
                                });
                                self.quotas.lock().unwrap_or_else(|e| e.into_inner()).remove(&account.id);
                                self.toast = Some(("已登出此帳號".into(), false));
                            }
                            if ui.button("☁ 瀏覽雲端").clicked() {
                                let id = account.id;
                                self.select_browser_account(ctx, id);
                            }
                            settings_button(self, ui, account);
                        });
                    }
                }
            });
    }

    fn browser_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, accounts: &[terabox_drive_agent::AccountProfile]) {
        self.poll_browser();
        self.poll_op(ctx);
        ui.horizontal(|ui| {
            ui.label(RichText::new("☁ 雲端檔案").size(18.0).strong());
            if let Some(account_id) = self.browser_account {
                if let Some(account) = accounts.iter().find(|a| a.id == account_id) {
                    ui.label(RichText::new(format!("· {}", account.label)).small().color(GREY));
                }
            }
        });
        ui.add_space(4.0);
        let Some(account_id) = self.browser_account else {
            ui.label(RichText::new("還沒選擇帳號。點左邊帳號卡片的「☁ 瀏覽雲端」，就能在這裡看檔案、上傳、下載、刪除和改名。").color(GREY));
            ui.label(RichText::new("小提示：也可以把本機檔案直接拖進這個視窗，會上傳到目前的雲端資料夾。").small().color(GREY));
            return;
        };
        let Some(account) = accounts.iter().find(|a| a.id == account_id) else {
            ui.label("找不到這個帳號。");
            return;
        };
        if account.encrypted_session.is_none() {
            ui.label(RichText::new(format!("「{}」尚未登入，請先在左邊按「🔑 登入 TeraBox」。", account.label)).color(AMBER));
            return;
        }
        // Breadcrumb + toolbar, on a surface card.
        egui::Frame::new()
            .fill(SURFACE)
            .stroke(egui::Stroke::new(1.0_f32, CARD_STROKE))
            .corner_radius(12)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let here = if self.browser_path.is_empty() { "雲端根目錄".to_string() } else { format!("/{}", self.browser_path) };
                    ui.label(RichText::new(here).strong());
                    if !self.browser_path.is_empty() && ui.small_button("⬆ 上一層").clicked() {
                        self.browser_path = self.browser_path.rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default();
                        self.browser_selected = None;
                        self.refresh_browser(ctx);
                    }
                    if ui.small_button("↻ 重新整理").clicked() { self.refresh_browser(ctx); }
                    if ui.small_button("＋ 新增資料夾").clicked() {
                        self.dialog = Dialog::NewFolder { account_id, name: String::new() };
                    }
                });
            });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("搜尋");
            ui.text_edit_singleline(&mut self.browser_filter);
            if self.browser_loading { ui.spinner(); ui.label("載入中…"); }
        });
        if let Some(error) = &self.browser_error {
            ui.label(RichText::new(format!("列表失敗：{error}")).color(RED).small());
        }
        // Entries: the filtered index list is rebuilt only when the
        // listing or the search text changes. Rows are virtualized
        // (`show_rows`), so a folder with thousands of files only lays
        // out the rows actually on screen.
        if self.browser_filter != self.browser_filter_applied {
            self.apply_browser_filter();
        }
        let total = self.browser_filtered.len();
        egui::ScrollArea::vertical().max_height(340.0).show_rows(ui, 24.0, total, |ui, range| {
            for idx in range {
                let entry_idx = self.browser_filtered[idx];
                // Copy the row's fields first: the click handlers below
                // mutate `self`, so no borrow of the entry may be alive.
                let (name, is_dir, size, modified_unix) = {
                    let entry = &self.browser_entries[entry_idx];
                    (entry.name.clone(), entry.is_dir, entry.size, entry.modified_unix)
                };
                let selected = self.browser_selected.as_deref() == Some(name.as_str());
                let icon = if is_dir { "📁" } else { "📄" };
                let size_text = if is_dir { String::new() } else { format_bytes(size) };
                ui.horizontal(|ui| {
                    let resp = ui.selectable_label(selected, RichText::new(format!("{icon}  {name}")).strong());
                    if resp.clicked() {
                        self.browser_selected = Some(name.clone());
                    }
                    if resp.double_clicked() && is_dir {
                        self.browser_path = self.browser_remote_path(&name);
                        self.browser_selected = None;
                        self.refresh_browser(ctx);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(format!("{size_text}  {}", format_unix_time(modified_unix))).small().color(GREY));
                    });
                });
            }
        });
        if total == 0 && !self.browser_loading {
            ui.label(RichText::new("這個資料夾是空的。").color(GREY));
        }
        // Actions for the selected entry
        ui.horizontal_wrapped(|ui| {
            let selected = self.browser_selected.clone();
            let selected_is_dir = selected.as_ref().and_then(|name| self.browser_entries.iter().find(|e| &e.name == name).map(|e| e.is_dir)).unwrap_or(false);
            ui.add_enabled_ui(selected.is_some() && self.op_busy.is_none(), |ui| {
                if let Some(name) = &selected {
                    let remote = self.browser_remote_path(name);
                    if ui.button("⬇ 下載").clicked() {
                        let dest = self.download_dir_input.trim().to_string();
                        let label = format!("下載 {name}");
                        if selected_is_dir {
                            self.start_op(ctx, &label, CloudOp::DownloadDir { remote: remote.clone(), dest_dir: dest });
                        } else {
                            self.start_op(ctx, &label, CloudOp::Download { remote: remote.clone(), dest_dir: dest });
                        }
                    }
                    if ui.button("✏ 改名").clicked() {
                        self.dialog = Dialog::Rename { account_id, path: remote.clone(), new_name: name.clone() };
                    }
                    if ui.button(RichText::new("🗑 刪除").color(RED)).clicked() {
                        self.dialog = Dialog::ConfirmDelete { account_id, path: remote, is_dir: selected_is_dir };
                    }
                }
            });
            if self.op_busy.is_some() { ui.spinner(); }
            if let Some(busy) = &self.op_busy { ui.label(RichText::new(busy).small().color(AMBER)); }
        });
        ui.add_space(8.0);
        // Upload panel, on a surface card.
        egui::Frame::new()
            .fill(SURFACE)
            .stroke(egui::Stroke::new(1.0_f32, CARD_STROKE))
            .corner_radius(12)
            .inner_margin(12)
            .show(ui, |ui| {
                ui.label(RichText::new("⬆ 上傳到目前資料夾").strong());
                ui.horizontal(|ui| {
                    ui.label("本機檔案");
                    ui.text_edit_singleline(&mut self.upload_input);
                    if ui.button("瀏覽檔案…").clicked() {
                        if let Some(path) = rfd::FileDialog::new().pick_file() {
                            self.upload_input = path.to_string_lossy().into_owned();
                        }
                    }
                    if ui.button("瀏覽資料夾…").clicked() {
                        if let Some(path) = rfd::FileDialog::new().pick_folder() {
                            self.upload_input = path.to_string_lossy().into_owned();
                        }
                    }
                    if ui.button("⬆ 上傳").clicked() {
                        let local = self.upload_input.trim().to_string();
                        if local.is_empty() {
                            // The button used to do nothing at all with an
                            // empty field, which read as "按了沒反應".
                            self.toast = Some(("請先點「瀏覽檔案」或「瀏覽資料夾」選擇本機項目，或把檔案拖進視窗".into(), true));
                        } else {
                            let path = std::path::PathBuf::from(&local);
                            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| local.clone());
                            let remote = self.browser_remote_path(&name);
                            if path.is_dir() {
                                self.start_op(ctx, &format!("上傳資料夾 {name}"), CloudOp::UploadDir { local, remote });
                            } else {
                                self.start_op(ctx, &format!("上傳 {name}"), CloudOp::Upload { local, remote });
                            }
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("下載到");
                    ui.text_edit_singleline(&mut self.download_dir_input);
                    ui.label(RichText::new("（留空 = 下載資料夾）").small().color(GREY));
                });
                ui.label(RichText::new("也可以把檔案拖進視窗，直接上傳到目前資料夾。").small().color(GREY));
            });
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        // Take the dialog out of `self` so the UI code below can use `self` freely.
        let mut dialog = std::mem::replace(&mut self.dialog, Dialog::None);
        let mut next: Option<Dialog> = None;
        let mut toast: Option<(String, bool)> = None;
        let mut login_for: Option<Uuid> = None;

        match &mut dialog {
            Dialog::None => {}
            Dialog::Add { label, letter } => {
                let used = {
                    let manager = self.mounts.accounts().lock().unwrap_or_else(|e| e.into_inner());
                    manager.accounts().iter().map(|a| a.drive_letter).collect::<Vec<_>>()
                };
                egui::Window::new("新增 TeraBox 帳號").collapsible(false).resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
                        ui.label("帳號名稱（自訂，方便辨識）");
                        ui.text_edit_singleline(label);
                        ui.label("磁碟代號");
                        letter_picker(ui, "add_letter", letter, &used);
                        ui.horizontal(|ui| {
                            if ui.button("建立並登入").clicked() {
                                let created = self.mounts.accounts().lock().unwrap_or_else(|e| e.into_inner())
                                    .add_account(label.clone(), *letter).map(|a| a.id);
                                match created {
                                    Ok(id) => { next = Some(Dialog::None); login_for = Some(id); }
                                    Err(error) => toast = Some((format!("{error:#}"), true)),
                                }
                            }
                            if ui.button("取消").clicked() { next = Some(Dialog::None); }
                        });
                    });
            }
            Dialog::Edit { id, label, letter, enabled, confirm_remove } => {
                let id = *id;
                let used = self.used_letters(Some(id));
                let mounted = self.mounts.is_active(id);
                egui::Window::new("帳號設定").collapsible(false).resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
                        if mounted {
                            ui.label(RichText::new("此帳號目前已掛載；請先卸載才能修改名稱或磁碟代號。").color(GREY));
                        }
                        ui.add_enabled_ui(!mounted, |ui| {
                            ui.label("帳號名稱");
                            ui.text_edit_singleline(label);
                            ui.label("磁碟代號");
                            letter_picker(ui, "edit_letter", letter, &used);
                        });
                        ui.checkbox(enabled, "啟用（停用的帳號不會自動掛載）");
                        ui.horizontal(|ui| {
                            if ui.button("儲存").clicked() {
                                let mut manager = self.mounts.accounts().lock().unwrap_or_else(|e| e.into_inner());
                                let result = (|| {
                                    if !mounted { manager.update_account(id, label.clone(), *letter)?; }
                                    manager.set_enabled(id, *enabled)
                                })();
                                match result {
                                    Ok(()) => { next = Some(Dialog::None); toast = Some(("已儲存".into(), false)); }
                                    Err(error) => toast = Some((format!("{error:#}"), true)),
                                }
                            }
                            if ui.button("取消").clicked() { next = Some(Dialog::None); }
                        });
                        ui.separator();
                        if !*confirm_remove {
                            if ui.button(RichText::new("移除此帳號").color(RED)).clicked() { *confirm_remove = true; }
                        } else {
                            ui.label("只會移除帳號設定與登入資料；雲端檔案不受影響，本機快取資料夾會保留。");
                            if ui.button(RichText::new("確定移除").color(RED)).clicked() {
                                let mounts = self.mounts.clone();
                                let ctx2 = ctx.clone();
                                std::thread::spawn(move || {
                                    mounts.unmount(id);
                                    if let Err(error) = mounts.accounts().lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .remove_account(id)
                                    {
                                        tracing::error!("移除帳號失敗：{error:#}");
                                    }
                                    ctx2.request_repaint();
                                });
                                next = Some(Dialog::None);
                                toast = Some(("已移除帳號".into(), false));
                            }
                        }
                    });
            }
            Dialog::Settings { web_root, autostart, auto_mount } => {
                egui::Window::new("選項").collapsible(false).resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
                        ui.set_width(400.0);
                        ui.label(RichText::new("磁碟機顯示的雲端資料夾").strong());
                        ui.label(RichText::new("留空 = 整個 TeraBox 空間都會出現在磁碟機（在磁碟機刪檔案就是真的刪）。想降低誤刪風險可填例如 /TeraBoxDrive（需先在 TeraBox 建立該資料夾）。變更後需重新掛載。").small().color(GREY));
                        ui.text_edit_singleline(web_root);
                        ui.separator();
                        ui.checkbox(autostart, "開機自動啟動（背景常駐於系統匣）");
                        ui.checkbox(auto_mount, "程式啟動時自動掛載所有已登入帳號");
                        ui.horizontal(|ui| {
                            if ui.button("儲存").clicked() {
                                let result = (|| -> anyhow::Result<()> {
                                    let mut updated = self.settings.clone();
                                    updated.web_root = web_root.trim().to_string();
                                    updated.auto_mount_on_start = *auto_mount;
                                    updated.save()?;
                                    startup::set_autostart(*autostart)?;
                                    updated.apply_stored();
                                    self.settings = updated;
                                    Ok(())
                                })();
                                match result {
                                    Ok(()) => { next = Some(Dialog::None); toast = Some(("設定已儲存".into(), false)); }
                                    Err(error) => toast = Some((format!("{error:#}"), true)),
                                }
                            }
                            if ui.button("取消").clicked() { next = Some(Dialog::None); }
                        });
                    });
            }
            Dialog::ConfirmDelete { account_id, path, is_dir } => {
                let account_id = *account_id;
                let path = path.clone();
                let is_dir = *is_dir;
                let kind = if is_dir { "資料夾" } else { "檔案" };
                egui::Window::new("確認刪除").collapsible(false).resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
                        ui.set_width(420.0);
                        ui.label(RichText::new(format!("要永久刪除雲端{kind}嗎？")).strong());
                        ui.label(RichText::new(&path).color(RED));
                        ui.label(RichText::new("刪除後無法復原。程式會再向雲端確認項目真的不見了，才會顯示成功。").small().color(GREY));
                        ui.horizontal(|ui| {
                            if ui.button(RichText::new("確定刪除").color(RED)).clicked() {
                                let label = format!("刪除 {path}");
                                self.browser_account = Some(account_id);
                                self.start_op(ctx, &label, CloudOp::Delete { remote: path.clone() });
                                next = Some(Dialog::None);
                            }
                            if ui.button("取消").clicked() { next = Some(Dialog::None); }
                        });
                    });
            }
            Dialog::Rename { account_id, path, new_name } => {
                let account_id = *account_id;
                let path = path.clone();
                egui::Window::new("重新命名").collapsible(false).resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
                        ui.set_width(420.0);
                        ui.label(&path);
                        ui.label("新名稱（單一檔名，不含路徑）");
                        ui.text_edit_singleline(new_name);
                        ui.horizontal(|ui| {
                            if ui.button("儲存").clicked() && !new_name.trim().is_empty() {
                                let label = format!("重新命名 {path}");
                                self.browser_account = Some(account_id);
                                self.start_op(ctx, &label, CloudOp::Rename { remote: path.clone(), new_name: new_name.trim().to_string() });
                                next = Some(Dialog::None);
                            }
                            if ui.button("取消").clicked() { next = Some(Dialog::None); }
                        });
                    });
            }
            Dialog::NewFolder { account_id, name } => {
                let account_id = *account_id;
                egui::Window::new("新增資料夾").collapsible(false).resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
                        ui.set_width(420.0);
                        ui.label("資料夾名稱");
                        ui.text_edit_singleline(name);
                        ui.label(RichText::new("OAuth 帳號（開放平台登入）沒有建立資料夾的官方介面，會顯示不支援；Cookie 登入的帳號可以建立。").small().color(GREY));
                        ui.horizontal(|ui| {
                            if ui.button("建立").clicked() && !name.trim().is_empty() {
                                let remote = if self.browser_path.is_empty() { name.trim().to_string() } else { format!("{}/{}", self.browser_path, name.trim()) };
                                let label = format!("建立資料夾 {remote}");
                                self.browser_account = Some(account_id);
                                self.start_op(ctx, &label, CloudOp::Mkdir { remote });
                                next = Some(Dialog::None);
                            }
                            if ui.button("取消").clicked() { next = Some(Dialog::None); }
                        });
                    });
            }
            Dialog::Cookie { account_id, text, busy } => {
                let account_id = *account_id;
                let outcome = busy.as_ref().and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).clone());
                let working = busy.is_some() && outcome.is_none();
                match &outcome {
                    Some(Ok(())) => { next = Some(Dialog::None); toast = Some(("登入成功，正在掛載磁碟".into(), false)); }
                    Some(Err(error)) => { toast = Some((format!("登入失敗：{error}"), true)); *busy = None; }
                    None => {}
                }
                let mut start: Option<(String, bool)> = None;
                egui::Window::new("登入 TeraBox").collapsible(false).resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
                        ui.set_width(460.0);
                        ui.label(RichText::new("用內建瀏覽器登入（建議）").strong());
                        ui.label(RichText::new("會開啟 TeraBox 官方登入頁，照平常方式登入（驗證碼、Google／Apple 登入都支援）；成功後視窗自動關閉、開始掛載。需要 Windows 內建的 WebView2。").small().color(GREY));
                        ui.add_space(4.0);
                        if !working && ui.add_sized([ui.available_width(), 38.0], egui::Button::new("🌐 開啟 TeraBox 登入視窗")).clicked() {
                            start = Some((String::new(), true));
                        }
                        ui.add_space(6.0);
                        egui::CollapsingHeader::new("改用手動貼上 Cookie（進階）")
                            .default_open(false)
                            .show(ui, |ui| {
                                ui.label(RichText::new("1. 用瀏覽器登入 terabox.com\n2. F12 → Application／應用程式 → Cookies → terabox.com\n3. 找到 ndus，複製它的 Value（或貼完整的 Cookie 標頭）").small().color(GREY));
                                ui.add(egui::TextEdit::multiline(text).password(false).desired_rows(3).desired_width(f32::INFINITY).hint_text("ndus 的值 或 ndus=…; …"));
                                if ui.add_enabled(!working, egui::Button::new("驗證並登入")).clicked() {
                                    start = Some((text.clone(), false));
                                }
                            });
                        ui.add_space(4.0);
                        ui.label(RichText::new("Cookie 等同你的登入狀態，只會用 Windows DPAPI 加密存在本機；TeraBox 登出、改密碼或 Cookie 過期後要重新登入。").small().color(GREY));
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if working {
                                ui.spinner();
                                ui.label("驗證 Cookie 並掛載中…");
                            } else if ui.button("取消").clicked() {
                                next = Some(Dialog::None);
                            }
                        });
                    });
                if let Some((raw, web)) = start {
                    *busy = Some(self.start_cookie_login(ctx, account_id, raw, web));
                }
            }
        }
        self.dialog = next.unwrap_or(dialog);
        if let Some(t) = toast { self.toast = Some(t); }
        if let Some(id) = login_for { self.dialog = Dialog::Cookie { account_id: id, text: String::new(), busy: None }; }
    }
}

/// Runs this exe again in `--login` mode and waits for the user to finish logging in.
#[cfg(windows)]
fn browser_login(mounts: &MountManager, account_id: Uuid) -> anyhow::Result<(String, String)> {
    use anyhow::Context;
    let profile_dir = {
        let manager = mounts.accounts().lock().map_err(|_| anyhow::anyhow!("帳號設定鎖已中毒"))?;
        manager.accounts().iter().find(|a| a.id == account_id).context("找不到帳號")?.webview_profile_dir.clone()
    };
    let result_file = std::env::temp_dir().join(format!("terabox-login-{}.json", Uuid::new_v4()));
    let status = std::process::Command::new(std::env::current_exe()?)
        .arg("--login").arg(&result_file).arg(&profile_dir)
        .status().context("無法開啟登入視窗")?;
    let body = std::fs::read_to_string(&result_file);
    let _ = std::fs::remove_file(&result_file);
    let body = body.map_err(|_| anyhow::anyhow!("登入視窗已關閉，但沒有取得登入資料（狀態：{status}）。請重新按一次登入並完成登入"))?;
    let value: serde_json::Value = serde_json::from_str(&body).context("登入結果格式錯誤")?;
    if let Some(error) = value.get("error").and_then(|v| v.as_str()) {
        anyhow::bail!("{error}");
    }
    let cookie = value.get("cookie").and_then(|v| v.as_str()).context("登入結果缺少 Cookie")?.to_string();
    let host = value.get("host").and_then(|v| v.as_str()).unwrap_or(terabox_drive_agent::webapi::DEFAULT_HOST).to_string();
    Ok((cookie, host))
}

#[cfg(not(windows))]
fn browser_login(_mounts: &MountManager, _account_id: Uuid) -> anyhow::Result<(String, String)> {
    anyhow::bail!("內建瀏覽器登入只支援 Windows；請改為手動貼上 Cookie")
}

fn badge(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.18))
        .corner_radius(10)
        .inner_margin(egui::Margin::symmetric(9, 3))
        .show(ui, |ui| { ui.label(RichText::new(text).small().color(color)); });
}

fn letter_picker(ui: &mut egui::Ui, id: &str, letter: &mut char, used: &[char]) {
    egui::ComboBox::from_id_salt(id)
        .selected_text(format!("{letter}:"))
        .show_ui(ui, |ui| {
            for candidate in 'D'..='Z' {
                let taken = used.contains(&candidate);
                let text = if taken { format!("{candidate}:（已被其他帳號使用）") } else { format!("{candidate}:") };
                ui.add_enabled_ui(!taken, |ui| { ui.selectable_value(letter, candidate, text); });
            }
        });
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // Capture the native window handle once, so the tray thread can
        // show the window with a Win32 call (see `reveal_window_native`).
        // `frame.window_handle()` is only available while a frame runs,
        // which is exactly why the tray thread cannot rely on it alone.
        if self.signals.hwnd.load(Ordering::SeqCst) == 0 {
            use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
            if let Ok(handle) = frame.window_handle() {
                if let RawWindowHandle::Win32(win) = handle.as_raw() {
                    self.signals.hwnd.store(win.hwnd.get() as isize, Ordering::SeqCst);
                }
            }
        }
        // The tray icon, the tray menu, or a second copy asked for the
        // window: show it again (and clear the flag). The tray handler
        // already sent the commands once; this is the retry that makes
        // the icon work even if that first shot was lost while hidden.
        if self.signals.reveal.swap(false, Ordering::SeqCst) {
            self.hidden_to_tray = false;
            reveal_window(ctx);
        }
        // Closing the window keeps the program (and the mounted drives)
        // alive in the tray — unless the tray menu asked to quit for
        // real, in which case the close goes through. While already
        // hidden, a stale close request must not hide it again.
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.signals.quit.load(Ordering::SeqCst) {
                self.signals.quit_done.store(true, Ordering::SeqCst);
            } else if !self.hidden_to_tray {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.hidden_to_tray = true;
            }
        }

        // One account snapshot per frame, shared by the header, the side
        // panel and the browser (the old code cloned the whole account
        // list three or four times per frame).
        let accounts = self.account_snapshot();
        let statuses: Vec<MountStatus> = accounts.iter().map(|a| self.mounts.status(a.id)).collect();

        if !self.quota_started {
            self.quota_started = true;
            if self.account_snapshot().iter().any(|account| account.encrypted_session.is_some()) {
                spawn_quota_refresh(ctx.clone(), self.mounts.clone(), Arc::clone(&self.quotas));
            }
        }

        // Drag-and-drop upload: files dropped on the window go to the
        // browser's current cloud folder (any file type, not just folders).
        let dropped: Vec<std::path::PathBuf> = ctx.input(|i| {
            i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect()
        });
        if !dropped.is_empty() {
            if self.browser_account.is_none() {
                self.toast = Some(("請先在左邊選擇一個已登入的帳號，再拖檔案進來上傳".into(), true));
            } else if self.op_busy.is_some() {
                self.toast = Some(("已有操作進行中，請等它完成再拖檔案進來".into(), true));
            } else {
                // Upload one at a time (start_op refuses while busy); queue
                // the rest by uploading the first now and logging the rest.
                for (index, local) in dropped.iter().enumerate() {
                    if index == 0 {
                        let local_str = local.to_string_lossy().into_owned();
                        let name = local.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| local_str.clone());
                        let remote = self.browser_remote_path(&name);
                        if local.is_dir() {
                            self.start_op(ctx, &format!("上傳資料夾 {name}"), CloudOp::UploadDir { local: local_str, remote });
                        } else {
                            self.start_op(ctx, &format!("上傳 {name}"), CloudOp::Upload { local: local_str, remote });
                        }
                    } else {
                        self.log(format!("已收到拖入的檔案（請等目前上傳完成再拖一次）：{}", local.display()));
                    }
                }
            }
        }

        // Header across the top.
        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            self.header(ui, &accounts, &statuses);
        });

        // Operation log across the bottom.
        egui::TopBottomPanel::bottom("log").resizable(true).default_height(120.0).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("操作記錄").size(14.0).strong());
                if ui.small_button(if self.show_log { "收起" } else { "展開" }).clicked() {
                    self.show_log = !self.show_log;
                }
                if ui.small_button("清除").clicked() { self.log_lines.clear(); }
                if let Some((message, is_error)) = self.toast.clone() {
                    ui.label(RichText::new(message).color(if is_error { RED } else { ACCENT }));
                    if ui.small_button("✕").clicked() { self.toast = None; }
                }
            });
            if self.show_log {
                egui::ScrollArea::vertical().stick_to_bottom(true).show(ui, |ui| {
                    for line in &self.log_lines {
                        ui.label(RichText::new(line).small().color(GREY));
                    }
                });
            }
        });

        // Accounts on the left, cloud browser on the right.
        egui::SidePanel::left("accounts").resizable(true).default_width(340.0).show(ctx, |ui| {
            ui.label(RichText::new("我的磁碟").size(17.0).strong());
            ui.label(RichText::new("每個帳號就是一個磁碟機代號").small().color(GREY));
            ui.add_space(6.0);
            egui::ScrollArea::vertical().show(ui, |ui| {
                if accounts.is_empty() {
                    ui.label(RichText::new("還沒有帳號，按下方按鈕新增。").color(GREY));
                }
                for (account, status) in accounts.iter().zip(statuses.iter()) {
                    // Highlight the account the browser is showing.
                    let selected = self.browser_account == Some(account.id);
                    if selected {
                        egui::Frame::new()
                            .fill(CHIP_BG)
                            .stroke(egui::Stroke::new(1.0_f32, SELECTED_BG))
                            .corner_radius(12)
                            .show(ui, |ui| { self.account_card(ui, ctx, account, status.clone()); });
                    } else {
                        self.account_card(ui, ctx, account, status.clone());
                    }
                }
                let add = ui.add_sized([ui.available_width(), 38.0], egui::Button::new("＋ 新增 TeraBox 帳號").corner_radius(18));
                if add.clicked() {
                    self.dialog = Dialog::Add { label: format!("TeraBox Account {}", accounts.len() + 1), letter: self.free_letter() };
                }
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            self.browser_ui(ui, ctx, &accounts);
        });

        self.dialogs(ctx);
        // Repaint continuously only while something on screen is actually
        // moving (a spinner, a running operation, a mount in progress).
        // The old code repainted the whole window every 700 ms forever,
        // even idle or hidden — that is why the app always felt busy.
        let busy = self.browser_loading
            || self.op_busy.is_some()
            || statuses.iter().any(|s| matches!(s, MountStatus::Mounting))
            || self.quotas.lock().unwrap_or_else(|e| e.into_inner()).values().any(|q| matches!(q, QuotaState::Loading))
            || matches!(&self.dialog, Dialog::Cookie { busy: Some(_), .. });
        if busy {
            ctx.request_repaint_after(Duration::from_millis(300));
        }
    }
}
