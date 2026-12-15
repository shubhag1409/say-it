//! Safe Win32 modifier release and Unicode SendInput / clipboard-preserving Ctrl+V injection.

use crate::hotkey::{
    send_mask_key, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL,
    VK_RETURN, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, WISPR_INJECT_TAG,
};
use crate::win_context::{get_active_window_context, ActiveWindowContext};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, VIRTUAL_KEY,
};

const CF_UNICODETEXT: u32 = 13;
const VK_V: u16 = 0x56;
const CLIPBOARD_SNAPSHOT_BUDGET_MS: u128 = 120;
const CLIPBOARD_SNAPSHOT_MAX_BYTES: usize = 16 * 1024 * 1024;
static PASTE_GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn clipboard_format_is_copyable(format: u32) -> bool {
    const CF_BITMAP: u32 = 2;
    const CF_METAFILEPICT: u32 = 3;
    const CF_PALETTE: u32 = 9;
    const CF_ENHMETAFILE: u32 = 14;
    !matches!(format, CF_BITMAP | CF_METAFILEPICT | CF_PALETTE | CF_ENHMETAFILE)
        && !(0x0080..=0x008F).contains(&format)
        && !(0x0200..=0x03FF).contains(&format)
}

enum ClipboardBackup {
    Snapshot(Vec<(u32, Vec<u8>)>),
    Text(String),
}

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

fn capture_clipboard_backup() -> Option<ClipboardBackup> {
    let started = Instant::now();
    unsafe {
        for _ in 0..5 {
            if OpenClipboard(HWND::default()).is_ok() {
                let mut formats = Vec::new();
                let mut total_bytes = 0usize;
                let mut overflow = false;
                let mut fmt = EnumClipboardFormats(0);
                while fmt != 0 {
                    if started.elapsed().as_millis() > CLIPBOARD_SNAPSHOT_BUDGET_MS {
                        overflow = true;
                        break;
                    }
                    if clipboard_format_is_copyable(fmt) {
                        if let Ok(h) = GetClipboardData(fmt) {
                            let hg = HGLOBAL(h.0);
                            let sz = GlobalSize(hg);
                            if sz > 0 {
                                if total_bytes.saturating_add(sz) > CLIPBOARD_SNAPSHOT_MAX_BYTES {
                                    overflow = true;
                                    break;
                                }
                                let ptr = GlobalLock(hg);
                                if !ptr.is_null() {
                                    let bytes =
                                        std::slice::from_raw_parts(ptr as *const u8, sz).to_vec();
                                    let _ = GlobalUnlock(hg);
                                    total_bytes += bytes.len();
                                    formats.push((fmt, bytes));
                                }
                            }
                        }
                    }
                    fmt = EnumClipboardFormats(fmt);
                }

                if !overflow && !formats.is_empty() {
                    let _ = CloseClipboard();
                    return Some(ClipboardBackup::Snapshot(formats));
                }

                let text_fallback = if IsClipboardFormatAvailable(CF_UNICODETEXT).is_ok() {
                    GetClipboardData(CF_UNICODETEXT).ok().and_then(|h| {
                        let ptr = GlobalLock(HGLOBAL(h.0));
                        if ptr.is_null() {
                            None
                        } else {
                            let wptr = ptr as *const u16;
                            let mut len = 0;
                            while *wptr.add(len) != 0 {
                                len += 1;
                            }
                            let txt =
                                String::from_utf16_lossy(std::slice::from_raw_parts(wptr, len));
                            let _ = GlobalUnlock(HGLOBAL(h.0));
                            Some(txt)
                        }
                    })
                } else {
                    None
                };
                let _ = CloseClipboard();
                return text_fallback.map(ClipboardBackup::Text);
            }
            thread::sleep(Duration::from_millis(8));
        }
    }
    None
}

