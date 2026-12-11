//! Safe Win32 modifier release and Unicode SendInput / clipboard-preserving Ctrl+V injection.

use crate::hotkey::{
    send_mask_key, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL,
    VK_RETURN, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, WISPR_INJECT_TAG,
};
use crate::win_context::ActiveWindowContext;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, VIRTUAL_KEY,
};

const CF_UNICODETEXT: u32 = 13;
const VK_V: u16 = 0x56;

fn is_key_down(vk: u16) -> bool {
    unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

pub fn release_stuck_modifiers() {
    let deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < deadline {
        if ![VK_LCONTROL, VK_RCONTROL, VK_LWIN, VK_RWIN, VK_LMENU, VK_RMENU]
            .iter()
            .any(|&vk| is_key_down(vk))
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    if is_key_down(VK_LWIN) || is_key_down(VK_RWIN) || is_key_down(VK_LMENU) || is_key_down(VK_RMENU) {
        send_mask_key();
    }

    let watch = [
        VK_LCONTROL, VK_RCONTROL, VK_CONTROL, VK_LWIN, VK_RWIN,
        VK_LMENU, VK_RMENU, VK_MENU, VK_LSHIFT, VK_RSHIFT, VK_SHIFT,
    ];
    let mut ups = Vec::new();
    for vk in watch {
        if is_key_down(vk) {
            ups.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(vk),
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: WISPR_INJECT_TAG,
                    },
                },
            });
        }
    }
    if !ups.is_empty() {
        unsafe {
            SendInput(&ups, std::mem::size_of::<INPUT>() as i32);
        }
        thread::sleep(Duration::from_millis(15));
    }
}

fn get_clipboard_text() -> Option<String> {
    unsafe {
        for _ in 0..5 {
            if OpenClipboard(HWND::default()).is_ok() {
                let res = if IsClipboardFormatAvailable(CF_UNICODETEXT).is_ok() {
                    if let Ok(h) = GetClipboardData(CF_UNICODETEXT) {
                        let ptr = GlobalLock(HGLOBAL(h.0));
                        if !ptr.is_null() {
                            let wptr = ptr as *const u16;
                            let mut len = 0;
                            while *wptr.add(len) != 0 {
                                len += 1;
                            }
                            let txt = String::from_utf16_lossy(std::slice::from_raw_parts(wptr, len));
                            let _ = GlobalUnlock(HGLOBAL(h.0));
                            Some(txt)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                let _ = CloseClipboard();
                return res;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    None
}

fn set_clipboard_text(text: &str) -> bool {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = wide.len() * 2;
    unsafe {
        for _ in 0..5 {
            if OpenClipboard(HWND::default()).is_ok() {
                let _ = EmptyClipboard();
                if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) {
                    let ptr = GlobalLock(hmem);
                    if !ptr.is_null() {
                        ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr as *mut u8, byte_len);
                        let _ = GlobalUnlock(hmem);
                        if SetClipboardData(CF_UNICODETEXT, HANDLE(hmem.0)).is_ok() {
                            let _ = CloseClipboard();
                            return true;
                        }
                    }
                    let _ = GlobalFree(hmem);
                }
                let _ = CloseClipboard();
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    false
}

pub fn send_unicode_text(text: &str) {
    if text.is_empty() {
        return;
    }
    let norm = text.replace("\r\n", "\n");
    let mut inputs = Vec::with_capacity(norm.len() * 2);

    for ch in norm.chars() {
        if ch == '\n' {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(VK_RETURN),
                        wScan: 0,
                        dwFlags: Default::default(),
                        time: 0,
                        dwExtraInfo: WISPR_INJECT_TAG,
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(VK_RETURN),
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: WISPR_INJECT_TAG,
                    },
                },
            });
            continue;
        }
        let mut units = [0u16; 2];
        for u in ch.encode_utf16(&mut units) {
            let code_unit = *u;
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: code_unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: WISPR_INJECT_TAG,
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: code_unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: WISPR_INJECT_TAG,
                    },
                },
            });
        }
    }

    for chunk in inputs.chunks(120) {
        unsafe {
            SendInput(chunk, std::mem::size_of::<INPUT>() as i32);
        }
        thread::sleep(Duration::from_millis(4));
    }
}

fn send_ctrl_v() {
    let seq = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(VK_LCONTROL),
                    wScan: 0,
                    dwFlags: Default::default(),
                    time: 0,
                    dwExtraInfo: WISPR_INJECT_TAG,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(VK_V),
                    wScan: 0,
                    dwFlags: Default::default(),
                    time: 0,
                    dwExtraInfo: WISPR_INJECT_TAG,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(VK_V),
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: WISPR_INJECT_TAG,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(VK_LCONTROL),
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: WISPR_INJECT_TAG,
                },
            },
        },
    ];
    unsafe {
        SendInput(&seq, std::mem::size_of::<INPUT>() as i32);
    }
}

pub fn inject_text(
    text: &str,
    ctx: &ActiveWindowContext,
    paste_threshold_chars: usize,
    restore_clipboard: bool,
) -> &'static str {
    if text.is_empty() {
        return "noop";
    }
    release_stuck_modifiers();

    let use_paste = text.chars().count() > paste_threshold_chars && !ctx.is_legacy_console;
    if !use_paste {
        send_unicode_text(text);
        return "sendinput";
    }

    let prev_clip = if restore_clipboard {
        get_clipboard_text()
    } else {
        None
    };

    if !set_clipboard_text(text) {
        send_unicode_text(text);
        return "sendinput";
    }

    thread::sleep(Duration::from_millis(25));
    send_ctrl_v();

    if restore_clipboard {
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(180));
            if let Some(prev) = prev_clip {
                let _ = set_clipboard_text(&prev);
            }
        });
    }
    "clipboard_paste"
}
