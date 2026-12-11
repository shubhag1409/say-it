//! Lightweight Win32 Dashboard created on demand from SSD binary files and destroyed on close.

use crate::audio_dsp::{
    classify_mic_device, list_input_device_names, MicKind, SYSTEM_DEFAULT_MIC_TOKEN,
};
use crate::binary_store::{AppProfile, BinaryStore, DictationRecord, LearnedCorrection};
use crate::config::{AppConfig, GLOBAL_APP_ID};
use crate::ui::{WM_APP_DASH_DATA, WM_APP_MICS_READY, WM_APP_REFRESH_DASHBOARD};
use crate::win_context::{is_startup_enabled, set_startup_enabled};
use crate::word_predictor::{phonetic_code, tight_phonetic_code};
use std::sync::{Arc, Mutex};
use std::thread;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, CreateSolidBrush, DeleteObject, InvalidateRect, SetBkColor, SetTextColor, HBRUSH,
    HDC, HFONT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, INITCOMMONCONTROLSEX, ICC_LISTVIEW_CLASSES, ICC_TAB_CLASSES, LVCF_TEXT,
    LVCF_WIDTH, LVCOLUMNW, LVIF_TEXT, LVITEMW, LVM_DELETEALLITEMS, LVM_GETNEXTITEM,
    LVM_INSERTCOLUMNW, LVM_INSERTITEMW, LVM_SETBKCOLOR, LVM_SETITEMTEXTW, LVM_SETTEXTBKCOLOR,
    LVM_SETTEXTCOLOR, LVNI_SELECTED, LVS_REPORT, LVS_SHOWSELALWAYS, LVS_SINGLESEL, WC_LISTVIEWW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetDlgItem, GetWindowTextLengthW,
    GetWindowTextW, IsWindow, LoadCursorW, LoadIconW, PostMessageW, RegisterClassW, SendMessageW,
    SetForegroundWindow, SetWindowTextW, ShowWindow, BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX,
    BS_PUSHBUTTON, CB_ADDSTRING, CB_GETCURSEL, CB_RESETCONTENT, CB_SETCURSEL, CBS_DROPDOWNLIST,
    CS_HREDRAW, CS_VREDRAW, ES_AUTOHSCROLL, ES_MULTILINE, ES_WANTRETURN, IDC_ARROW, SW_RESTORE,
    SW_SHOW, WM_ACTIVATE, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_CTLCOLORBTN, WM_CTLCOLOREDIT,
    WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC, WM_DESTROY, WM_SETFONT, WNDCLASSW, WS_BORDER,
    WS_CHILD, WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

const SS_NOPREFIX_FLAG: u32 = 0x0080;
const WM_SETREDRAW_MSG: u32 = 0x000B;

const IDC_SANDBOX_EDIT: i32 = 201;
const IDC_SPOKEN_IN: i32 = 202;
const IDC_TARGET_IN: i32 = 203;
const IDC_ADD_RULE_BTN: i32 = 204;
const IDC_DEL_RULE_BTN: i32 = 205;
const IDC_DICT_LIST: i32 = 206;
const IDC_HIST_LIST: i32 = 207;
const IDC_MODEL_CB: i32 = 208;
const IDC_MIC_CB: i32 = 209;
const IDC_HOTKEY_CB: i32 = 210;
const IDC_CHK_STARTUP: i32 = 211;
const IDC_CHK_IDLE_PILL: i32 = 212;
const IDC_CHK_PUNCT: i32 = 213;
const IDC_CHK_FILLERS: i32 = 214;
const IDC_SAVE_SETTINGS_BTN: i32 = 215;
const IDC_STATS_LBL: i32 = 216;
const IDC_PROF_LIST: i32 = 217;

pub struct DashboardCallbacks {
    pub on_config_saved: Box<dyn Fn(AppConfig) + Send + Sync>,
    pub on_reload_model: Box<dyn Fn() + Send + Sync>,
}

