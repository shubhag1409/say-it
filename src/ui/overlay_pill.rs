//! Per-pixel translucent layered Win32 + GDI+ bottom capsule pill matching SayIt1's Overlay UI.

use crate::config::UiAppearanceConfig;
use crate::ui::WM_APP_OPEN_DASHBOARD;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW, GetDC,
    GetMonitorInfoW, MonitorFromPoint, ReleaseDC, SelectObject, SetBkMode, SetTextColor,
    AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS,
    DT_CENTER, DT_LEFT, DT_SINGLELINE, DT_VCENTER, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    TRANSPARENT,
};
use windows::Win32::Graphics::GdiPlus::{
    FillModeWinding, GdipAddPathArc, GdipClosePathFigure, GdipCreateFromHDC, GdipCreatePath,
    GdipCreatePen1, GdipCreateSolidFill, GdipDeleteBrush, GdipDeleteGraphics, GdipDeletePath,
    GdipDeletePen, GdipDrawPath, GdipFillEllipse, GdipFillPath, GdipGraphicsClear,
    GdipSetSmoothingMode, GdiplusShutdown, GdiplusStartup, GdiplusStartupInput, GpBrush,
    SmoothingModeHighQuality, Status as GpStatus, UnitPixel,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetCursorPos, KillTimer, LoadCursorW, PostMessageW,
    RegisterClassW, SetTimer, SetWindowPos, ShowWindow, UpdateLayeredWindow, CS_HREDRAW,
    CS_VREDRAW, HTCLIENT, HWND_TOPMOST, IDC_ARROW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_LBUTTONDOWN, WM_NCHITTEST, WM_TIMER,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

const INPUT_BARS: usize = 10;
const MAX_WAVE_BARS: usize = 24;
const PILL_ACTIVE_HEIGHT: f32 = 38.0;
const PILL_IDLE_WIDTH: f32 = 52.0;
const PILL_IDLE_HEIGHT: f32 = 14.0;
const TIMER_ANIM_ID: usize = 1;
const TIMER_TOAST_ID: usize = 2;
const MIN_VISIBLE_L: f32 = 0.62;
const ACHROMATIC_C: f32 = 0.02;

#[derive(Debug, Clone, PartialEq)]
pub enum PillMode {
    Idle,
    Startup,
    Listening { hands_free: bool },
    Processing,
    Learned(String),
    Loading(String),
    Error(String),
}

struct PillState {
    mode: PillMode,
    show_when_idle: bool,
    appearance: UiAppearanceConfig,
    bars: [f32; MAX_WAVE_BARS],
    target_bars: [f32; MAX_WAVE_BARS],
    started_at: Instant,
    processing_at: Instant,
    phase: f32,
    cur_w: f32,
    cur_h: f32,
    target_w: f32,
    target_h: f32,
    main_hwnd: HWND,
    pill_hwnd: HWND,
}

unsafe impl Send for PillState {}

pub struct OverlayPill {
    state: Arc<Mutex<PillState>>,
    gdip_token: usize,
}

static PILL_PTR_LOCK: Mutex<Option<Arc<Mutex<PillState>>>> = Mutex::new(None);

fn bar_count_for_width(preset: &str) -> usize {
    match preset {
        "short" => 12,
        "long" => 24,
        _ => 18,
    }
}

fn listening_pill_width(st: &PillState) -> f32 {
    let n = bar_count_for_width(&st.appearance.overlay_width);
    let wave_w = (n as f32) * 2.5 + ((n.saturating_sub(1)) as f32) * 2.0;
    let timer_w = if st.appearance.overlay_show_duration {
        let secs = st.started_at.elapsed().as_secs();
        let chars = if secs >= 240 {
            format!("{}s left", 300u64.saturating_sub(secs)).len()
        } else {
            format!("{secs}s").len()
        };
        6.0 + (chars as f32 * 7.2).max(24.0)
    } else {
        0.0
    };
    (32.0 + wave_w + timer_w).max(84.0)
}

impl OverlayPill {
    pub fn create(
        main_hwnd: HWND,
        show_when_idle: bool,
        appearance: UiAppearanceConfig,
    ) -> Self {
        let mut token: usize = 0;
        unsafe {
            let input = GdiplusStartupInput {
                GdiplusVersion: 1,
                ..Default::default()
            };
            let _ = GdiplusStartup(&mut token, &input, ptr::null_mut());
        }

        let now = Instant::now();
        let state = Arc::new(Mutex::new(PillState {
            mode: PillMode::Idle,
            show_when_idle,
            appearance,
            bars: [0.0; MAX_WAVE_BARS],
            target_bars: [0.0; MAX_WAVE_BARS],
            started_at: now,
            processing_at: now,
            phase: 0.0,
            cur_w: PILL_IDLE_WIDTH,
            cur_h: PILL_IDLE_HEIGHT,
            target_w: PILL_IDLE_WIDTH,
            target_h: PILL_IDLE_HEIGHT,
            main_hwnd,
            pill_hwnd: HWND::default(),
        }));
        *PILL_PTR_LOCK.lock().unwrap() = Some(Arc::clone(&state));

        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cls = HSTRING::from("SayItOverlayPillClass");
            let cursor_arrow = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(pill_wnd_proc),
                hInstance: hinst.into(),
                hCursor: cursor_arrow,
                lpszClassName: PCWSTR(cls.as_ptr()),
                ..Default::default()
            };
            RegisterClassW(&wc);

            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                &cls,
                &HSTRING::from("Say it Pill"),
                WS_POPUP,
                0,
                0,
                PILL_IDLE_WIDTH as i32,
                PILL_IDLE_HEIGHT as i32,
                None,
                None,
                hinst,
                None,
            )
            .unwrap_or_default();

            state.lock().unwrap().pill_hwnd = hwnd;
            if show_when_idle {
                render_and_present(&state);
            }
        }

        Self {
            state,
            gdip_token: token,
        }
    }

    pub fn set_show_when_idle(&self, enabled: bool) {
        {
            let mut st = self.state.lock().unwrap();
            st.show_when_idle = enabled;
        }
        self.sync_target_and_redraw();
    }

    pub fn apply_appearance(&self, appearance: UiAppearanceConfig) {
        {
            let mut st = self.state.lock().unwrap();
            st.appearance = appearance;
            if matches!(st.mode, PillMode::Listening { .. } | PillMode::Startup) {
                st.target_w = listening_pill_width(&st);
            }
        }
        self.sync_target_and_redraw();
    }

    pub fn show_startup_animation(&self) {
        let hwnd = {
            let mut st = self.state.lock().unwrap();
            st.mode = PillMode::Startup;
            st.phase = 0.0;
            st.started_at = Instant::now();
            st.target_w = listening_pill_width(&st);
            st.target_h = PILL_ACTIVE_HEIGHT;
            st.pill_hwnd
        };
        unsafe {
            let _ = KillTimer(hwnd, TIMER_TOAST_ID);
            let _ = SetTimer(hwnd, TIMER_ANIM_ID, 16, None);
            let _ = SetTimer(hwnd, TIMER_TOAST_ID, 1300, None);
        }
        render_and_present(&self.state);
    }

    pub fn show_listening(&self, hands_free: bool) {
        let hwnd = {
            let mut st = self.state.lock().unwrap();
            let already_listening = matches!(st.mode, PillMode::Listening { .. });
            st.mode = PillMode::Listening { hands_free };
            if !already_listening {
                st.bars = [0.0; MAX_WAVE_BARS];
                st.target_bars = [0.0; MAX_WAVE_BARS];
                st.started_at = Instant::now();
            }
            st.target_w = listening_pill_width(&st);
            st.target_h = PILL_ACTIVE_HEIGHT;
            st.pill_hwnd
        };
        unsafe {
            let _ = KillTimer(hwnd, TIMER_TOAST_ID);
            let _ = SetTimer(hwnd, TIMER_ANIM_ID, 16, None);
        }
        render_and_present(&self.state);
    }

    pub fn set_audio_levels(&self, levels: [f32; INPUT_BARS]) {
        let mut st = self.state.lock().unwrap();
        let phase = st.phase;
        let count = bar_count_for_width(&st.appearance.overlay_width);
        let denom = (count.saturating_sub(1)).max(1) as f32;
        for i in 0..count {
            let pos = (i as f32 / denom) * ((INPUT_BARS - 1) as f32);
            let lo = (pos.floor() as usize).min(INPUT_BARS - 1);
            let hi = (lo + 1).min(INPUT_BARS - 1);
            let frac = pos - lo as f32;
            let raw = (levels[lo] * (1.0 - frac) + levels[hi] * frac).clamp(0.0, 1.0);
            let center_dist = (i as f32 - denom / 2.0).abs() / (denom / 2.0).max(1.0);
            let bell = 1.0 - 0.18 * center_dist.powf(1.3);
            st.target_bars[i] = if raw < 0.06 {
                0.0
            } else {
                let ripple = 0.78 + 0.22 * (phase * 2.1 + i as f32 * 0.62).sin();
                (raw * bell * ripple * 1.18).clamp(0.16, 1.0)
            };
        }
        if matches!(st.mode, PillMode::Listening { .. }) {
            st.target_w = listening_pill_width(&st);
        }
    }

    pub fn show_processing(&self) {
        let hwnd = {
            let mut st = self.state.lock().unwrap();
            st.mode = PillMode::Processing;
            st.processing_at = Instant::now();
            st.target_w = 154.0;
            st.target_h = PILL_ACTIVE_HEIGHT;
            st.pill_hwnd
        };
        unsafe {
            let _ = KillTimer(hwnd, TIMER_TOAST_ID);
            let _ = SetTimer(hwnd, TIMER_ANIM_ID, 16, None);
        }
        render_and_present(&self.state);
    }

    pub fn show_learned_toast(&self, summary: &str) {
        let hwnd = {
            let mut st = self.state.lock().unwrap();
            let text = format!("Learned: {summary}");
            let w = ((text.len() as f32 * 7.0) + 46.0).clamp(160.0, 440.0);
            st.mode = PillMode::Learned(text);
            st.target_w = w;
            st.target_h = PILL_ACTIVE_HEIGHT;
            st.pill_hwnd
        };
        unsafe {
            let _ = SetTimer(hwnd, TIMER_ANIM_ID, 16, None);
            let _ = SetTimer(hwnd, TIMER_TOAST_ID, 2600, None);
        }
        render_and_present(&self.state);
    }

    pub fn show_connecting(&self, text: &str) {
        let hwnd = {
            let mut st = self.state.lock().unwrap();
            let w = ((text.len() as f32 * 6.9) + 52.0).clamp(210.0, 460.0);
            st.mode = PillMode::Loading(text.to_string());
            st.target_w = w;
            st.target_h = PILL_ACTIVE_HEIGHT;
            st.pill_hwnd
        };
        unsafe {
            let _ = KillTimer(hwnd, TIMER_TOAST_ID);
            let _ = SetTimer(hwnd, TIMER_ANIM_ID, 16, None);
        }
        render_and_present(&self.state);
    }

    pub fn show_notice(&self, text: &str, is_error: bool) {
        let hwnd = {
            let mut st = self.state.lock().unwrap();
            let w = ((text.len() as f32 * 7.0) + 46.0).clamp(160.0, 440.0);
            st.mode = if is_error {
                PillMode::Error(text.to_string())
            } else {
                PillMode::Loading(text.to_string())
            };
            st.target_w = w;
            st.target_h = PILL_ACTIVE_HEIGHT;
            st.pill_hwnd
        };
        unsafe {
            let _ = SetTimer(hwnd, TIMER_ANIM_ID, 16, None);
            let _ = SetTimer(hwnd, TIMER_TOAST_ID, 2500, None);
        }
        render_and_present(&self.state);
    }

    pub fn set_idle(&self) {
        let (hwnd, show_idle) = {
            let mut st = self.state.lock().unwrap();
            st.mode = PillMode::Idle;
            st.target_bars = [0.0; MAX_WAVE_BARS];
            st.target_w = PILL_IDLE_WIDTH;
            st.target_h = PILL_IDLE_HEIGHT;
            (st.pill_hwnd, st.show_when_idle)
        };
        unsafe {
            let _ = KillTimer(hwnd, TIMER_TOAST_ID);
            if show_idle {
                let _ = SetTimer(hwnd, TIMER_ANIM_ID, 16, None);
            } else {
                let _ = KillTimer(hwnd, TIMER_ANIM_ID);
                let _ = ShowWindow(hwnd, SW_HIDE);
                return;
            }
        }
        render_and_present(&self.state);
    }

    fn sync_target_and_redraw(&self) {
        let is_idle_hidden = {
            let st = self.state.lock().unwrap();
            matches!(st.mode, PillMode::Idle) && !st.show_when_idle
        };
        if is_idle_hidden {
            let hwnd = self.state.lock().unwrap().pill_hwnd;
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        } else {
            render_and_present(&self.state);
        }
    }
}

