//! On-demand WebView2 Dashboard replicating SayIt1's React UI and destroyed completely on close
//! so background memory returns to ~2-5 MB while idle.

use crate::audio_dsp::{
    classify_mic_device, list_input_device_names, MicKind, SYSTEM_DEFAULT_MIC_TOKEN,
};
use crate::binary_store::{AppProfile, BinaryStore, DictationRecord, LearnedCorrection};
use crate::config::{AppConfig, UiAppearanceConfig, GLOBAL_APP_ID};
use crate::ui::{WM_APP_DASH_DATA, WM_APP_MICS_READY, WM_APP_REFRESH_DASHBOARD};
use crate::win_context::set_startup_enabled;
use crate::word_predictor::{phonetic_code, tight_phonetic_code};
use serde::Deserialize;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::thread;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2, ICoreWebView2Controller,
};
use webview2_com::{
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    NavigationCompletedEventHandler, WebMessageReceivedEventHandler,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{SetProcessWorkingSetSizeEx, SETPROCESSWORKINGSETSIZEEX_FLAGS};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::System::WinRT::EventRegistrationToken;
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetSystemMetrics, IsWindow,
    IsZoomed, LoadCursorW, LoadIconW, PostMessageW, RegisterClassW, SendMessageW,
    SetForegroundWindow, ShowWindow, CS_HREDRAW, CS_VREDRAW, HTCAPTION, IDC_ARROW, MINMAXINFO,
    NCCALCSIZE_PARAMS, SM_CXSCREEN, SM_CYSCREEN, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW,
    WM_ACTIVATE, WM_CLOSE, WM_DESTROY, WM_GETMINMAXINFO, WM_NCCALCSIZE, WM_NCLBUTTONDOWN,
    WM_SIZE, WNDCLASSW, WS_CLIPCHILDREN, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU,
    WS_THICKFRAME,
};

const DASH_HTML_TEMPLATE: &str = include_str!("dashboard.html");
const ICON_48_PNG: &[u8] = include_bytes!("../../assets/ico-frame-48x48.png");
const ICON_128_PNG: &[u8] = include_bytes!("../../assets/icon-128.png");

const DASH_INIT_W: i32 = 1120;
const DASH_INIT_H: i32 = 768;
const DASH_MIN_W: i32 = 800;
const DASH_MIN_H: i32 = 600;

pub struct DashboardCallbacks {
    pub on_config_saved: Box<dyn Fn(AppConfig) + Send + Sync>,
    pub on_appearance_saved: Box<dyn Fn(UiAppearanceConfig) + Send + Sync>,
    pub on_reload_model: Box<dyn Fn() + Send + Sync>,
}

struct DashSnapshot {
    cfg: AppConfig,
    appearance: UiAppearanceConfig,
    corrs: Vec<LearnedCorrection>,
    profs: Vec<AppProfile>,
    hist: Vec<DictationRecord>,
    total_hist: usize,
    avg_ms: f32,
    rl_arms: usize,
    rl_rewards: f32,
    rl_penalties: f32,
}

struct DashContext {
    hwnd: Mutex<HWND>,
    store: Arc<BinaryStore>,
    config: Mutex<AppConfig>,
    appearance: Mutex<UiAppearanceConfig>,
    callbacks: DashboardCallbacks,
    controller: Mutex<Option<ICoreWebView2Controller>>,
    webview: Mutex<Option<ICoreWebView2>>,
    nav_ready: Mutex<bool>,
    pending_snapshot: Mutex<Option<DashSnapshot>>,
    pending_mics: Mutex<Option<Vec<String>>>,
}

unsafe impl Send for DashContext {}
unsafe impl Sync for DashContext {}

static DASH_CTX: Mutex<Option<Arc<DashContext>>> = Mutex::new(None);

fn current_dash_ctx() -> Option<Arc<DashContext>> {
    DASH_CTX.lock().ok().and_then(|g| g.clone())
}

fn current_dash_hwnd(ctx: &DashContext) -> HWND {
    ctx.hwnd.lock().map(|g| *g).unwrap_or_default()
}

pub struct DashboardManager {
    _main_hwnd: HWND,
    store: Arc<BinaryStore>,
}