struct DashSnapshot {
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
    main_hwnd: HWND,
    store: Arc<BinaryStore>,
    config: Mutex<AppConfig>,
    callbacks: DashboardCallbacks,
    font: HFONT,
    bg_brush: HBRUSH,
    edit_brush: HBRUSH,
    rule_ids: Mutex<Vec<u64>>,
    mic_names: Mutex<Vec<Option<String>>>,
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
    main_hwnd: HWND,
    store: Arc<BinaryStore>,
}

impl DashboardManager {
    pub fn new(main_hwnd: HWND, store: Arc<BinaryStore>) -> Self {
        unsafe {
            let ic = INITCOMMONCONTROLSEX {
                dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_LISTVIEW_CLASSES | ICC_TAB_CLASSES,
            };
            let _ = InitCommonControlsEx(&ic);
        }
        Self { main_hwnd, store }
    }

    pub fn open_or_focus(
        &self,
        cfg: AppConfig,
        on_config_saved: impl Fn(AppConfig) + Send + Sync + 'static,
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
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cls = HSTRING::from("WisprByteDashboardClass");
            let bg_brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x00170F0B));
            let edit_brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x0022150F));
            let font = CreateFontW(
                16, 0, 0, 0, 400, 0, 0, 0, 0, 0, 0, 5, 0,
                &HSTRING::from("Segoe UI"),
            );
            let icon = LoadIconW(hinst, PCWSTR(1 as *const u16)).unwrap_or_default();
            let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();

            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(dash_wnd_proc),
                hInstance: hinst.into(),
                hIcon: icon,
                hCursor: cursor,
                hbrBackground: bg_brush,
                lpszClassName: PCWSTR(cls.as_ptr()),
                ..Default::default()
            };
            RegisterClassW(&wc);

            let ctx = Arc::new(DashContext {
                hwnd: Mutex::new(HWND::default()),
                main_hwnd: self.main_hwnd,
                store: Arc::clone(&self.store),
                config: Mutex::new(cfg),
                callbacks: DashboardCallbacks {
                    on_config_saved: Box::new(on_config_saved),
                    on_reload_model: Box::new(on_reload_model),
                },
                font,
                bg_brush,
                edit_brush,
                rule_ids: Mutex::new(Vec::new()),
                mic_names: Mutex::new(vec![None]),
                pending_snapshot: Mutex::new(None),
                pending_mics: Mutex::new(None),
            });
            *DASH_CTX.lock().unwrap() = Some(Arc::clone(&ctx));

            let title = HSTRING::from("Wispr Byte — Native Rust Adaptive Dictation (SSD Binary Vault)");
            let hwnd = CreateWindowExW(
                Default::default(),
                &cls,
                &title,
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                120,
                80,
                1000,
                720,
                None,
                None,
                hinst,
                None,
            )
            .unwrap_or_default();

            let dark: BOOL = BOOL(1);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark as *const _ as *const _,
                std::mem::size_of::<BOOL>() as u32,
            );

            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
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

