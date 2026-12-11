//! Per-pixel translucent layered Win32 + GDI+ capsule pill matching the screenshot & video.

use crate::ui::WM_APP_OPEN_DASHBOARD;
use std::ptr;
use std::sync::{Arc, Mutex};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetMonitorInfoW,
    MonitorFromPoint, ReleaseDC, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::Graphics::GdiPlus::{
    FillModeWinding, GdipAddPathArc, GdipClosePathFigure, GdipCreateFromHDC, GdipCreatePath,
    GdipCreatePen1, GdipCreateSolidFill, GdipDeleteBrush, GdipDeleteGraphics, GdipDeletePath,
    GdipDeletePen, GdipDrawEllipse, GdipDrawLine, GdipDrawPath, GdipFillEllipse, GdipFillPath,
    GdipGraphicsClear, GdipSetSmoothingMode, GdiplusShutdown, GdiplusStartup, GdiplusStartupInput,
    GpBrush, LineCapRound, SmoothingModeHighQuality, Status as GpStatus, UnitPixel,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetCursorPos, KillTimer, LoadCursorW, PostMessageW,
    RegisterClassW, SetTimer, SetWindowPos, ShowWindow, UpdateLayeredWindow, CS_HREDRAW,
    CS_VREDRAW, HTCLIENT, HWND_TOPMOST, IDC_ARROW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_LBUTTONDOWN, WM_NCHITTEST, WM_TIMER,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

const NUM_BARS: usize = 10;
const TIMER_ANIM_ID: usize = 1;
const TIMER_TOAST_ID: usize = 2;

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
    bars: [f32; NUM_BARS],
    target_bars: [f32; NUM_BARS],
    spinner_angle: f32,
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

impl OverlayPill {
    pub fn create(main_hwnd: HWND, show_when_idle: bool) -> Self {
        let mut token: usize = 0;
        unsafe {
            let input = GdiplusStartupInput {
                GdiplusVersion: 1,
                ..Default::default()
            };
            let _ = GdiplusStartup(&mut token, &input, ptr::null_mut());
        }

        let state = Arc::new(Mutex::new(PillState {
            mode: PillMode::Idle,
            show_when_idle,
            bars: [0.0; NUM_BARS],
            target_bars: [0.0; NUM_BARS],
            spinner_angle: 0.0,
            phase: 0.0,
            cur_w: 56.0,
            cur_h: 16.0,
            target_w: 56.0,
            target_h: 16.0,
            main_hwnd,
            pill_hwnd: HWND::default(),
        }));
        *PILL_PTR_LOCK.lock().unwrap() = Some(Arc::clone(&state));

        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cls = HSTRING::from("WisprByteOverlayPillClass");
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
                &HSTRING::from("Wispr Byte Pill"),
                WS_POPUP,
                0,
                0,
                56,
                16,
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

    pub fn show_startup_animation(&self) {
        let hwnd = {
            let mut st = self.state.lock().unwrap();
            st.mode = PillMode::Startup;
            st.phase = 0.0;
            st.target_w = 92.0;
            st.target_h = 30.0;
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
            st.mode = PillMode::Listening { hands_free };
            st.bars = [0.0; NUM_BARS];
            st.target_bars = [0.0; NUM_BARS];
            st.target_w = 104.0;
            st.target_h = 36.0;
            st.pill_hwnd
        };
        unsafe {
            let _ = KillTimer(hwnd, TIMER_TOAST_ID);
            let _ = SetTimer(hwnd, TIMER_ANIM_ID, 16, None);
        }
        render_and_present(&self.state);
    }

    pub fn set_audio_levels(&self, levels: [f32; NUM_BARS]) {
        let mut st = self.state.lock().unwrap();
        let phase = st.phase;
        for i in 0..NUM_BARS {
            let raw = levels[i].clamp(0.0, 1.0);
            let center_dist = (i as f32 - (NUM_BARS as f32 - 1.0) / 2.0).abs()
                / ((NUM_BARS as f32 - 1.0) / 2.0);
            let bell = 1.0 - 0.24 * center_dist.powf(1.4);
            st.target_bars[i] = if raw < 0.08 {
                0.0
            } else {
                let ripple = 0.78 + 0.22 * (phase * 2.1 + i as f32 * 0.85).sin();
                (raw * bell * ripple * 1.18).clamp(0.18, 1.0)
            };
        }
    }

    pub fn show_processing(&self) {
        let hwnd = {
            let mut st = self.state.lock().unwrap();
            st.mode = PillMode::Processing;
            st.spinner_angle = 0.0;
            st.target_bars = [0.22, 0.35, 0.55, 0.72, 0.85, 0.85, 0.70, 0.50, 0.32, 0.20];
            st.target_w = 124.0;
            st.target_h = 36.0;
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
            let w = ((text.len() as f32 * 7.2) + 46.0).clamp(170.0, 440.0);
            st.mode = PillMode::Learned(text);
            st.target_w = w;
            st.target_h = 32.0;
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
            let w = ((text.len() as f32 * 7.1) + 48.0).clamp(210.0, 460.0);
            st.mode = PillMode::Loading(text.to_string());
            st.target_w = w;
            st.target_h = 32.0;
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
            let w = ((text.len() as f32 * 7.2) + 46.0).clamp(170.0, 440.0);
            st.mode = if is_error {
                PillMode::Error(text.to_string())
            } else {
                PillMode::Loading(text.to_string())
            };
            st.target_w = w;
            st.target_h = 32.0;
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
            st.target_bars = [0.0; NUM_BARS];
            st.target_w = 56.0;
            st.target_h = 16.0;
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
                        st.target_bars = [0.0; NUM_BARS];
                        st.target_w = 56.0;
                        st.target_h = 16.0;
                    }
                    render_and_present(&arc);
                } else if tid == TIMER_ANIM_ID {
                    let stop_anim = {
                        let mut st = arc.lock().unwrap();
                        st.spinner_angle = (st.spinner_angle + 10.0) % 360.0;
                        st.phase += 0.14;
                        if matches!(st.mode, PillMode::Startup) {
                            for i in 0..NUM_BARS {
                                let wave = 0.5 + 0.5 * (st.phase - i as f32 * 0.45).sin();
                                st.target_bars[i] = 0.12 + 0.50 * wave;
                            }
                        }
                        for i in 0..NUM_BARS {
                            let target = st.target_bars[i];
                            let rate = if target > st.bars[i] { 0.62 } else { 0.26 };
                            st.bars[i] = st.bars[i] * (1.0 - rate) + target * rate;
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

fn render_and_present(arc: &Arc<Mutex<PillState>>) {
    let (hwnd, w, h, mode, bars, spinner_angle, show_idle) = {
        let st = arc.lock().unwrap();
        (
            st.pill_hwnd,
            (st.cur_w.round() as i32).max(20),
            (st.cur_h.round() as i32).max(12),
            st.mode.clone(),
            st.bars,
            st.spinner_angle,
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

        // Compute bottom-center position on active cursor screen above taskbar
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let mon = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let (x, y) = if GetMonitorInfoW(mon, &mut mi).as_bool() {
            let r = mi.rcWork;
            (r.left + (r.right - r.left - w) / 2, r.bottom - h - 10)
        } else {
            (800, 980)
        };

        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(screen_dc);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down DIB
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

            let pad = 1.5f32;
            let rw = (w as f32) - 2.0 * pad;
            let rh = (h as f32) - 2.0 * pad;
            let radius = rh / 2.0;

            let border_color = match &mode {
                PillMode::Idle => argb(220, 126, 130, 140),
                PillMode::Listening { hands_free: true } => argb(215, 168, 85, 247),
                PillMode::Learned(_) => argb(225, 16, 185, 129),
                PillMode::Error(_) => argb(225, 239, 68, 68),
                PillMode::Loading(_) => argb(220, 56, 189, 248),
                _ => argb(210, 110, 114, 124),
            };
            draw_capsule(g, pad, pad, rw, rh, radius, argb(244, 8, 9, 13), border_color);

            match &mode {
                PillMode::Idle => {}
                PillMode::Startup | PillMode::Listening { .. } => {
                    draw_waveform(g, pad, pad, rw, rh, &bars);
                }
                PillMode::Processing => {
                    draw_waveform(g, pad + 6.0, pad, rw - 32.0, rh, &bars);
                    draw_spinner(g, (w as f32) - 18.0, (h as f32) / 2.0, 6.5, spinner_angle);
                }
                PillMode::Learned(txt) | PillMode::Loading(txt) | PillMode::Error(txt) => {
                    let dot_c = match &mode {
                        PillMode::Learned(_) => argb(255, 16, 185, 129),
                        PillMode::Error(_) => argb(255, 239, 68, 68),
                        _ => argb(255, 56, 189, 248),
                    };
                    let mut br = ptr::null_mut();
                    if GdipCreateSolidFill(dot_c, &mut br) == GpStatus(0) && !br.is_null() {
                        let _ = GdipFillEllipse(g, br as *mut GpBrush, 12.0, (h as f32) / 2.0 - 4.0, 8.0, 8.0);
                        let _ = GdipDeleteBrush(br as *mut GpBrush);
                    }
                    // Draw label via GDI DrawText on mem_dc after GdipDeleteGraphics below
                    let _ = txt;
                }
            }
            let _ = GdipDeleteGraphics(g);

            // Overlay crisp text if banner mode
            if let PillMode::Learned(txt) | PillMode::Loading(txt) | PillMode::Error(txt) = &mode {
                use windows::Win32::Graphics::Gdi::{
                    CreateFontW, DrawTextW, SetBkMode, SetTextColor, DT_LEFT, DT_SINGLELINE,
                    DT_VCENTER, TRANSPARENT,
                };
                let font = CreateFontW(
                    14, 0, 0, 0, 600, 0, 0, 0, 0, 0, 0, 5, 0,
                    &HSTRING::from("Segoe UI"),
                );
                let old_f = SelectObject(mem_dc, font);
                let _ = SetBkMode(mem_dc, TRANSPARENT);
                let _ = SetTextColor(mem_dc, COLORREF(0x00F1F5F9));
                let mut tr = RECT {
                    left: 26,
                    top: 0,
                    right: w - 10,
                    bottom: h,
                };
                let mut wide: Vec<u16> = txt.encode_utf16().collect();
                let _ = DrawTextW(mem_dc, &mut wide, &mut tr, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                SelectObject(mem_dc, old_f);
                let _ = DeleteObject(font);
                // Ensure text pixels have opaque alpha in the 32-bit DIB
                if !bits.is_null() {
                    let px = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
                    for p in px.iter_mut() {
                        if (*p & 0xFF00_0000) == 0 && (*p & 0x00FF_FFFF) != 0 {
                            *p |= 0xFF00_0000;
                        }
                    }
                }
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
    if GdipCreatePen1(border_argb, 1.35, UnitPixel, &mut pen) == GpStatus(0) && !pen.is_null() {
        let _ = GdipDrawPath(g, pen, path);
        let _ = GdipDeletePen(pen);
    }
    let _ = GdipDeletePath(path);
}

unsafe fn draw_waveform(
    g: *mut windows::Win32::Graphics::GdiPlus::GpGraphics,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    bars: &[f32; NUM_BARS],
) {
    let bar_w = 3.4f32;
    let gap = 3.6f32;
    let total_w = (NUM_BARS as f32) * bar_w + ((NUM_BARS - 1) as f32) * gap;
    let x0 = x + (w - total_w) / 2.0;
    let cy = y + h / 2.0;
    let max_h = (h - 10.0).clamp(8.0, 23.0);

    let mut brush = ptr::null_mut();
    if GdipCreateSolidFill(argb(245, 255, 255, 255), &mut brush) != GpStatus(0) || brush.is_null() {
        return;
    }
    for (i, &lvl) in bars.iter().enumerate() {
        let bh = 3.4 + lvl.clamp(0.0, 1.0) * (max_h - 3.4);
        let bx = x0 + (i as f32) * (bar_w + gap);
        let by = cy - bh / 2.0;
        let r = bar_w / 2.0;
        if bh <= bar_w + 0.6 {
            let _ = GdipFillEllipse(g, brush as *mut GpBrush, bx, by, bar_w, bh);
        } else {
            let mut p = ptr::null_mut();
            if GdipCreatePath(FillModeWinding, &mut p) == GpStatus(0) && !p.is_null() {
                let d = r * 2.0;
                let _ = GdipAddPathArc(p, bx, by, d, d, 180.0, 180.0);
                let _ = GdipAddPathArc(p, bx, by + bh - d, d, d, 0.0, 180.0);
                let _ = GdipClosePathFigure(p);
                let _ = GdipFillPath(g, brush as *mut GpBrush, p);
                let _ = GdipDeletePath(p);
            }
        }
    }
    let _ = GdipDeleteBrush(brush as *mut GpBrush);
}

unsafe fn draw_spinner(
    g: *mut windows::Win32::Graphics::GdiPlus::GpGraphics,
    cx: f32,
    cy: f32,
    radius: f32,
    angle_deg: f32,
) {
    use windows::Win32::Graphics::GdiPlus::GdipSetPenStartCap;
    let spokes = 8;
    let inner = radius * 0.42;
    for i in 0..spokes {
        let deg = angle_deg + (i as f32) * (360.0 / spokes as f32);
        let rad = deg.to_radians();
        let alpha = (55.0 + 200.0 * ((i + 1) as f32 / spokes as f32)) as u8;
        let mut pen = ptr::null_mut();
        if GdipCreatePen1(argb(alpha, 255, 255, 255), 1.9, UnitPixel, &mut pen) == GpStatus(0) && !pen.is_null() {
            let _ = GdipSetPenStartCap(pen, LineCapRound);
            let x1 = cx + rad.cos() * inner;
            let y1 = cy + rad.sin() * inner;
            let x2 = cx + rad.cos() * radius;
            let y2 = cy + rad.sin() * radius;
            let _ = GdipDrawLine(g, pen, x1, y1, x2, y2);
            let _ = GdipDeletePen(pen);
        }
    }
    let _ = GdipDrawEllipse;
}