impl DashboardManager {
    pub fn new(main_hwnd: HWND, store: Arc<BinaryStore>) -> Self {
        Self {
            _main_hwnd: main_hwnd,
            store,
        }
    }

    pub fn open_or_focus(
        &self,
        cfg: AppConfig,
        appearance: UiAppearanceConfig,
        on_config_saved: impl Fn(AppConfig) + Send + Sync + 'static,
        on_appearance_saved: impl Fn(UiAppearanceConfig) + Send + Sync + 'static,
        on_reload_model: impl Fn() + Send + Sync + 'static,
    ) {
        if let Some(ctx) = current_dash_ctx() {
            let hwnd = current_dash_hwnd(&ctx);
            if !hwnd.0.is_null() && unsafe { IsWindow(hwnd).as_bool() } {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    let _ = SetForegroundWindow(hwnd);
                }
                trigger_async_refresh(&ctx);
                trigger_async_mics(&ctx);
                return;
            }
        }

        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cls = HSTRING::from("SayItWebDashboardClass");
            let icon = LoadIconW(hinst, PCWSTR(1 as *const u16)).unwrap_or_default();
            let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();

            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(dash_wnd_proc),
                hInstance: hinst.into(),
                hIcon: icon,
                hCursor: cursor,
                lpszClassName: PCWSTR(cls.as_ptr()),
                ..Default::default()
            };
            RegisterClassW(&wc);

            let ctx = Arc::new(DashContext {
                hwnd: Mutex::new(HWND::default()),
                store: Arc::clone(&self.store),
                config: Mutex::new(cfg),
                appearance: Mutex::new(appearance),
                callbacks: DashboardCallbacks {
                    on_config_saved: Box::new(on_config_saved),
                    on_appearance_saved: Box::new(on_appearance_saved),
                    on_reload_model: Box::new(on_reload_model),
                },
                controller: Mutex::new(None),
                webview: Mutex::new(None),
                nav_ready: Mutex::new(false),
                pending_snapshot: Mutex::new(None),
                pending_mics: Mutex::new(None),
            });
            *DASH_CTX.lock().unwrap() = Some(Arc::clone(&ctx));

            let sw = GetSystemMetrics(SM_CXSCREEN);
            let sh = GetSystemMetrics(SM_CYSCREEN);
            let w = DASH_INIT_W.min((sw - 40).max(DASH_MIN_W));
            let h = DASH_INIT_H.min((sh - 60).max(DASH_MIN_H));
            let x = ((sw - w) / 2).max(16);
            let y = ((sh - h) / 2).max(16);

            let hwnd = CreateWindowExW(
                Default::default(),
                &cls,
                &HSTRING::from("SayIt"),
                WS_POPUP | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_SYSMENU | WS_CLIPCHILDREN,
                x,
                y,
                w,
                h,
                None,
                None,
                hinst,
                None,
            )
            .unwrap_or_default();

            if hwnd.0.is_null() {
                *DASH_CTX.lock().unwrap() = None;
                return;
            }
            *ctx.hwnd.lock().unwrap() = hwnd;

            let dark: BOOL = BOOL(1);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark as *const _ as *const _,
                std::mem::size_of::<BOOL>() as u32,
            );
            let corner = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner as *const _ as *const _,
                std::mem::size_of::<u32>() as u32,
            );

            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            init_webview2(hwnd, Arc::clone(&ctx));
        }
    }

    pub fn refresh_if_open(&self) {
        if let Some(ctx) = current_dash_ctx() {
            let hwnd = current_dash_hwnd(&ctx);
            if !hwnd.0.is_null() && unsafe { IsWindow(hwnd).as_bool() } {
                trigger_async_refresh(&ctx);
            }
        }
    }
}

