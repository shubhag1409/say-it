//! Active window/browser UI classification, IUIAutomation text inspection, and Windows Startup helper.

use std::path::PathBuf;
use windows::core::{Interface, HSTRING, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, MAX_PATH};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTextPattern,
    IUIAutomationValuePattern, TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start,
    UIA_TextPatternId, UIA_ValuePatternId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
};

#[derive(Debug, Clone)]
pub struct ActiveWindowContext {
    pub hwnd: isize,
    pub process_name: String,
    pub window_title: String,
    pub ui_id: String,
    pub display_name: String,
    pub category: String,
    pub is_legacy_console: bool,
}

const BROWSER_PROCESSES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "brave.exe",
    "firefox.exe",
    "opera.exe",
    "arc.exe",
    "vivaldi.exe",
];

const WEB_UI_SIGNATURES: &[(&str, &str, &str)] = &[
    ("gmail", "gmail", "email"),
    ("outlook", "outlook", "email"),
    ("proton mail", "protonmail", "email"),
    ("whatsapp", "whatsapp", "chat"),
    ("slack", "slack", "chat"),
    ("discord", "discord", "chat"),
    ("telegram", "telegram", "chat"),
    ("microsoft teams", "teams", "chat"),
    ("google docs", "google_docs", "document"),
    ("notion", "notion", "document"),
    ("github", "github", "code"),
    ("gitlab", "gitlab", "code"),
    ("chatgpt", "chatgpt", "chat"),
    ("claude", "claude", "chat"),
    ("gemini", "gemini", "chat"),
    ("linkedin", "linkedin", "email"),
];