fn trigger_async_refresh(ctx: &Arc<DashContext>) {
    let ctx_c = Arc::clone(ctx);
    thread::spawn(move || {
        let hwnd = current_dash_hwnd(&ctx_c);
        if hwnd.0.is_null() {
            return;
        }
        let corrs = ctx_c.store.get_corrections(None);
        let profs = ctx_c.store.list_app_profiles();
        let (hist, total_hist, avg_ms) = ctx_c.store.read_history_for_dashboard(60);
        let (rl_arms, rl_rewards, rl_penalties) = ctx_c.store.read_policy_summary();
        if let Ok(mut pending) = ctx_c.pending_snapshot.lock() {
            *pending = Some(DashSnapshot {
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

unsafe extern "system" fn dash_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            if let Some(ctx) = current_dash_ctx() {
                *ctx.hwnd.lock().unwrap() = hwnd;
                build_controls(hwnd, &ctx);
                trigger_async_refresh(&ctx);
                trigger_async_mics(&ctx);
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
        WM_APP_DASH_DATA => {
            if let Some(ctx) = current_dash_ctx() {
                let snap = ctx.pending_snapshot.lock().ok().and_then(|mut g| g.take());
                if let Some(snap) = snap {
                    apply_snapshot_to_controls(hwnd, &ctx, snap);
                }
            }
            LRESULT(0)
        }
        WM_APP_MICS_READY => {
            if let Some(ctx) = current_dash_ctx() {
                let mics = ctx.pending_mics.lock().ok().and_then(|mut g| g.take());
                if let Some(mics) = mics {
                    populate_mic_combo(hwnd, &ctx, mics);
                }
            }
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            if let Some(ctx) = current_dash_ctx() {
                let hdc = HDC(wparam.0 as _);
                SetTextColor(hdc, windows::Win32::Foundation::COLORREF(0x00F0E8E2));
                SetBkColor(hdc, windows::Win32::Foundation::COLORREF(0x00170F0B));
                return LRESULT(ctx.bg_brush.0 as isize);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            if let Some(ctx) = current_dash_ctx() {
                let hdc = HDC(wparam.0 as _);
                SetTextColor(hdc, windows::Win32::Foundation::COLORREF(0x00F9F5F1));
                SetBkColor(hdc, windows::Win32::Foundation::COLORREF(0x0022150F));
                return LRESULT(ctx.edit_brush.0 as isize);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_COMMAND => {
            let cid = (wparam.0 & 0xFFFF) as i32;
            if let Some(ctx) = current_dash_ctx() {
                match cid {
                    IDC_ADD_RULE_BTN => {
                        let spoken = read_control_text(hwnd, IDC_SPOKEN_IN);
                        let target = read_control_text(hwnd, IDC_TARGET_IN);
                        let sp = spoken.trim().to_string();
                        let tg = target.trim().to_string();
                        if !sp.is_empty() && !tg.is_empty() {
                            set_control_text(hwnd, IDC_SPOKEN_IN, "");
                            set_control_text(hwnd, IDC_TARGET_IN, "");
                            let ctx_c = Arc::clone(&ctx);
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
                    IDC_DEL_RULE_BTN => {
                        if let Ok(list) = GetDlgItem(hwnd, IDC_DICT_LIST) {
                            let sel = SendMessageW(
                                list,
                                LVM_GETNEXTITEM,
                                WPARAM(usize::MAX),
                                LPARAM(LVNI_SELECTED as isize),
                            )
                            .0;
                            if sel >= 0 {
                                let id_opt = ctx
                                    .rule_ids
                                    .lock()
                                    .ok()
                                    .and_then(|ids| ids.get(sel as usize).copied());
                                if let Some(id) = id_opt {
                                    let ctx_c = Arc::clone(&ctx);
                                    thread::spawn(move || {
                                        ctx_c.store.delete_correction(id);
                                        trigger_async_refresh(&ctx_c);
                                    });
                                }
                            }
                        }
                    }
                    IDC_SAVE_SETTINGS_BTN => {
                        apply_and_save_settings(hwnd, &ctx);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            if let Some(ctx) = current_dash_ctx() {
                *ctx.hwnd.lock().unwrap() = HWND::default();
            }
            // Destroy window completely on close so zero Dashboard UI handles/memory stay in RAM!
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let taken = DASH_CTX.lock().ok().and_then(|mut g| g.take());
            if let Some(ctx) = taken {
                *ctx.hwnd.lock().unwrap() = HWND::default();
                let _ = DeleteObject(ctx.font);
                let _ = DeleteObject(ctx.bg_brush);
                let _ = DeleteObject(ctx.edit_brush);
                let _ = &ctx.main_hwnd;
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn mk_ctrl(
    parent: HWND,
    class: &str,
    text: &str,
    style: u32,
    ex_style: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: i32,
    font: HFONT,
) -> HWND {
    let hinst = GetModuleHandleW(None).unwrap_or_default();
    let cls_h = HSTRING::from(class);
    let txt_h = HSTRING::from(text);
    let ctrl = CreateWindowExW(
        windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE(ex_style),
        &cls_h,
        &txt_h,
        windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(style),
        x,
        y,
        w,
        h,
        parent,
        windows::Win32::UI::WindowsAndMessaging::HMENU(id as _),
        hinst,
        None,
    )
    .unwrap_or_default();
    SendMessageW(ctrl, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    ctrl
}

unsafe fn build_controls(hwnd: HWND, ctx: &DashContext) {
    let f = ctx.font;
    let base_lbl = WS_CHILD.0 | WS_VISIBLE.0;
    let noprefix_lbl = base_lbl | SS_NOPREFIX_FLAG;

    mk_ctrl(hwnd, "STATIC", "Wispr Byte (Native Rust · Encrypted SSD Storage)", noprefix_lbl, 0, 16, 12, 540, 22, 0, f);
    mk_ctrl(hwnd, "STATIC", "Loading stats from encrypted SSD...", noprefix_lbl, 0, 16, 36, 950, 20, IDC_STATS_LBL, f);

    // Sandbox
    mk_ctrl(hwnd, "STATIC", "Live Dictation & Auto-Learning Sandbox (Hold Ctrl + Alt, speak, release, then edit any word):", noprefix_lbl, 0, 16, 66, 940, 20, 0, f);
    mk_ctrl(
        hwnd,
        "EDIT",
        "",
        base_lbl | WS_BORDER.0 | WS_TABSTOP.0 | WS_VSCROLL.0 | ES_MULTILINE as u32 | ES_WANTRETURN as u32,
        0,
        16,
        90,
        950,
        78,
        IDC_SANDBOX_EDIT,
        f,
    );

    // Dictionary Rules
    mk_ctrl(hwnd, "STATIC", "Learned Corrections (stored in corrections.bin on SSD):", noprefix_lbl, 0, 16, 180, 440, 20, 0, f);
    mk_ctrl(hwnd, "EDIT", "", base_lbl | WS_BORDER.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32, 0, 16, 204, 160, 26, IDC_SPOKEN_IN, f);
    mk_ctrl(hwnd, "EDIT", "", base_lbl | WS_BORDER.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32, 0, 184, 204, 160, 26, IDC_TARGET_IN, f);
    mk_ctrl(hwnd, "BUTTON", "Add Rule", base_lbl | WS_TABSTOP.0 | BS_PUSHBUTTON as u32, 0, 352, 204, 90, 26, IDC_ADD_RULE_BTN, f);
    mk_ctrl(hwnd, "BUTTON", "Delete", base_lbl | WS_TABSTOP.0 | BS_PUSHBUTTON as u32, 0, 448, 204, 72, 26, IDC_DEL_RULE_BTN, f);

    let dict_lv = mk_ctrl(
        hwnd,
        &WC_LISTVIEWW.to_string().unwrap_or_else(|_| "SysListView32".to_string()),
        "",
        base_lbl | WS_BORDER.0 | LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS,
        0,
        16,
        238,
        504,
        195,
        IDC_DICT_LIST,
        f,
    );
    style_listview(dict_lv, &[("Spoken", 120), ("Preferred", 140), ("UI Scope", 140), ("Hits", 80)]);

    // Per-UI Profiles
    mk_ctrl(hwnd, "STATIC", "Per-UI Profiles (profiles.bin):", noprefix_lbl, 0, 536, 180, 420, 20, 0, f);
    let prof_lv = mk_ctrl(
        hwnd,
        "SysListView32",
        "",
        base_lbl | WS_BORDER.0 | LVS_REPORT | LVS_SINGLESEL,
        0,
        536,
        204,
        430,
        229,
        IDC_PROF_LIST,
        f,
    );
    style_listview(prof_lv, &[("Interface", 170), ("Category", 90), ("Dicts", 70), ("Fixes", 70)]);

    // History from SSD
    mk_ctrl(hwnd, "STATIC", "Recent Dictation History (streamed from encrypted history.bin on SSD, not held in RAM):", noprefix_lbl, 0, 16, 444, 620, 20, 0, f);
    let hist_lv = mk_ctrl(
        hwnd,
        "SysListView32",
        "",
        base_lbl | WS_BORDER.0 | LVS_REPORT | LVS_SINGLESEL,
        0,
        16,
        468,
        504,
        195,
        IDC_HIST_LIST,
        f,
    );
    style_listview(hist_lv, &[("Interface", 110), ("Typed Text", 215), ("Auto-Learned", 115), ("ms", 55)]);

    // Settings
    let cfg = ctx.config.lock().unwrap().clone();
    mk_ctrl(hwnd, "STATIC", "Settings (config.bin):", noprefix_lbl, 0, 536, 444, 300, 20, 0, f);
    mk_ctrl(hwnd, "STATIC", "Model:", noprefix_lbl, 0, 536, 472, 70, 22, 0, f);
    let model_cb = mk_ctrl(hwnd, "COMBOBOX", "", base_lbl | WS_TABSTOP.0 | CBS_DROPDOWNLIST as u32, 0, 610, 468, 356, 140, IDC_MODEL_CB, f);
    for label in [
        "medium_streaming (Highest Quiet Accuracy)",
        "small_streaming (Balanced Speed)",
        "tiny_streaming (Lowest RAM & Fastest)",
    ] {
        let h = HSTRING::from(label);
        SendMessageW(model_cb, CB_ADDSTRING, WPARAM(0), LPARAM(h.as_ptr() as isize));
    }
    let m_idx = match cfg.model_arch.as_str() {
        "small_streaming" => 1,
        "tiny_streaming" => 2,
        _ => 0,
    };
    SendMessageW(model_cb, CB_SETCURSEL, WPARAM(m_idx), LPARAM(0));

    mk_ctrl(hwnd, "STATIC", "Mic:", noprefix_lbl, 0, 536, 504, 70, 22, 0, f);
    let mic_cb = mk_ctrl(hwnd, "COMBOBOX", "", base_lbl | WS_TABSTOP.0 | CBS_DROPDOWNLIST as u32, 0, 610, 500, 356, 160, IDC_MIC_CB, f);
    SendMessageW(mic_cb, CB_RESETCONTENT, WPARAM(0), LPARAM(0));
    let auto_mic = HSTRING::from("Auto (Prefer Bluetooth / Headset Mic)");
    let sys_mic = HSTRING::from("Windows System Default Microphone");
    SendMessageW(mic_cb, CB_ADDSTRING, WPARAM(0), LPARAM(auto_mic.as_ptr() as isize));
    SendMessageW(mic_cb, CB_ADDSTRING, WPARAM(0), LPARAM(sys_mic.as_ptr() as isize));
    let mut mic_list = vec![None, Some(SYSTEM_DEFAULT_MIC_TOKEN.to_string())];
    let sel_idx = if let Some(ref cur_mic) = cfg.input_device_name {
        if cur_mic == SYSTEM_DEFAULT_MIC_TOKEN {
            1
        } else {
            let label = format_mic_display_name(cur_mic);
            let h = HSTRING::from(label.as_str());
            SendMessageW(mic_cb, CB_ADDSTRING, WPARAM(0), LPARAM(h.as_ptr() as isize));
            mic_list.push(Some(cur_mic.clone()));
            2
        }
    } else {
        0
    };
    SendMessageW(mic_cb, CB_SETCURSEL, WPARAM(sel_idx), LPARAM(0));
    *ctx.mic_names.lock().unwrap() = mic_list;

    mk_ctrl(hwnd, "STATIC", "Hotkey:", noprefix_lbl, 0, 536, 536, 70, 22, 0, f);
    let hk_cb = mk_ctrl(hwnd, "COMBOBOX", "", base_lbl | WS_TABSTOP.0 | CBS_DROPDOWNLIST as u32, 0, 610, 532, 356, 140, IDC_HOTKEY_CB, f);
    for label in ["Ctrl + Alt", "Ctrl + Win", "Ctrl + Space", "Right Alt", "F8"] {
        let h = HSTRING::from(label);
        SendMessageW(hk_cb, CB_ADDSTRING, WPARAM(0), LPARAM(h.as_ptr() as isize));
    }
    let hk_idx = match cfg.hotkey_mode.as_str() {
        "ctrl_win" => 1,
        "ctrl_space" => 2,
        "right_alt" => 3,
        "f8" => 4,
        _ => 0,
    };
    SendMessageW(hk_cb, CB_SETCURSEL, WPARAM(hk_idx), LPARAM(0));

    let chk_punct = mk_ctrl(hwnd, "BUTTON", "Auto-punctuate && format points", base_lbl | WS_TABSTOP.0 | BS_AUTOCHECKBOX as u32, 0, 536, 566, 250, 22, IDC_CHK_PUNCT, f);
    SendMessageW(chk_punct, BM_SETCHECK, WPARAM(if cfg.smart_punctuation { 1 } else { 0 }), LPARAM(0));

    let chk_fill = mk_ctrl(hwnd, "BUTTON", "Remove fillers (um, uh)", base_lbl | WS_TABSTOP.0 | BS_AUTOCHECKBOX as u32, 0, 790, 566, 180, 22, IDC_CHK_FILLERS, f);
    SendMessageW(chk_fill, BM_SETCHECK, WPARAM(if cfg.remove_fillers { 1 } else { 0 }), LPARAM(0));

    let chk_pill = mk_ctrl(hwnd, "BUTTON", "Show idle bottom pill", base_lbl | WS_TABSTOP.0 | BS_AUTOCHECKBOX as u32, 0, 536, 592, 200, 22, IDC_CHK_IDLE_PILL, f);
    SendMessageW(chk_pill, BM_SETCHECK, WPARAM(if cfg.show_overlay_when_idle { 1 } else { 0 }), LPARAM(0));

    let chk_boot = mk_ctrl(hwnd, "BUTTON", "Run at Windows startup", base_lbl | WS_TABSTOP.0 | BS_AUTOCHECKBOX as u32, 0, 790, 592, 180, 22, IDC_CHK_STARTUP, f);
    SendMessageW(chk_boot, BM_SETCHECK, WPARAM(if cfg.run_at_startup || is_startup_enabled() { 1 } else { 0 }), LPARAM(0));

    mk_ctrl(hwnd, "BUTTON", "Save && Apply Settings", base_lbl | WS_TABSTOP.0 | BS_PUSHBUTTON as u32, 0, 770, 626, 196, 32, IDC_SAVE_SETTINGS_BTN, f);
    let _ = RECT::default();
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

unsafe fn populate_mic_combo(hwnd: HWND, ctx: &DashContext, devices: Vec<String>) {
    let Ok(mic_cb) = GetDlgItem(hwnd, IDC_MIC_CB) else {
        return;
    };
    let cfg_mic = ctx.config.lock().ok().and_then(|c| c.input_device_name.clone());
    SendMessageW(mic_cb, CB_RESETCONTENT, WPARAM(0), LPARAM(0));
    let auto_mic = HSTRING::from("Auto (Prefer Bluetooth / Headset Mic)");
    let sys_mic = HSTRING::from("Windows System Default Microphone");
    SendMessageW(mic_cb, CB_ADDSTRING, WPARAM(0), LPARAM(auto_mic.as_ptr() as isize));
    SendMessageW(mic_cb, CB_ADDSTRING, WPARAM(0), LPARAM(sys_mic.as_ptr() as isize));
    let mut mic_list = vec![None, Some(SYSTEM_DEFAULT_MIC_TOKEN.to_string())];
    for name in devices {
        let disp = format_mic_display_name(&name);
        let h = HSTRING::from(disp.as_str());
        SendMessageW(mic_cb, CB_ADDSTRING, WPARAM(0), LPARAM(h.as_ptr() as isize));
        mic_list.push(Some(name));
    }
    if let Some(ref saved) = cfg_mic {
        if saved != SYSTEM_DEFAULT_MIC_TOKEN
            && !mic_list.iter().any(|x| x.as_deref() == Some(saved.as_str()))
        {
            let disp = format!("[Offline] {saved}");
            let h = HSTRING::from(disp.as_str());
            SendMessageW(mic_cb, CB_ADDSTRING, WPARAM(0), LPARAM(h.as_ptr() as isize));
            mic_list.push(Some(saved.clone()));
        }
    }
    let sel_mic = cfg_mic
        .as_ref()
        .and_then(|n| mic_list.iter().position(|x| x.as_deref() == Some(n.as_str())))
        .unwrap_or(0);
    *ctx.mic_names.lock().unwrap() = mic_list;
    SendMessageW(mic_cb, CB_SETCURSEL, WPARAM(sel_mic), LPARAM(0));
}

unsafe fn style_listview(lv: HWND, cols: &[(&str, i32)]) {
    SendMessageW(lv, LVM_SETBKCOLOR, WPARAM(0), LPARAM(0x00170F0B));
    SendMessageW(lv, LVM_SETTEXTBKCOLOR, WPARAM(0), LPARAM(0x00170F0B));
    SendMessageW(lv, LVM_SETTEXTCOLOR, WPARAM(0), LPARAM(0x00F0E8E2));
    for (idx, (title, width)) in cols.iter().enumerate() {
        let mut wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let col = LVCOLUMNW {
            mask: LVCF_TEXT | LVCF_WIDTH,
            cx: *width,
            pszText: windows::core::PWSTR(wide.as_mut_ptr()),
            ..Default::default()
        };
        SendMessageW(lv, LVM_INSERTCOLUMNW, WPARAM(idx), LPARAM(&col as *const _ as isize));
    }
}

unsafe fn set_lv_cell(lv: HWND, row: i32, col: i32, text: &str) {
    let mut wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let item = LVITEMW {
        mask: LVIF_TEXT,
        iItem: row,
        iSubItem: col,
        pszText: windows::core::PWSTR(wide.as_mut_ptr()),
        ..Default::default()
    };
    if col == 0 {
        SendMessageW(lv, LVM_INSERTITEMW, WPARAM(0), LPARAM(&item as *const _ as isize));
    } else {
        SendMessageW(lv, LVM_SETITEMTEXTW, WPARAM(row as usize), LPARAM(&item as *const _ as isize));
    }
}

fn apply_snapshot_to_controls(hwnd: HWND, ctx: &DashContext, snap: DashSnapshot) {
    unsafe {
        if hwnd.0.is_null() || !IsWindow(hwnd).as_bool() {
            return;
        }
        let stats_txt = format!(
            "SSD Dictations: {}  |  Rules: {}  |  UIs: {}  |  Avg: {:.0}ms  |  RL Arms: {} (+{:.0}/-{:.0})  |  {}",
            snap.total_hist,
            snap.corrs.len(),
            snap.profs.len(),
            snap.avg_ms,
            snap.rl_arms,
            snap.rl_rewards,
            snap.rl_penalties,
            ctx.store.paths.data_dir.display()
        );
        set_control_text(hwnd, IDC_STATS_LBL, &stats_txt);

        if let Ok(dict_lv) = GetDlgItem(hwnd, IDC_DICT_LIST) {
            SendMessageW(dict_lv, WM_SETREDRAW_MSG, WPARAM(0), LPARAM(0));
            SendMessageW(dict_lv, LVM_DELETEALLITEMS, WPARAM(0), LPARAM(0));
            let mut ids = Vec::with_capacity(snap.corrs.len());
            for (r, c) in snap.corrs.iter().enumerate() {
                ids.push(c.id);
                let scope = if c.app_id == GLOBAL_APP_ID { "Global" } else { &c.app_id };
                set_lv_cell(dict_lv, r as i32, 0, &c.spoken_norm);
                set_lv_cell(dict_lv, r as i32, 1, &c.target_text);
                set_lv_cell(dict_lv, r as i32, 2, scope);
                set_lv_cell(dict_lv, r as i32, 3, &format!("{} / {}", c.learn_count, c.use_count));
            }
            *ctx.rule_ids.lock().unwrap() = ids;
            SendMessageW(dict_lv, WM_SETREDRAW_MSG, WPARAM(1), LPARAM(0));
            let _ = InvalidateRect(dict_lv, None, true);
        }

        if let Ok(prof_lv) = GetDlgItem(hwnd, IDC_PROF_LIST) {
            SendMessageW(prof_lv, WM_SETREDRAW_MSG, WPARAM(0), LPARAM(0));
            SendMessageW(prof_lv, LVM_DELETEALLITEMS, WPARAM(0), LPARAM(0));
            for (r, p) in snap.profs.iter().enumerate() {
                set_lv_cell(prof_lv, r as i32, 0, &p.display_name);
                set_lv_cell(prof_lv, r as i32, 1, &p.category);
                set_lv_cell(prof_lv, r as i32, 2, &p.dictation_count.to_string());
                set_lv_cell(prof_lv, r as i32, 3, &p.correction_count.to_string());
            }
            SendMessageW(prof_lv, WM_SETREDRAW_MSG, WPARAM(1), LPARAM(0));
            let _ = InvalidateRect(prof_lv, None, true);
        }

        if let Ok(hist_lv) = GetDlgItem(hwnd, IDC_HIST_LIST) {
            SendMessageW(hist_lv, WM_SETREDRAW_MSG, WPARAM(0), LPARAM(0));
            SendMessageW(hist_lv, LVM_DELETEALLITEMS, WPARAM(0), LPARAM(0));
            for (r, h) in snap.hist.iter().enumerate() {
                set_lv_cell(hist_lv, r as i32, 0, &h.app_id);
                set_lv_cell(hist_lv, r as i32, 1, &h.final_text);
                set_lv_cell(
                    hist_lv,
                    r as i32,
                    2,
                    if h.correction_learned.is_empty() { "—" } else { &h.correction_learned },
                );
                set_lv_cell(hist_lv, r as i32, 3, &format!("{:.0}", h.inference_ms));
            }
            SendMessageW(hist_lv, WM_SETREDRAW_MSG, WPARAM(1), LPARAM(0));
            let _ = InvalidateRect(hist_lv, None, true);
        }
    }
}

unsafe fn apply_and_save_settings(hwnd: HWND, ctx: &DashContext) {
    let mut cfg = ctx.config.lock().unwrap().clone();
    let old_model = cfg.model_arch.clone();

    if let Ok(m_cb) = windows::Win32::UI::WindowsAndMessaging::GetDlgItem(hwnd, IDC_MODEL_CB) {
        let idx = SendMessageW(m_cb, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
        cfg.model_arch = match idx {
            1 => "small_streaming".to_string(),
            2 => "tiny_streaming".to_string(),
            _ => "medium_streaming".to_string(),
        };
    }
    if let Ok(mic_cb) = windows::Win32::UI::WindowsAndMessaging::GetDlgItem(hwnd, IDC_MIC_CB) {
        let idx = SendMessageW(mic_cb, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0 as usize;
        let names = ctx.mic_names.lock().unwrap();
        cfg.input_device_name = names.get(idx).cloned().flatten();
    }
    if let Ok(hk_cb) = windows::Win32::UI::WindowsAndMessaging::GetDlgItem(hwnd, IDC_HOTKEY_CB) {
        let idx = SendMessageW(hk_cb, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
        cfg.hotkey_mode = match idx {
            1 => "ctrl_win".to_string(),
            2 => "ctrl_space".to_string(),
            3 => "right_alt".to_string(),
            4 => "f8".to_string(),
            _ => "ctrl_alt".to_string(),
        };
    }

    let is_checked = |id: i32| -> bool {
        windows::Win32::UI::WindowsAndMessaging::GetDlgItem(hwnd, id)
            .map(|h| SendMessageW(h, BM_GETCHECK, WPARAM(0), LPARAM(0)).0 == 1)
            .unwrap_or(false)
    };
    cfg.smart_punctuation = is_checked(IDC_CHK_PUNCT);
    cfg.remove_fillers = is_checked(IDC_CHK_FILLERS);
    cfg.show_overlay_when_idle = is_checked(IDC_CHK_IDLE_PILL);
    cfg.run_at_startup = is_checked(IDC_CHK_STARTUP);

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

unsafe fn read_control_text(hwnd: HWND, id: i32) -> String {
    let Ok(ctrl) = windows::Win32::UI::WindowsAndMessaging::GetDlgItem(hwnd, id) else {
        return String::new();
    };
    let len = GetWindowTextLengthW(ctrl);
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 2];
    let n = GetWindowTextW(ctrl, &mut buf);
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

unsafe fn set_control_text(hwnd: HWND, id: i32, text: &str) {
    if let Ok(ctrl) = windows::Win32::UI::WindowsAndMessaging::GetDlgItem(hwnd, id) {
        let h = HSTRING::from(text);
        let _ = SetWindowTextW(ctrl, &h);
    }
}