unsafe fn init_webview2(_hwnd: HWND, ctx: Arc<DashContext>) {
    let wv_dir = ctx.store.paths.root.join("webview");
    let _ = std::fs::create_dir_all(&wv_dir);
    let user_data = HSTRING::from(wv_dir.to_string_lossy().as_ref());

    let ctx_env = Arc::clone(&ctx);
    let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |res, env_opt| {
            if res.is_err() {
                return Ok(());
            }
            let Some(env) = env_opt else {
                return Ok(());
            };
            let target_hwnd = current_dash_hwnd(&ctx_env);
            if target_hwnd.0.is_null() || !IsWindow(target_hwnd).as_bool() {
                return Ok(());
            }
            let ctx_ctrl = Arc::clone(&ctx_env);
            let ctrl_handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
                move |res2, ctrl_opt| {
                    if res2.is_err() {
                        return Ok(());
                    }
                    let Some(ctrl) = ctrl_opt else {
                        return Ok(());
                    };
                    let w_hwnd = current_dash_hwnd(&ctx_ctrl);
                    if w_hwnd.0.is_null() || !IsWindow(w_hwnd).as_bool() {
                        let _ = ctrl.Close();
                        return Ok(());
                    }

                    let mut rc = RECT::default();
                    let _ = GetClientRect(w_hwnd, &mut rc);
                    let _ = ctrl.SetBounds(rc);
                    let _ = ctrl.SetIsVisible(true);

                    if let Ok(webview) = ctrl.CoreWebView2() {
                        if let Ok(settings) = webview.Settings() {
                            let _ = settings.SetAreDefaultContextMenusEnabled(false);
                            let _ = settings.SetAreDevToolsEnabled(false);
                            let _ = settings.SetIsStatusBarEnabled(false);
                        }

                        let ctx_msg = Arc::clone(&ctx_ctrl);
                        let msg_handler = WebMessageReceivedEventHandler::create(Box::new(
                            move |_wv, args_opt| {
                                if let Some(args) = args_opt {
                                    let mut raw: PWSTR = PWSTR::null();
                                    if args.TryGetWebMessageAsString(&mut raw).is_ok() && !raw.is_null() {
                                        let txt = raw.to_string().unwrap_or_default();
                                        CoTaskMemFree(Some(raw.0 as *const _));
                                        handle_web_message(&ctx_msg, &txt);
                                    }
                                }
                                Ok(())
                            },
                        ));
                        let mut tok1 = EventRegistrationToken::default();
                        let _ = webview.add_WebMessageReceived(&msg_handler, &mut tok1);

                        let ctx_nav = Arc::clone(&ctx_ctrl);
                        let nav_handler = NavigationCompletedEventHandler::create(Box::new(
                            move |_wv, _args| {
                                *ctx_nav.nav_ready.lock().unwrap() = true;
                                flush_pending_to_webview(&ctx_nav);
                                Ok(())
                            },
                        ));
                        let mut tok2 = EventRegistrationToken::default();
                        let _ = webview.add_NavigationCompleted(&nav_handler, &mut tok2);

                        let html = build_embedded_html();
                        let _ = webview.NavigateToString(&HSTRING::from(html));
                        *ctx_ctrl.webview.lock().unwrap() = Some(webview);
                    }
                    *ctx_ctrl.controller.lock().unwrap() = Some(ctrl);
                    trigger_async_refresh(&ctx_ctrl);
                    trigger_async_mics(&ctx_ctrl);
                    Ok(())
                },
            ));
            let _ = env.CreateCoreWebView2Controller(target_hwnd, &ctrl_handler);
            Ok(())
        },
    ));

    let _ = CreateCoreWebView2EnvironmentWithOptions(
        PCWSTR::null(),
        &user_data,
        None,
        &env_handler,
    );
}

fn build_embedded_html() -> String {
    let icon48 = base64_encode(ICON_48_PNG);
    let icon128 = base64_encode(ICON_128_PNG);
    DASH_HTML_TEMPLATE
        .replace("__ICON_48__", &icon48)
        .replace("__ICON_128__", &icon128)
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = if chunk.len() > 1 { chunk[1] as usize } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as usize } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(n >> 18) & 63] as char);
        out.push(TABLE[(n >> 12) & 63] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[n & 63] as char } else { '=' });
    }
    out
}

