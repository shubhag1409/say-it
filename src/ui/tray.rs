//! Native Win32 system tray icon and popup menu via `Shell_NotifyIconW`.

use crate::ui::WM_APP_TRAY;
use std::ptr;
use std::sync::Mutex;
use windows::core::{PCWSTR, HSTRING};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, LoadIconW, SetForegroundWindow,
    TrackPopupMenu, HICON, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN,
};

pub const IDM_STATUS: u32 = 1001;
pub const IDM_OPEN_DASHBOARD: u32 = 1002;
pub const IDM_TOGGLE_IDLE_PILL: u32 = 1003;
pub const IDM_TOGGLE_STARTUP: u32 = 1004;
pub const IDM_RELOAD_MODEL: u32 = 1005;
pub const IDM_QUIT: u32 = 1006;

pub struct TrayIcon {
    hwnd: HWND,
    icon: HICON,
    status: Mutex<String>,
}

impl TrayIcon {
    pub fn create(hwnd: HWND) -> Self {
        unsafe {
            let hmod = GetModuleHandleW(None).unwrap_or_default();
            // Resource ID 1 embedded by launcher/wispr_byte.rc
            let icon = LoadIconW(hmod, PCWSTR(1 as *const u16))
                .or_else(|_| LoadIconW(None, windows::Win32::UI::WindowsAndMessaging::IDI_APPLICATION))
                .unwrap_or_default();

            let mut nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: 1,
                uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
                uCallbackMessage: WM_APP_TRAY,
                hIcon: icon,
                ..Default::default()
            };
            write_tip(&mut nid.szTip, "Wispr Byte — Hold Ctrl + Alt to dictate");
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);

            Self {
                hwnd,
                icon,
                status: Mutex::new("Loading Moonshine...".to_string()),
            }
        }
    }

    pub fn set_status(&self, status: &str) {
        if let Ok(mut s) = self.status.lock() {
            *s = status.to_string();
        }
        unsafe {
            let mut nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: 1,
                uFlags: NIF_TIP,
                ..Default::default()
            };
            let full = format!("Wispr Byte — {status}");
            write_tip(&mut nid.szTip, &full);
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    pub fn show_context_menu(&self, show_idle_pill: bool, run_at_startup: bool) {
        let status_copy = self
            .status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| "Wispr Byte".to_string());
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return;
            };
            let st_txt = HSTRING::from(status_copy.as_str());
            let open_txt = HSTRING::from("Open Wispr Byte Dashboard");
            let pill_txt = HSTRING::from("Show Mini Pill When Idle");
            let boot_txt = HSTRING::from("Run Automatically at Startup");
            let reload_txt = HSTRING::from("Reload Speech Model");
            let quit_txt = HSTRING::from("Quit Wispr Byte");

            let _ = AppendMenuW(menu, windows::Win32::UI::WindowsAndMessaging::MF_GRAYED | MF_STRING, IDM_STATUS as usize, &st_txt);
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(menu, MF_STRING, IDM_OPEN_DASHBOARD as usize, &open_txt);
            let _ = AppendMenuW(
                menu,
                MF_STRING | if show_idle_pill { MF_CHECKED } else { MF_UNCHECKED },
                IDM_TOGGLE_IDLE_PILL as usize,
                &pill_txt,
            );
            let _ = AppendMenuW(
                menu,
                MF_STRING | if run_at_startup { MF_CHECKED } else { MF_UNCHECKED },
                IDM_TOGGLE_STARTUP as usize,
                &boot_txt,
            );
            let _ = AppendMenuW(menu, MF_STRING, IDM_RELOAD_MODEL as usize, &reload_txt);
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(menu, MF_STRING, IDM_QUIT as usize, &quit_txt);

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(self.hwnd);
            let _ = TrackPopupMenu(menu, TPM_BOTTOMALIGN | TPM_LEFTALIGN, pt.x, pt.y, 0, self.hwnd, None);
            let _ = DestroyMenu(menu);
            let _ = ptr::NonNull::<u8>::dangling();
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        unsafe {
            let nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: 1,
                ..Default::default()
            };
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            let _ = self.icon;
        }
    }
}

fn write_tip(dst: &mut [u16; 128], text: &str) {
    dst.fill(0);
    for (i, u) in text.encode_utf16().take(127).enumerate() {
        dst[i] = u;
    }
}