impl Drop for OverlayPill {
    fn drop(&mut self) {
        unsafe {
            GdiplusShutdown(self.gdip_token);
        }
    }
}

fn current_pill_state() -> Option<Arc<Mutex<PillState>>> {
    PILL_PTR_LOCK.lock().ok().and_then(|g| g.clone())
}

unsafe extern "system" fn pill_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_LBUTTONDOWN => {
            if let Some(arc) = current_pill_state() {
                let main_hwnd = arc.lock().unwrap().main_hwnd;
                let _ = PostMessageW(main_hwnd, WM_APP_OPEN_DASHBOARD, WPARAM(0), LPARAM(0));
            }
            LRESULT(0)
        }
        WM_TIMER => {
            let tid = wparam.0;
            if let Some(arc) = current_pill_state() {
                if tid == TIMER_TOAST_ID {
                    let _ = KillTimer(hwnd, TIMER_TOAST_ID);
                    {
                        let mut st = arc.lock().unwrap();
                        st.mode = PillMode::Idle;
                        st.target_bars = [0.0; MAX_WAVE_BARS];
                        st.target_w = PILL_IDLE_WIDTH;
                        st.target_h = PILL_IDLE_HEIGHT;
                    }
                    render_and_present(&arc);
                } else if tid == TIMER_ANIM_ID {
                    let stop_anim = {
                        let mut st = arc.lock().unwrap();
                        st.phase += 0.14;
                        let count = bar_count_for_width(&st.appearance.overlay_width);
                        if matches!(st.mode, PillMode::Startup) {
                            for i in 0..count {
                                let wave = 0.5 + 0.5 * (st.phase - i as f32 * 0.38).sin();
                                st.target_bars[i] = 0.14 + 0.56 * wave;
                            }
                        }
                        for i in 0..count {
                            let target = st.target_bars[i];
                            let rate = if target > st.bars[i] { 0.62 } else { 0.28 };
                            st.bars[i] = st.bars[i] * (1.0 - rate) + target * rate;
                        }
                        if matches!(st.mode, PillMode::Listening { .. }) {
                            st.target_w = listening_pill_width(&st);
                        }
                        let dw = st.target_w - st.cur_w;
                        let dh = st.target_h - st.cur_h;
                        if dw.abs() > 0.4 || dh.abs() > 0.4 {
                            st.cur_w += dw * 0.34;
                            st.cur_h += dh * 0.34;
                            false
                        } else if matches!(st.mode, PillMode::Idle) {
                            st.cur_w = st.target_w;
                            st.cur_h = st.target_h;
                            true
                        } else {
                            st.cur_w = st.target_w;
                            st.cur_h = st.target_h;
                            false
                        }
                    };
                    render_and_present(&arc);
                    if stop_anim {
                        let _ = KillTimer(hwnd, TIMER_ANIM_ID);
                    }
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn argb(a: u8, r: u8, g: u8, b: u8) -> u32 {
    ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

fn argb_to_colorref(c: u32) -> COLORREF {
    let r = (c >> 16) & 0xFF;
    let g = (c >> 8) & 0xFF;
    let b = c & 0xFF;
    COLORREF((b << 16) | (g << 8) | r)
}

// ── Exact SayIt1 Color Engine (HSL + OKLab / OKLCH from overlayWaveColors.ts) ────────────────

fn hsl_to_rgb(h_deg: f32, s_pct: f32, l_pct: f32) -> (u8, u8, u8) {
    let h = ((h_deg % 360.0) + 360.0) % 360.0;
    let s = (s_pct / 100.0).clamp(0.0, 1.0);
    let l = (l_pct / 100.0).clamp(0.0, 1.0);
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let (r1, g1, b1) = match h as i32 {
        0..=59 => (c, x, 0.0),
        60..=119 => (x, c, 0.0),
        120..=179 => (0.0, c, x),
        180..=239 => (0.0, x, c),
        240..=299 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (
        ((r1 + m).clamp(0.0, 1.0) * 255.0).round() as u8,
        ((g1 + m).clamp(0.0, 1.0) * 255.0).round() as u8,
        ((b1 + m).clamp(0.0, 1.0) * 255.0).round() as u8,
    )
}

fn parse_hex_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    let s = hex.trim().trim_start_matches('#');
    if s.len() == 3 {
        let mut bs = [0u8; 3];
        for (i, ch) in s.chars().enumerate() {
            let v = ch.to_digit(16)? as u8;
            bs[i] = v * 17;
        }
        return Some((bs[0], bs[1], bs[2]));
    }
    if s.len() == 6 {
        let n = u32::from_str_radix(s, 16).ok()?;
        return Some((((n >> 16) & 255) as u8, ((n >> 8) & 255) as u8, (n & 255) as u8));
    }
    None
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(c: f32) -> f32 {
    if c <= 0.0031308 {
        12.92 * c
    } else {
        1.055 * c.clamp(0.0, 2.0).powf(1.0 / 2.4) - 0.055
    }
}

#[derive(Clone, Copy)]
struct Lch {
    l: f32,
    c: f32,
    h: f32,
}

fn hex_to_lch(hex: &str, fallback: &str) -> Lch {
    let (ri, gi, bi) = parse_hex_rgb(hex)
        .or_else(|| parse_hex_rgb(fallback))
        .unwrap_or((167, 139, 250));
    let r = srgb_to_linear(ri as f32 / 255.0);
    let g = srgb_to_linear(gi as f32 / 255.0);
    let b = srgb_to_linear(bi as f32 / 255.0);
    let l_ = (0.41222147 * r + 0.53633254 * g + 0.05144599 * b).cbrt();
    let m_ = (0.21190350 * r + 0.68069955 * g + 0.10739696 * b).cbrt();
    let s_ = (0.08830246 * r + 0.28171884 * g + 0.62997870 * b).cbrt();
    let l = 0.21045426 * l_ + 0.79361779 * m_ - 0.00407205 * s_;
    let a = 1.97799850 * l_ - 2.42859221 * m_ + 0.45059371 * s_;
    let b2 = 0.02590404 * l_ + 0.78277177 * m_ - 0.80867577 * s_;
    let mut h = b2.atan2(a).to_degrees();
    if h < 0.0 {
        h += 360.0;
    }
    Lch {
        l,
        c: a.hypot(b2),
        h,
    }
}

fn lch_to_srgb_raw(lch: Lch) -> [f32; 3] {
    let rad = lch.h.to_radians();
    let a = lch.c * rad.cos();
    let b = lch.c * rad.sin();
    let l_ = lch.l + 0.39633778 * a + 0.21580376 * b;
    let m_ = lch.l - 0.10556135 * a - 0.06385417 * b;
    let s_ = lch.l - 0.08948418 * a - 1.29148555 * b;
    let l3 = l_ * l_ * l_;
    let m3 = m_ * m_ * m_;
    let s3 = s_ * s_ * s_;
    [
        linear_to_srgb(4.07674166 * l3 - 3.30771159 * m3 + 0.23096993 * s3),
        linear_to_srgb(-1.26843800 * l3 + 2.60975740 * m3 - 0.34131940 * s3),
        linear_to_srgb(-0.00419609 * l3 - 0.70341861 * m3 + 1.70761470 * s3),
    ]
}

fn lch_to_rgb(lch: Lch) -> (u8, u8, u8) {
    let mut rgb = lch_to_srgb_raw(lch);
    let in_gamut = |v: [f32; 3]| v.iter().all(|&x| (-0.0005..=1.0005).contains(&x));
    if !in_gamut(rgb) {
        let mut lo = 0.0f32;
        let mut hi = lch.c;
        for _ in 0..20 {
            let mid = (lo + hi) * 0.5;
            if in_gamut(lch_to_srgb_raw(Lch { c: mid, ..lch })) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        rgb = lch_to_srgb_raw(Lch { c: lo, ..lch });
    }
    (
        (rgb[0].clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgb[1].clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgb[2].clamp(0.0, 1.0) * 255.0).round() as u8,
    )
}

fn mix_lch(a: Lch, b: Lch, t: f32) -> Lch {
    let ha = if a.c < ACHROMATIC_C { b.h } else { a.h };
    let hb = if b.c < ACHROMATIC_C { a.h } else { b.h };
    let mut dh = hb - ha;
    if dh > 180.0 {
        dh -= 360.0;
    }
    if dh < -180.0 {
        dh += 360.0;
    }
    let mut h = ha + dh * t;
    if h < 0.0 {
        h += 360.0;
    }
    h %= 360.0;
    Lch {
        l: a.l + (b.l - a.l) * t,
        c: a.c + (b.c - a.c) * t,
        h,
    }
}

fn custom_lch_at(app: &UiAppearanceConfig, t: f32) -> Lch {
    let from = hex_to_lch(&app.custom_wave_from, "#a78bfa");
    let raw = if app.custom_wave_mode == "solid" {
        from
    } else {
        let to = hex_to_lch(&app.custom_wave_to, "#f472b6");
        mix_lch(from, to, t)
    };
    Lch {
        l: raw.l.max(MIN_VISIBLE_L),
        ..raw
    }
}

fn wave_bar_rgb(app: &UiAppearanceConfig, index: usize, count: usize) -> (u8, u8, u8) {
    let t = index as f32 / (count.saturating_sub(1)).max(1) as f32;
    match app.wave_theme.as_str() {
        "black-white" => (241, 245, 249), // #f1f5f9
        "black-blue" => {
            let hue = 190.0 + (t * 30.0).round();
            let lightness = 62.0 - ((t - 0.5).abs() * 14.0).round();
            hsl_to_rgb(hue, 90.0, lightness)
        }
        "custom" => lch_to_rgb(custom_lch_at(app, t)),
        _ => {
            // "black-rainbow" (SayIt1 default)
            let hue = 140.0 - (t * 110.0).round();
            let lightness = 64.0 - ((t - 0.5).abs() * 12.0).round();
            hsl_to_rgb(hue, 95.0, lightness)
        }
    }
}

fn wave_timer_argb(app: &UiAppearanceConfig, secs: u64) -> u32 {
    if secs >= 240 {
        let urgent = secs >= 290;
        return if urgent {
            argb(255, 251, 146, 60) // #fb923c
        } else {
            argb(255, 251, 191, 36) // #fbbf24
        };
    }
    match app.wave_theme.as_str() {
        "black-white" => argb(255, 229, 231, 235),   // #e5e7eb
        "black-rainbow" => argb(255, 254, 240, 138), // #fef08a
        "custom" => {
            let base = custom_lch_at(app, 0.5);
            let (r, g, b) = lch_to_rgb(Lch {
                l: base.l.max(0.90),
                c: base.c * 0.45,
                h: base.h,
            });
            argb(255, r, g, b)
        }
        _ => argb(255, 186, 230, 253), // #bae6fd
    }
}

fn wave_thinking_argb(app: &UiAppearanceConfig) -> u32 {
    match app.wave_theme.as_str() {
        "black-white" => argb(255, 226, 232, 240),   // #e2e8f0
        "black-rainbow" => argb(255, 250, 204, 21),  // #facc15
        "custom" => {
            let base = custom_lch_at(app, 0.5);
            let (r, g, b) = lch_to_rgb(Lch {
                l: base.l.max(0.72),
                ..base
            });
            argb(255, r, g, b)
        }
        _ => argb(255, 56, 189, 248), // #38bdf8
    }
}

fn render_and_present(arc: &Arc<Mutex<PillState>>) {
    let (hwnd, w, h, mode, bars, app, phase, elapsed_secs, proc_ms, show_idle) = {
        let st = arc.lock().unwrap();
        (
            st.pill_hwnd,
            (st.cur_w.round() as i32).max(20),
            (st.cur_h.round() as i32).max(12),
            st.mode.clone(),
            st.bars,
            st.appearance.clone(),
            st.phase,
            st.started_at.elapsed().as_secs(),
            st.processing_at.elapsed().as_millis() as f32,
            st.show_when_idle,
        )
    };
    if hwnd.0.is_null() {
        return;
    }
    unsafe {
        if matches!(mode, PillMode::Idle) && !show_idle {
            let _ = ShowWindow(hwnd, SW_HIDE);
            return;
        }

        // Bottom-center anchored with SayIt1's 16px (pb-4) work-area margin
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let mon = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let (x, y) = if GetMonitorInfoW(mon, &mut mi).as_bool() {
            let r = mi.rcWork;
            (r.left + (r.right - r.left - w) / 2, r.bottom - h - 16)
        } else {
            (800, 980)
        };

        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(screen_dc);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = ptr::null_mut();
        let Ok(hbmp) = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return;
        };
        let old_bmp = SelectObject(mem_dc, hbmp);

        let mut g = ptr::null_mut();
        if GdipCreateFromHDC(mem_dc, &mut g) == GpStatus(0) && !g.is_null() {
            let _ = GdipSetSmoothingMode(g, SmoothingModeHighQuality);
            let _ = GdipGraphicsClear(g, 0x00000000);

            let pad = 1.0f32;
            let rw = (w as f32) - 2.0 * pad;
            let rh = (h as f32) - 2.0 * pad;
            let radius = rh / 2.0;

            let border_color = match &mode {
                PillMode::Idle => argb(42, 255, 255, 255),
                PillMode::Error(_) => argb(170, 248, 113, 113),
                PillMode::Learned(_) => argb(140, 74, 222, 128),
                _ => argb(48, 255, 255, 255),
            };
            // SayIt1 surface: #0b0b0c + subtle white/10-15 rim
            draw_capsule(g, pad, pad, rw, rh, radius, argb(248, 11, 11, 12), border_color);

            let count = bar_count_for_width(&app.overlay_width);
            match &mode {
                PillMode::Idle => {
                    // Subtle 3 resting dots inside idle capsule so user recognizes the bottom trigger
                    let mut br = ptr::null_mut();
                    if GdipCreateSolidFill(argb(120, 148, 163, 184), &mut br) == GpStatus(0)
                        && !br.is_null()
                    {
                        let cy = (h as f32) / 2.0;
                        let cx = (w as f32) / 2.0;
                        for dx in [-6.0f32, 0.0, 6.0] {
                            let _ = GdipFillEllipse(g, br as *mut GpBrush, cx + dx - 1.25, cy - 1.25, 2.5, 2.5);
                        }
                        let _ = GdipDeleteBrush(br as *mut GpBrush);
                    }
                }
                PillMode::Startup | PillMode::Listening { .. } => {
                    let wave_x = if app.overlay_show_duration && matches!(mode, PillMode::Listening { .. }) {
                        16.0
                    } else {
                        let wave_w = (count as f32) * 2.5 + ((count.saturating_sub(1)) as f32) * 2.0;
                        ((w as f32) - wave_w) / 2.0
                    };
                    draw_waveform(g, wave_x, (h as f32) / 2.0, count, &bars, &app);
                }
                PillMode::Processing => {
                    // SayIt1 w-12 h-1 (48x4) rounded track + animated fill + sheen sweep
                    let track_x = 16.0f32;
                    let track_w = 48.0f32;
                    let track_h = 4.0f32;
                    let track_y = (h as f32) / 2.0 - track_h / 2.0;
                    draw_round_bar(g, track_x, track_y, track_w, track_h, argb(30, 255, 255, 255));

                    let fill_ratio = (0.28 + 0.65 * (1.0 - (-proc_ms / 1200.0).exp())).clamp(0.18, 0.94);
                    let think_c = wave_thinking_argb(&app);
                    draw_round_bar(g, track_x, track_y, track_w * fill_ratio, track_h, think_c);

                    let sheen_pos = ((phase * 0.25) % 1.4) - 0.2;
                    let sx = (track_x + track_w * sheen_pos).clamp(track_x, track_x + track_w - 10.0);
                    draw_round_bar(g, sx, track_y, 12.0, track_h, argb(140, 255, 255, 255));
                }
                PillMode::Learned(_) | PillMode::Loading(_) | PillMode::Error(_) => {
                    let dot_c = match &mode {
                        PillMode::Learned(_) => argb(255, 74, 222, 128),
                        PillMode::Error(_) => argb(255, 248, 113, 113),
                        _ => argb(255, 56, 189, 248),
                    };
                    let mut br = ptr::null_mut();
                    if GdipCreateSolidFill(dot_c, &mut br) == GpStatus(0) && !br.is_null() {
                        let _ = GdipFillEllipse(g, br as *mut GpBrush, 14.0, (h as f32) / 2.0 - 3.5, 7.0, 7.0);
                        let _ = GdipDeleteBrush(br as *mut GpBrush);
                    }
                }
            }
            let _ = GdipDeleteGraphics(g);

            // Overlay crisp text labels via GDI DrawTextW, keeping capsule pixel alpha at 248
            if matches!(mode, PillMode::Listening { .. }) && app.overlay_show_duration {
                let wave_w = (count as f32) * 2.5 + ((count.saturating_sub(1)) as f32) * 2.0;
                let text_left = (16.0 + wave_w + 6.0) as i32;
                let timer_str = if elapsed_secs >= 240 {
                    format!("{}s left", 300u64.saturating_sub(elapsed_secs))
                } else {
                    format!("{elapsed_secs}s")
                };
                draw_dib_text(
                    mem_dc,
                    bits,
                    w,
                    h,
                    &timer_str,
                    "Consolas",
                    13,
                    if elapsed_secs >= 240 { 600 } else { 400 },
                    argb_to_colorref(wave_timer_argb(&app, elapsed_secs)),
                    RECT {
                        left: text_left,
                        top: 0,
                        right: w - 12,
                        bottom: h,
                    },
                    false,
                );
            } else if matches!(mode, PillMode::Processing) {
                let think_c = wave_thinking_argb(&app);
                draw_dib_text(
                    mem_dc,
                    bits,
                    w,
                    h,
                    "Processing",
                    "Segoe UI",
                    14,
                    500,
                    argb_to_colorref(think_c),
                    RECT {
                        left: 72,
                        top: 0,
                        right: w - 12,
                        bottom: h,
                    },
                    false,
                );
            } else if let PillMode::Learned(txt) | PillMode::Loading(txt) | PillMode::Error(txt) = &mode {
                let col = match &mode {
                    PillMode::Error(_) => COLORREF(0x007171F8),
                    _ => COLORREF(0x00FFFFFF),
                };
                draw_dib_text(
                    mem_dc,
                    bits,
                    w,
                    h,
                    txt,
                    "Segoe UI",
                    14,
                    500,
                    col,
                    RECT {
                        left: 27,
                        top: 0,
                        right: w - 12,
                        bottom: h,
                    },
                    false,
                );
            }
        }

        let pt_dst = POINT { x, y };
        let sz = SIZE { cx: w, cy: h };
        let pt_src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };

        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = UpdateLayeredWindow(
            hwnd,
            screen_dc,
            Some(&pt_dst),
            Some(&sz),
            mem_dc,
            Some(&pt_src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );

        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(hbmp);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
    }
}

unsafe fn draw_dib_text(
    mem_dc: windows::Win32::Graphics::Gdi::HDC,
    bits: *mut std::ffi::c_void,
    w: i32,
    h: i32,
    txt: &str,
    font_name: &str,
    height: i32,
    weight: i32,
    color: COLORREF,
    mut tr: RECT,
    center: bool,
) {
    let font = CreateFontW(
        height,
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        0,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_name),
    );
    let old_f = SelectObject(mem_dc, font);
    let _ = SetBkMode(mem_dc, TRANSPARENT);
    let _ = SetTextColor(mem_dc, color);
    let mut wide: Vec<u16> = txt.encode_utf16().collect();
    let align = if center { DT_CENTER } else { DT_LEFT };
    let _ = DrawTextW(mem_dc, &mut wide, &mut tr, align | DT_VCENTER | DT_SINGLELINE);
    SelectObject(mem_dc, old_f);
    let _ = DeleteObject(font);
    if !bits.is_null() {
        let px = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
        let top = tr.top.max(0).min(h);
        let bot = tr.bottom.max(0).min(h);
        let left = tr.left.max(0).min(w);
        let right = tr.right.max(0).min(w);
        for ry in top..bot {
            let row = (ry * w) as usize;
            for rx in left..right {
                let p = &mut px[row + rx as usize];
                if (*p & 0xFF00_0000) == 0 && (*p & 0x00FF_FFFF) != 0 {
                    *p |= 0xF800_0000;
                }
            }
        }
    }
}

unsafe fn draw_capsule(
    g: *mut windows::Win32::Graphics::GdiPlus::GpGraphics,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    fill_argb: u32,
    border_argb: u32,
) {
    let mut path = ptr::null_mut();
    if GdipCreatePath(FillModeWinding, &mut path) != GpStatus(0) || path.is_null() {
        return;
    }
    let d = (r * 2.0).min(w).min(h);
    let _ = GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
    let _ = GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
    let _ = GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
    let _ = GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
    let _ = GdipClosePathFigure(path);

    let mut brush = ptr::null_mut();
    if GdipCreateSolidFill(fill_argb, &mut brush) == GpStatus(0) && !brush.is_null() {
        let _ = GdipFillPath(g, brush as *mut GpBrush, path);
        let _ = GdipDeleteBrush(brush as *mut GpBrush);
    }
    let mut pen = ptr::null_mut();
    if GdipCreatePen1(border_argb, 1.0, UnitPixel, &mut pen) == GpStatus(0) && !pen.is_null() {
        let _ = GdipDrawPath(g, pen, path);
        let _ = GdipDeletePen(pen);
    }
    let _ = GdipDeletePath(path);
}

unsafe fn draw_round_bar(
    g: *mut windows::Win32::Graphics::GdiPlus::GpGraphics,
    bx: f32,
    by: f32,
    bw: f32,
    bh: f32,
    fill_argb: u32,
) {
    if bw <= 0.5 || bh <= 0.5 {
        return;
    }
    let mut br = ptr::null_mut();
    if GdipCreateSolidFill(fill_argb, &mut br) != GpStatus(0) || br.is_null() {
        return;
    }
    let d = bh.min(bw);
    if bw <= bh + 0.4 {
        let _ = GdipFillEllipse(g, br as *mut GpBrush, bx, by, bw, bh);
    } else {
        let mut p = ptr::null_mut();
        if GdipCreatePath(FillModeWinding, &mut p) == GpStatus(0) && !p.is_null() {
            let _ = GdipAddPathArc(p, bx, by, d, d, 90.0, 180.0);
            let _ = GdipAddPathArc(p, bx + bw - d, by, d, d, 270.0, 180.0);
            let _ = GdipClosePathFigure(p);
            let _ = GdipFillPath(g, br as *mut GpBrush, p);
            let _ = GdipDeletePath(p);
        }
    }
    let _ = GdipDeleteBrush(br as *mut GpBrush);
}

unsafe fn draw_waveform(
    g: *mut windows::Win32::Graphics::GdiPlus::GpGraphics,
    x0: f32,
    cy: f32,
    count: usize,
    bars: &[f32; MAX_WAVE_BARS],
    app: &UiAppearanceConfig,
) {
    // Exact SayIt1 bar metrics: w-[2.5px], gap-[2px], h in 3..18px, opacity 0.7..1.0
    let bar_w = 2.5f32;
    let gap = 2.0f32;
    let min_h = 3.0f32;
    let max_h = 18.0f32;

    for i in 0..count {
        let lvl = bars[i].clamp(0.0, 1.0);
        let bh = (min_h + lvl * (max_h - min_h)).clamp(min_h, max_h);
        let opacity = 0.70 + (bh / max_h) * 0.30;
        let alpha = (opacity * 255.0).round().clamp(178.0, 255.0) as u8;
        let (r, gc, b) = wave_bar_rgb(app, i, count);
        let bx = x0 + (i as f32) * (bar_w + gap);
        let by = cy - bh / 2.0;

        let mut brush = ptr::null_mut();
        if GdipCreateSolidFill(argb(alpha, r, gc, b), &mut brush) == GpStatus(0)
            && !brush.is_null()
        {
            if bh <= bar_w + 0.7 {
                let _ = GdipFillEllipse(g, brush as *mut GpBrush, bx, by, bar_w, bh);
            } else {
                let mut p = ptr::null_mut();
                if GdipCreatePath(FillModeWinding, &mut p) == GpStatus(0) && !p.is_null() {
                    let d = bar_w;
                    let _ = GdipAddPathArc(p, bx, by, d, d, 180.0, 180.0);
                    let _ = GdipAddPathArc(p, bx, by + bh - d, d, d, 0.0, 180.0);
                    let _ = GdipClosePathFigure(p);
                    let _ = GdipFillPath(g, brush as *mut GpBrush, p);
                    let _ = GdipDeletePath(p);
                }
            }
            let _ = GdipDeleteBrush(brush as *mut GpBrush);
        }
    }
}