#[derive(Deserialize)]
struct WebCmd {
    cmd: String,
    action: Option<String>,
    url: Option<String>,
    spoken: Option<String>,
    target: Option<String>,
    id: Option<u64>,
    config: Option<ConfigPatch>,
    appearance: Option<UiAppearanceConfig>,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
struct ConfigPatch {
    model_arch: String,
    input_device_name: Option<String>,
    hotkey_mode: String,
    smart_punctuation: bool,
    remove_fillers: bool,
    auto_learn_corrections: bool,
    restore_clipboard: bool,
    #[serde(default = "default_true")]
    sound_feedback: bool,
    show_overlay_when_idle: bool,
    run_at_startup: bool,
}

fn handle_web_message(ctx: &Arc<DashContext>, raw: &str) {
    let Ok(msg) = serde_json::from_str::<WebCmd>(raw) else {
        return;
    };
    let hwnd = current_dash_hwnd(ctx);
    match msg.cmd.as_str() {
        "ready" => {
            *ctx.nav_ready.lock().unwrap() = true;
            flush_pending_to_webview(ctx);
            trigger_async_refresh(ctx);
            trigger_async_mics(ctx);
        }
        "windowControl" => {
            if !hwnd.0.is_null() {
                unsafe {
                    match msg.action.as_deref() {
                        Some("minimize") => {
                            let _ = ShowWindow(hwnd, SW_MINIMIZE);
                        }
                        Some("maximize") => {
                            let _ = ShowWindow(
                                hwnd,
                                if IsZoomed(hwnd).as_bool() { SW_RESTORE } else { SW_MAXIMIZE },
                            );
                        }
                        Some("close") => {
                            let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                        }
                        _ => {}
                    }
                }
            }
        }
        "windowDrag" => {
            if !hwnd.0.is_null() {
                unsafe {
                    let _ = ReleaseCapture();
                    let _ = SendMessageW(hwnd, WM_NCLBUTTONDOWN, WPARAM(HTCAPTION as usize), LPARAM(0));
                }
            }
        }
        "openUrl" => {
            if let Some(u) = msg.url {
                if u.starts_with("https://github.com/shubhag1409/say-it") {
                    unsafe {
                        let _ = ShellExecuteW(
                            hwnd,
                            &HSTRING::from("open"),
                            &HSTRING::from(u.as_str()),
                            PCWSTR::null(),
                            PCWSTR::null(),
                            SW_SHOW,
                        );
                    }
                }
            }
        }
        "addRule" => {
            if let (Some(sp), Some(tg)) = (msg.spoken, msg.target) {
                let sp = sp.trim().to_string();
                let tg = tg.trim().to_string();
                if !sp.is_empty() && !tg.is_empty() {
                    let ctx_c = Arc::clone(ctx);
                    thread::spawn(move || {
                        ctx_c.store.upsert_correction(
                            &sp,
                            &tg,
                            &phonetic_code(&sp),
                            &tight_phonetic_code(&sp),
                            GLOBAL_APP_ID,
                            1.0,
                        );
                        trigger_async_refresh(&ctx_c);
                    });
                }
            }
        }
        "deleteRule" => {
            if let Some(id) = msg.id {
                let ctx_c = Arc::clone(ctx);
                thread::spawn(move || {
                    ctx_c.store.delete_correction(id);
                    trigger_async_refresh(&ctx_c);
                });
            }
        }
        "deleteHistory" => {
            if let Some(id) = msg.id {
                let ctx_c = Arc::clone(ctx);
                thread::spawn(move || {
                    ctx_c.store.delete_history(id);
                    trigger_async_refresh(&ctx_c);
                });
            }
        }
        "reloadModel" => {
            (ctx.callbacks.on_reload_model)();
        }
        "saveConfig" => {
            if let Some(p) = msg.config {
                let mut cfg = ctx.config.lock().unwrap().clone();
                let old_model = cfg.model_arch.clone();
                cfg.model_arch = p.model_arch;
                cfg.input_device_name = p.input_device_name;
                cfg.hotkey_mode = p.hotkey_mode;
                cfg.smart_punctuation = p.smart_punctuation;
                cfg.remove_fillers = p.remove_fillers;
                cfg.auto_learn_corrections = p.auto_learn_corrections;
                cfg.restore_clipboard = p.restore_clipboard;
                cfg.sound_feedback = p.sound_feedback;
                cfg.show_overlay_when_idle = p.show_overlay_when_idle;
                cfg.run_at_startup = p.run_at_startup;
                *ctx.config.lock().unwrap() = cfg.clone();

                let store_c = Arc::clone(&ctx.store);
                let cfg_disk = cfg.clone();
                thread::spawn(move || {
                    let _ = set_startup_enabled(cfg_disk.run_at_startup);
                    store_c.save_config(&cfg_disk);
                });
                (ctx.callbacks.on_config_saved)(cfg.clone());
                if cfg.model_arch != old_model {
                    (ctx.callbacks.on_reload_model)();
                }
            }
        }
        "saveAppearance" => {
            if let Some(app) = msg.appearance {
                *ctx.appearance.lock().unwrap() = app.clone();
                let store_c = Arc::clone(&ctx.store);
                let app_disk = app.clone();
                thread::spawn(move || {
                    store_c.save_appearance(&app_disk);
                });
                (ctx.callbacks.on_appearance_saved)(app);
            }
        }
        _ => {}
    }
}

fn trigger_async_refresh(ctx: &Arc<DashContext>) {
    let ctx_c = Arc::clone(ctx);
    thread::spawn(move || {
        let hwnd = current_dash_hwnd(&ctx_c);
        if hwnd.0.is_null() {
            return;
        }
        let cfg = ctx_c.config.lock().unwrap().clone();
        let appearance = ctx_c.appearance.lock().unwrap().clone();
        let corrs = ctx_c.store.get_corrections(None);
        let profs = ctx_c.store.list_app_profiles();
        let (hist, total_hist, avg_ms) = ctx_c.store.read_history_for_dashboard(2000);
        let (rl_arms, rl_rewards, rl_penalties) = ctx_c.store.read_policy_summary();
        if let Ok(mut pending) = ctx_c.pending_snapshot.lock() {
            *pending = Some(DashSnapshot {
                cfg,
                appearance,
                corrs,
                profs,
                hist,
                total_hist,
                avg_ms,
                rl_arms,
                rl_rewards,
                rl_penalties,
            });
        }
        let target = current_dash_hwnd(&ctx_c);
        if !target.0.is_null() {
            unsafe {
                let _ = PostMessageW(target, WM_APP_DASH_DATA, WPARAM(0), LPARAM(0));
            }
        }
    });
}

fn trigger_async_mics(ctx: &Arc<DashContext>) {
    let ctx_c = Arc::clone(ctx);
    thread::spawn(move || {
        let mics = list_input_device_names();
        if let Ok(mut pending) = ctx_c.pending_mics.lock() {
            *pending = Some(mics);
        }
        let target = current_dash_hwnd(&ctx_c);
        if !target.0.is_null() {
            unsafe {
                let _ = PostMessageW(target, WM_APP_MICS_READY, WPARAM(0), LPARAM(0));
            }
        }
    });
}

fn format_mic_display_name(raw_name: &str) -> String {
    match classify_mic_device(raw_name) {
        MicKind::Bluetooth => format!("[Bluetooth] {raw_name}"),
        MicKind::WiredHeadset => format!("[Headset] {raw_name}"),
        MicKind::LaptopBuiltIn => format!("[Laptop Mic] {raw_name}"),
        MicKind::VirtualLoopback => format!("[Virtual] {raw_name}"),
        MicKind::ExternalMic => format!("[External] {raw_name}"),
    }
}

fn flush_pending_to_webview(ctx: &DashContext) {
    if !*ctx.nav_ready.lock().unwrap() {
        return;
    }
    let wv_opt = ctx.webview.lock().ok().and_then(|g| g.clone());
    let Some(wv) = wv_opt else {
        return;
    };

    if let Some(snap) = ctx.pending_snapshot.lock().ok().and_then(|mut g| g.take()) {
        let payload = serde_json::json!({
            "config": {
                "model_arch": snap.cfg.model_arch,
                "input_device_name": snap.cfg.input_device_name,
                "hotkey_mode": snap.cfg.hotkey_mode,
                "smart_punctuation": snap.cfg.smart_punctuation,
                "remove_fillers": snap.cfg.remove_fillers,
                "auto_learn_corrections": snap.cfg.auto_learn_corrections,
                "restore_clipboard": snap.cfg.restore_clipboard,
                "sound_feedback": snap.cfg.sound_feedback,
                "show_overlay_when_idle": snap.cfg.show_overlay_when_idle,
                "run_at_startup": snap.cfg.run_at_startup,
            },
            "appearance": snap.appearance,
            "stats": {
                "total_hist": snap.total_hist,
                "avg_ms": snap.avg_ms,
                "rl_arms": snap.rl_arms,
                "rl_rewards": snap.rl_rewards,
                "rl_penalties": snap.rl_penalties,
                "data_dir": ctx.store.paths.data_dir.to_string_lossy(),
                "version": env!("CARGO_PKG_VERSION"),
            },
            "history": snap.hist,
            "corrections": snap.corrs,
            "profiles": snap.profs,
        });
        let js = format!("window.__SAYIT_PUSH__({});", payload);
        unsafe {
            let _ = wv.ExecuteScript(&HSTRING::from(js.as_str()), None);
        }
    }

    if let Some(devices) = ctx.pending_mics.lock().ok().and_then(|mut g| g.take()) {
        let saved = ctx.config.lock().ok().and_then(|c| c.input_device_name.clone());
        let mut opts = vec![
            serde_json::json!({"value": "__auto__", "label": "Auto (Prefer Bluetooth / Headset Mic)"}),
            serde_json::json!({"value": SYSTEM_DEFAULT_MIC_TOKEN, "label": "Windows System Default Microphone"}),
        ];
        for name in &devices {
            opts.push(serde_json::json!({"value": name, "label": format_mic_display_name(name)}));
        }
        if let Some(ref s) = saved {
            if s != SYSTEM_DEFAULT_MIC_TOKEN && !devices.iter().any(|d| d == s) {
                opts.push(serde_json::json!({"value": s, "label": format!("[Offline] {s}")}));
            }
        }
        let payload = serde_json::json!({ "mics": opts });
        let js = format!("window.__SAYIT_PUSH__({});", payload);
        unsafe {
            let _ = wv.ExecuteScript(&HSTRING::from(js.as_str()), None);
        }
    }
}

unsafe extern "system" fn dash_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCALCSIZE => {
            if wparam.0 != 0 {
                if IsZoomed(hwnd).as_bool() {
                    let params = &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS);
                    let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                    let mut mi = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    if GetMonitorInfoW(mon, &mut mi).as_bool() {
                        params.rgrc[0] = mi.rcWork;
                    }
                }
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_GETMINMAXINFO => {
            let mmi = &mut *(lparam.0 as *mut MINMAXINFO);
            mmi.ptMinTrackSize = POINT {
                x: DASH_MIN_W,
                y: DASH_MIN_H,
            };
            LRESULT(0)
        }
        WM_SIZE => {
            if let Some(ctx) = current_dash_ctx() {
                if let Some(ctrl) = ctx.controller.lock().ok().and_then(|g| g.clone()) {
                    let mut rc = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rc);
                    let _ = ctrl.SetBounds(rc);
                }
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) != 0 {
                if let Some(ctx) = current_dash_ctx() {
                    trigger_async_mics(&ctx);
                }
            }
            LRESULT(0)
        }
        WM_APP_REFRESH_DASHBOARD => {
            if let Some(ctx) = current_dash_ctx() {
                trigger_async_refresh(&ctx);
            }
            LRESULT(0)
        }
        WM_APP_DASH_DATA | WM_APP_MICS_READY => {
            if let Some(ctx) = current_dash_ctx() {
                flush_pending_to_webview(&ctx);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            if let Some(ctx) = current_dash_ctx() {
                *ctx.hwnd.lock().unwrap() = HWND::default();
                *ctx.nav_ready.lock().unwrap() = false;
                if let Some(ctrl) = ctx.controller.lock().unwrap().take() {
                    let _ = ctrl.Close();
                }
                *ctx.webview.lock().unwrap() = None;
            }
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let taken = DASH_CTX.lock().ok().and_then(|mut g| g.take());
            if let Some(ctx) = taken {
                *ctx.hwnd.lock().unwrap() = HWND::default();
                if let Some(ctrl) = ctx.controller.lock().unwrap().take() {
                    let _ = ctrl.Close();
                }
                *ctx.webview.lock().unwrap() = None;
            }
            let _ = SetProcessWorkingSetSizeEx(
                GetCurrentProcess(),
                usize::MAX,
                usize::MAX,
                SETPROCESSWORKINGSETSIZEEX_FLAGS(0),
            );
            let _ = ptr::NonNull::<u8>::dangling();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