pub fn classify_ui_context(process_name: &str, window_title: &str) -> (String, String, String) {
    let proc = if process_name.is_empty() {
        "unknown.exe".to_string()
    } else {
        process_name.to_lowercase()
    };
    let title_l = window_title.to_lowercase();

    let (base_display, base_cat) = match proc.as_str() {
        "code.exe" => ("Visual Studio Code", "code"),
        "cursor.exe" => ("Cursor", "code"),
        "windsurf.exe" => ("Windsurf", "code"),
        "pycharm64.exe" => ("PyCharm", "code"),
        "devenv.exe" => ("Visual Studio", "code"),
        "notepad++.exe" => ("Notepad++", "code"),
        "windowsterminal.exe" | "wt.exe" => ("Windows Terminal", "terminal"),
        "powershell.exe" => ("PowerShell", "terminal"),
        "pwsh.exe" => ("PowerShell 7", "terminal"),
        "cmd.exe" => ("Command Prompt", "terminal"),
        "slack.exe" => ("Slack", "chat"),
        "discord.exe" => ("Discord", "chat"),
        "teams.exe" | "ms-teams.exe" => ("Microsoft Teams", "chat"),
        "whatsapp.exe" => ("WhatsApp", "chat"),
        "telegram.exe" => ("Telegram", "chat"),
        "outlook.exe" | "olk.exe" => ("Outlook", "email"),
        "winword.exe" => ("Microsoft Word", "document"),
        "notepad.exe" => ("Notepad", "document"),
        "obsidian.exe" => ("Obsidian", "document"),
        "notion.exe" => ("Notion", "document"),
        "chrome.exe" => ("Google Chrome", "browser"),
        "msedge.exe" => ("Microsoft Edge", "browser"),
        "brave.exe" => ("Brave", "browser"),
        "firefox.exe" => ("Firefox", "browser"),
        "arc.exe" => ("Arc", "browser"),
        _ => ("Application", "general"),
    };

    let pretty_base = if base_display == "Application" {
        let stem = proc.strip_suffix(".exe").unwrap_or(&proc);
        let mut cs = stem.chars();
        match cs.next() {
            Some(c) => format!("{}{}", c.to_uppercase(), cs.as_str()),
            None => "Unknown App".to_string(),
        }
    } else {
        base_display.to_string()
    };

    if BROWSER_PROCESSES.contains(&proc.as_str()) {
        for (kw, slug, cat) in WEB_UI_SIGNATURES {
            if title_l.contains(kw) {
                let pretty_site = slug
                    .split('_')
                    .map(|p| {
                        let mut cs = p.chars();
                        match cs.next() {
                            Some(c) => format!("{}{}", c.to_uppercase(), cs.as_str()),
                            None => String::new(),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                return (
                    format!("{proc}::{slug}"),
                    format!("{pretty_site} ({pretty_base})"),
                    (*cat).to_string(),
                );
            }
        }
        return (proc, pretty_base, "browser".to_string());
    }

    (proc, pretty_base, base_cat.to_string())
}

pub fn default_flags_for_category(category: &str) -> (bool, bool, bool) {
    match category {
        "terminal" => (false, true, true),
        "code" => (false, true, false),
        _ => (true, false, false),
    }
}

pub fn get_active_window_context() -> ActiveWindowContext {
    unsafe {
        let hwnd = GetForegroundWindow();
        let mut pid: u32 = 0;
        if !hwnd.0.is_null() {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        let proc_name = get_process_name_from_pid(pid);
        let title = get_window_title(hwnd);
        let (ui_id, display_name, category) = classify_ui_context(&proc_name, &title);
        let is_legacy_console = matches!(proc_name.as_str(), "cmd.exe" | "conhost.exe");
        ActiveWindowContext {
            hwnd: hwnd.0 as isize,
            process_name: proc_name,
            window_title: title,
            ui_id,
            display_name,
            category,
            is_legacy_console,
        }
    }
}

unsafe fn get_process_name_from_pid(pid: u32) -> String {
    if pid == 0 {
        return "unknown.exe".to_string();
    }
    let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
        return "unknown.exe".to_string();
    };
    let mut buf = [0u16; MAX_PATH as usize * 2];
    let mut size = buf.len() as u32;
    let ok = QueryFullProcessImageNameW(
        handle,
        PROCESS_NAME_WIN32,
        PWSTR(buf.as_mut_ptr()),
        &mut size,
    )
    .is_ok();
    let _ = CloseHandle(handle);
    if ok && size > 0 {
        let full = String::from_utf16_lossy(&buf[..size as usize]);
        if let Some(name) = PathBuf::from(full).file_name() {
            return name.to_string_lossy().to_lowercase();
        }
    }
    "unknown.exe".to_string()
}

unsafe fn get_window_title(hwnd: HWND) -> String {
    if hwnd.0.is_null() {
        return String::new();
    }
    let len = GetWindowTextLengthW(hwnd);
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize) + 2];
    let copied = GetWindowTextW(hwnd, &mut buf);
    String::from_utf16_lossy(&buf[..copied.max(0) as usize]).trim().to_string()
}

unsafe fn read_text_from_uia_elem(elem: &IUIAutomationElement, max_chars: i32) -> Option<String> {
    if elem.CurrentIsPassword().is_ok_and(|b| b.as_bool()) {
        return None;
    }
    if let Ok(tp_unk) = elem.GetCurrentPattern(UIA_TextPatternId) {
        if let Ok(tp) = tp_unk.cast::<IUIAutomationTextPattern>() {
            if let Ok(range) = tp.DocumentRange() {
                if let Ok(txt) = range.GetText(max_chars) {
                    return Some(txt.to_string());
                }
            }
        }
    }
    if let Ok(vp_unk) = elem.GetCurrentPattern(UIA_ValuePatternId) {
        if let Ok(vp) = vp_unk.cast::<IUIAutomationValuePattern>() {
            if let Ok(txt) = vp.CurrentValue() {
                let s = txt.to_string();
                let clipped: String = s.chars().take(max_chars.max(0) as usize).collect();
                return Some(clipped);
            }
        }
    }
    None
}

unsafe fn read_before_caret_from_uia_elem(
    elem: &IUIAutomationElement,
    max_chars: usize,
) -> Option<String> {
    if elem.CurrentIsPassword().is_ok_and(|b| b.as_bool()) {
        return None;
    }
    if let Ok(tp_unk) = elem.GetCurrentPattern(UIA_TextPatternId) {
        if let Ok(tp) = tp_unk.cast::<IUIAutomationTextPattern>() {
            if let Ok(sel_arr) = tp.GetSelection() {
                let len = sel_arr.Length().unwrap_or(0);
                if len > 0 {
                    if let (Ok(sel_range), Ok(doc_range)) =
                        (sel_arr.GetElement(0), tp.DocumentRange())
                    {
                        if doc_range
                            .MoveEndpointByRange(
                                TextPatternRangeEndpoint_End,
                                &sel_range,
                                TextPatternRangeEndpoint_Start,
                            )
                            .is_ok()
                        {
                            if let Ok(txt) = doc_range.GetText(-1) {
                                let s = txt.to_string();
                                return Some(tail_chars(&s, max_chars));
                            }
                        }
                    }
                }
            }
            if let Ok(range) = tp.DocumentRange() {
                if let Ok(txt) = range.GetText(-1) {
                    let s = txt.to_string();
                    return Some(tail_chars(&s, max_chars));
                }
            }
        }
    }
    if let Ok(vp_unk) = elem.GetCurrentPattern(UIA_ValuePatternId) {
        if let Ok(vp) = vp_unk.cast::<IUIAutomationValuePattern>() {
            if let Ok(txt) = vp.CurrentValue() {
                return Some(tail_chars(&txt.to_string(), max_chars));
            }
        }
    }
    None
}

fn tail_chars(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        s.to_string()
    } else {
        s.chars().skip(total - max_chars).collect()
    }
}