fn restore_clipboard_backup(backup: ClipboardBackup, expected_gen: u64) {
    if PASTE_GENERATION.load(Ordering::Acquire) != expected_gen {
        return;
    }
    match backup {
        ClipboardBackup::Text(prev) => {
            let _ = set_clipboard_text(&prev);
        }
        ClipboardBackup::Snapshot(formats) => unsafe {
            for _ in 0..5 {
                if PASTE_GENERATION.load(Ordering::Acquire) != expected_gen {
                    return;
                }
                if OpenClipboard(HWND::default()).is_ok() {
                    let _ = EmptyClipboard();
                    for (fmt, data) in &formats {
                        if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, data.len()) {
                            let ptr = GlobalLock(hmem);
                            if !ptr.is_null() {
                                ptr::copy_nonoverlapping(
                                    data.as_ptr(),
                                    ptr as *mut u8,
                                    data.len(),
                                );
                                let _ = GlobalUnlock(hmem);
                                if SetClipboardData(*fmt, HANDLE(hmem.0)).is_err() {
                                    let _ = GlobalFree(hmem);
                                }
                            } else {
                                let _ = GlobalFree(hmem);
                            }
                        }
                    }
                    let _ = CloseClipboard();
                    return;
                }
                thread::sleep(Duration::from_millis(8));
            }
        },
    }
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

pub fn copy_text_to_clipboard(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    set_clipboard_text(text)
}

pub fn is_same_target_window(expected: &ActiveWindowContext, current: &ActiveWindowContext) -> bool {
    if expected.hwnd == 0 {
        return current.hwnd != 0;
    }
    if current.hwnd != expected.hwnd {
        return false;
    }
    if !expected.process_name.is_empty()
        && !current.process_name.is_empty()
        && expected.process_name != current.process_name
    {
        return false;
    }
    if (expected.ui_id.contains("::") || current.ui_id.contains("::"))
        && expected.ui_id != current.ui_id
    {
        return false;
    }
    true
}

pub fn is_foreground_target_still_active(expected: &ActiveWindowContext) -> bool {
    let current = get_active_window_context();
    is_same_target_window(expected, &current)
}

pub fn should_use_shift_enter_for_newline(ctx: &ActiveWindowContext) -> bool {
    !ctx.is_legacy_console
}

pub fn build_unicode_inputs(text: &str, use_shift_enter: bool) -> Vec<INPUT> {
    if text.is_empty() {
        return Vec::new();
    }
    let norm = text.replace("\r\n", "\n");
    let mut inputs = Vec::with_capacity(norm.len() * 2);

    for ch in norm.chars() {
        if ch == '\n' {
            if use_shift_enter {
                inputs.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(VK_LSHIFT),
                            wScan: 0,
                            dwFlags: Default::default(),
                            time: 0,
                            dwExtraInfo: WISPR_INJECT_TAG,
                        },
                    },
                });
            }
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
            if use_shift_enter {
                inputs.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(VK_LSHIFT),
                            wScan: 0,
                            dwFlags: KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: WISPR_INJECT_TAG,
                        },
                    },
                });
            }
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
    inputs
}

pub fn send_unicode_text_with_mode(text: &str, use_shift_enter: bool) {
    let inputs = build_unicode_inputs(text, use_shift_enter);
    if inputs.is_empty() {
        return;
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
    if !is_foreground_target_still_active(ctx) {
        return "aborted_focus_changed";
    }

    release_stuck_modifiers();

    // Recheck active window right after releasing modifiers (which can wait up to 250ms).
    if !is_foreground_target_still_active(ctx) {
        return "aborted_focus_changed";
    }

    let shift_enter = should_use_shift_enter_for_newline(ctx);
    let use_paste =
        (text.chars().count() > paste_threshold_chars || text.contains('\n')) && !ctx.is_legacy_console;
    if !use_paste {
        send_unicode_text_with_mode(text, shift_enter);
        return "sendinput";
    }

    let paste_gen = PASTE_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let prev_clip = if restore_clipboard {
        capture_clipboard_backup()
    } else {
        None
    };

    if !set_clipboard_text(text) {
        if !is_foreground_target_still_active(ctx) {
            return "aborted_focus_changed";
        }
        send_unicode_text_with_mode(text, shift_enter);
        return "sendinput";
    }

    thread::sleep(Duration::from_millis(15));
    // Recheck right before sending Ctrl+V so pasted text never lands in a newly switched window.
    if !is_foreground_target_still_active(ctx) {
        if restore_clipboard {
            if let Some(prev) = prev_clip {
                restore_clipboard_backup(prev, paste_gen);
            }
        }
        return "aborted_focus_changed";
    }
    send_ctrl_v();

    if restore_clipboard {
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(180));
            if let Some(prev) = prev_clip {
                restore_clipboard_backup(prev, paste_gen);
            }
        });
    }
    "clipboard_paste"
}