pub fn read_focused_element_text(max_chars: i32) -> Option<(String, String)> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let auto: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
        let elem = auto.GetFocusedElement().ok()?;
        if elem.CurrentIsPassword().is_ok_and(|b| b.as_bool()) {
            return None;
        }

        let ct = elem.CurrentControlType().map(|v| v.0).unwrap_or(0);
        let aid = elem.CurrentAutomationId().map(|b| b.to_string()).unwrap_or_default();
        let name = elem.CurrentName().map(|b| b.to_string()).unwrap_or_default();
        let sig = format!("{ct}|{aid}|{}", &name[..name.len().min(40)]);

        if let Some(txt) = read_text_from_uia_elem(&elem, max_chars) {
            return Some((txt, sig));
        }

        // Chromium, Electron, and Office frequently expose TextPattern 1..4 levels above focus.
        if let Ok(walker) = auto.ControlViewWalker() {
            let mut cur = elem;
            for _ in 0..4 {
                let Ok(parent) = walker.GetParentElement(&cur) else {
                    break;
                };
                if let Some(txt) = read_text_from_uia_elem(&parent, max_chars) {
                    return Some((txt, sig));
                }
                cur = parent;
            }
        }
    }
    None
}

pub fn read_caret_text_before(max_chars: usize) -> Option<String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let auto: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
        let elem = auto.GetFocusedElement().ok()?;
        if elem.CurrentIsPassword().is_ok_and(|b| b.as_bool()) {
            return None;
        }
        if let Some(txt) = read_before_caret_from_uia_elem(&elem, max_chars) {
            return Some(txt);
        }
        if let Ok(walker) = auto.ControlViewWalker() {
            let mut cur = elem;
            for _ in 0..4 {
                let Ok(parent) = walker.GetParentElement(&cur) else {
                    break;
                };
                if let Some(txt) = read_before_caret_from_uia_elem(&parent, max_chars) {
                    return Some(txt);
                }
                cur = parent;
            }
        }
    }
    None
}

pub fn extract_screen_keyterms(
    window_title: &str,
    text_before: Option<&str>,
    limit: usize,
) -> Vec<String> {
    const STOP: &[&str] = &[
        "Google", "Chrome", "Microsoft", "Edge", "Brave", "Firefox", "Visual", "Studio", "Code",
        "Inbox", "Compose", "Untitled", "Document", "Window", "Windows", "PowerShell", "Terminal",
        "Slack", "Discord", "Notion", "Obsidian", "WhatsApp", "Telegram", "Outlook", "The",
        "This", "That", "With", "From", "Your", "Please", "Thanks", "Hello", "Today",
    ];
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for source in [Some(window_title), text_before].into_iter().flatten() {
        for raw in source.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
            let tok = raw.trim_matches(|c: char| c == '_' || c == '-');
            let len = tok.chars().count();
            if !(3..=28).contains(&len) || STOP.contains(&tok) {
                continue;
            }
            let has_upper = tok.chars().any(|c| c.is_uppercase());
            let has_inner_upper = tok.chars().skip(1).any(|c| c.is_uppercase());
            let is_snake = tok.contains('_');
            if !(has_upper || is_snake) {
                continue;
            }
            // Prioritize CamelCase, snake_case, acronyms, and capitalized proper nouns.
            let _ = has_inner_upper;
            let low = tok.to_lowercase();
            if seen.insert(low) {
                out.push(tok.to_string());
                if out.len() >= limit {
                    return out;
                }
            }
        }
    }
    out
}

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "SayIt";
const LEGACY_RUN_VALUE: &str = "WisprByte";

pub fn is_startup_enabled() -> bool {
    unsafe {
        let mut hkey = HKEY::default();
        let sub = HSTRING::from(RUN_SUBKEY);
        if RegOpenKeyExW(HKEY_CURRENT_USER, &sub, 0, KEY_READ, &mut hkey).is_err() {
            return false;
        }
        let val = HSTRING::from(RUN_VALUE);
        let mut sz: u32 = 0;
        let ok = RegQueryValueExW(hkey, &val, None, None, None, Some(&mut sz)).is_ok() && sz > 2;
        let _ = RegCloseKey(hkey);
        ok
    }
}

pub fn set_startup_enabled(enabled: bool) -> bool {
    unsafe {
        let mut hkey = HKEY::default();
        let sub = HSTRING::from(RUN_SUBKEY);
        if RegOpenKeyExW(HKEY_CURRENT_USER, &sub, 0, KEY_SET_VALUE, &mut hkey).is_err() {
            return false;
        }
        let val = HSTRING::from(RUN_VALUE);
        let legacy_val = HSTRING::from(LEGACY_RUN_VALUE);
        let _ = RegDeleteValueW(hkey, &legacy_val);
        let ok = if enabled {
            let exe = std::env::current_exe()
                .map(|p| format!("\"{}\"", p.display()))
                .unwrap_or_else(|_| "\"C:\\Users\\shubh\\projects\\say-it\\desktop\\dist\\Say it.exe\"".to_string());
            let mut wide: Vec<u16> = exe.encode_utf16().chain(std::iter::once(0)).collect();
            let byte_slice = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            let res = RegSetValueExW(hkey, &val, 0, REG_SZ, Some(byte_slice)).is_ok();
            let _ = &mut wide;
            res
        } else {
            let _ = RegDeleteValueW(hkey, &val);
            true
        };
        let _ = RegCloseKey(hkey);
        ok
    }
}
