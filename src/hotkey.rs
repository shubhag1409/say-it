//! Low-level Win32 WH_KEYBOARD_LL hook supporting Ctrl+Alt (default), menu suppression, and edit observation.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Instant;
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, ToUnicode, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
    KEYEVENTF_KEYUP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PostThreadMessageW, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
    WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

pub const VK_BACK: u16 = 0x08;
pub const VK_TAB: u16 = 0x09;
pub const VK_RETURN: u16 = 0x0D;
pub const VK_SHIFT: u16 = 0x10;
pub const VK_CONTROL: u16 = 0x11;
pub const VK_MENU: u16 = 0x12;
pub const VK_ESCAPE: u16 = 0x1B;
pub const VK_SPACE: u16 = 0x20;
pub const VK_END: u16 = 0x23;
pub const VK_HOME: u16 = 0x24;
pub const VK_LEFT: u16 = 0x25;
pub const VK_RIGHT: u16 = 0x27;
pub const VK_DELETE: u16 = 0x2E;
pub const VK_LWIN: u16 = 0x5B;
pub const VK_RWIN: u16 = 0x5C;
pub const VK_LSHIFT: u16 = 0xA0;
pub const VK_RSHIFT: u16 = 0xA1;
pub const VK_LCONTROL: u16 = 0xA2;
pub const VK_RCONTROL: u16 = 0xA3;
pub const VK_LMENU: u16 = 0xA4;
pub const VK_RMENU: u16 = 0xA5;
pub const VK_F8: u16 = 0x77;
pub const VK_MASK_KEY: u16 = 0xE8;
pub const WISPR_INJECT_TAG: usize = 0x57495350;

fn is_ctrl(vk: u16) -> bool {
    matches!(vk, VK_CONTROL | VK_LCONTROL | VK_RCONTROL)
}
fn is_win(vk: u16) -> bool {
    matches!(vk, VK_LWIN | VK_RWIN)
}
fn is_shift(vk: u16) -> bool {
    matches!(vk, VK_SHIFT | VK_LSHIFT | VK_RSHIFT)
}
fn is_alt(vk: u16) -> bool {
    matches!(vk, VK_MENU | VK_LMENU | VK_RMENU)
}
fn is_hands_free_key(vk: u16) -> bool {
    is_ctrl(vk) || is_alt(vk) || is_shift(vk)
}
pub fn is_modifier(vk: u16) -> bool {
    is_ctrl(vk) || is_win(vk) || is_shift(vk) || is_alt(vk)
}

pub fn send_mask_key() {
    unsafe {
        let down = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(VK_MASK_KEY),
                    wScan: 0,
                    dwFlags: Default::default(),
                    time: 0,
                    dwExtraInfo: WISPR_INJECT_TAG,
                },
            },
        };
        let up = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(VK_MASK_KEY),
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: WISPR_INJECT_TAG,
                },
            },
        };
        SendInput(&[down, up], std::mem::size_of::<INPUT>() as i32);
    }
}

#[derive(Debug, Default)]
pub struct HookActions {
    pub start_ptt: bool,
    pub stop_ptt: bool,
    pub toggle_hands_free: bool,
    pub cancel_ptt: bool,
    pub suppress: bool,
    pub mask_win: bool,
}

pub struct HotkeyStateMachine {
    pub mode: String,
    pub hands_free_enabled: bool,
    pub pressed_vks: HashSet<u16>,
    pub suppressed_vks: HashSet<u16>,
    pub ptt_active: bool,
    pub hands_free_active: bool,
    pub win_used_for_ptt: bool,
    pub alt_used_for_ptt: bool,
    last_suppress_at: Option<Instant>,
}

impl HotkeyStateMachine {
    pub fn new(mode: &str, hands_free_enabled: bool) -> Self {
        Self {
            mode: mode.to_string(),
            hands_free_enabled,
            pressed_vks: HashSet::new(),
            suppressed_vks: HashSet::new(),
            ptt_active: false,
            hands_free_active: false,
            win_used_for_ptt: false,
            alt_used_for_ptt: false,
            last_suppress_at: None,
        }
    }

    pub fn set_mode(&mut self, mode: &str, hands_free_enabled: bool) {
        self.mode = mode.to_string();
        self.hands_free_enabled = hands_free_enabled;
        self.pressed_vks.clear();
        self.suppressed_vks.clear();
        self.ptt_active = false;
        self.hands_free_active = false;
        self.win_used_for_ptt = false;
        self.alt_used_for_ptt = false;
        self.last_suppress_at = None;
    }

    fn has_ctrl(&self) -> bool {
        self.pressed_vks.iter().any(|&v| is_ctrl(v))
    }
    fn has_win(&self) -> bool {
        self.pressed_vks.iter().any(|&v| is_win(v))
    }
    fn has_shift(&self) -> bool {
        self.pressed_vks.iter().any(|&v| is_shift(v))
    }
    fn has_alt(&self) -> bool {
        self.pressed_vks.iter().any(|&v| is_alt(v))
    }

    /// Hands-Free recording strictly requires Control + Alt + Shift (without Win), never Control + Shift alone.
    fn is_hands_free_chord(&self) -> bool {
        self.has_ctrl() && self.has_alt() && self.has_shift() && !self.has_win()
    }

    /// Reconcile `pressed_vks` with Win32 `GetAsyncKeyState` so missed KEYUP events
    /// (e.g. UAC prompts, Task Manager, Win+L lock, elevated focus changes) never leave
    /// phantom Ctrl/Alt/Shift/Win modifiers stuck in the hook state machine.
    pub fn reconcile_modifiers_from_os(&mut self, current_vk: u16) -> bool {
        const MOD_VKS: [u16; 13] = [
            VK_SHIFT, VK_LSHIFT, VK_RSHIFT,
            VK_CONTROL, VK_LCONTROL, VK_RCONTROL,
            VK_MENU, VK_LMENU, VK_RMENU,
            VK_LWIN, VK_RWIN,
            VK_SPACE, VK_F8,
        ];
        let grace_active = self
            .last_suppress_at
            .map(|t| t.elapsed().as_millis() < 800)
            .unwrap_or(false);
        let mut stale_unsuppressed = false;

        for mv in MOD_VKS {
            if mv == current_vk || !self.pressed_vks.contains(&mv) {
                continue;
            }
            // Suppressed keys do not reliably update GetAsyncKeyState; keep them exempt
            // while PTT is held or during the brief 800ms release window.
            if self.suppressed_vks.contains(&mv) && (self.ptt_active || grace_active) {
                continue;
            }
            let os_down = unsafe { (GetAsyncKeyState(mv as i32) as u16 & 0x8000) != 0 };
            if !os_down {
                self.pressed_vks.remove(&mv);
                if !self.suppressed_vks.remove(&mv) {
                    stale_unsuppressed = true;
                }
                if is_win(mv) {
                    self.win_used_for_ptt = false;
                }
                if is_alt(mv) {
                    self.alt_used_for_ptt = false;
                }
            }
        }

        if stale_unsuppressed && !self.ptt_active && !self.hands_free_active {
            self.suppressed_vks.clear();
        }

        if self.ptt_active && !self.is_ptt_chord_down() {
            self.ptt_active = false;
            self.suppressed_vks.clear();
            self.win_used_for_ptt = false;
            self.alt_used_for_ptt = false;
            return true;
        }
        false
    }

    fn is_ptt_chord_down(&self) -> bool {
        match self.mode.as_str() {
            "ctrl_alt" => self.has_ctrl() && self.has_alt() && !self.has_win(),
            "ctrl_win" => self.has_ctrl() && self.has_win() && !self.has_alt(),
            "ctrl_space" => self.has_ctrl() && self.pressed_vks.contains(&VK_SPACE) && !self.has_win(),
            "right_alt" => self.pressed_vks.contains(&VK_RMENU),
            "f8" => self.pressed_vks.contains(&VK_F8),
            _ => self.has_ctrl() && self.has_alt() && !self.has_win(),
        }
    }

    pub fn process_key(&mut self, vk: u16, is_down: bool) -> HookActions {
        let mut act = HookActions::default();

        if is_down {
            let was_new = self.pressed_vks.insert(vk);

            // Hands-Free strictly requires Control + Alt + Shift (without Win) in ANY key press order.
            if self.hands_free_enabled
                && was_new
                && is_hands_free_key(vk)
                && self.is_hands_free_chord()
            {
                self.hands_free_active = !self.hands_free_active;
                self.ptt_active = false;
                self.alt_used_for_ptt = true;
                act.toggle_hands_free = true;
                act.mask_win = true;
                if is_alt(vk) {
                    self.suppressed_vks.insert(vk);
                    self.last_suppress_at = Some(Instant::now());
                    act.suppress = true;
                }
                return act;
            }

            if matches!(self.mode.as_str(), "ctrl_alt" | "ctrl_win")
                && self.ptt_active
                && !is_modifier(vk)
                && vk != VK_MASK_KEY
            {
                self.ptt_active = false;
                act.cancel_ptt = true;
                return act;
            }

            if !self.ptt_active && !self.hands_free_active && self.is_ptt_chord_down() {
                if matches!(self.mode.as_str(), "ctrl_alt" | "ctrl_win") && self.has_shift() {
                    return act;
                }
                self.ptt_active = true;
                act.start_ptt = true;
                if self.mode == "ctrl_alt" {
                    self.alt_used_for_ptt = true;
                    act.mask_win = true;
                    if is_alt(vk) {
                        self.suppressed_vks.insert(vk);
                        self.last_suppress_at = Some(Instant::now());
                        act.suppress = true;
                    }
                } else if self.mode == "ctrl_win" {
                    self.win_used_for_ptt = true;
                    act.mask_win = true;
                    if is_win(vk) {
                        self.suppressed_vks.insert(vk);
                        self.last_suppress_at = Some(Instant::now());
                        act.suppress = true;
                    }
                } else if (self.mode == "ctrl_space" && vk == VK_SPACE)
                    || (self.mode == "f8" && vk == VK_F8)
                {
                    self.suppressed_vks.insert(vk);
                    self.last_suppress_at = Some(Instant::now());
                    act.suppress = true;
                }
                return act;
            }

            if (self.ptt_active || self.hands_free_active) && self.suppressed_vks.contains(&vk) {
                act.suppress = true;
            }

            if self.hands_free_active && vk == VK_ESCAPE && was_new {
                self.hands_free_active = false;
                act.cancel_ptt = true;
                act.suppress = true;
            }
            return act;
        }

        self.pressed_vks.remove(&vk);
        if self.suppressed_vks.remove(&vk) {
            act.suppress = true;
        }
        if self.ptt_active && !self.is_ptt_chord_down() {
            self.ptt_active = false;
            act.stop_ptt = true;
            if self.mode == "ctrl_win" && is_win(vk) && self.win_used_for_ptt {
                act.mask_win = true;
            } else if self.mode == "ctrl_alt" && is_alt(vk) && self.alt_used_for_ptt {
                act.mask_win = true;
            }
        }
        if self.win_used_for_ptt && is_win(vk) {
            act.mask_win = true;
            if !self.has_win() {
                self.win_used_for_ptt = false;
            }
        }
        if self.alt_used_for_ptt && is_alt(vk) {
            act.mask_win = true;
            if !self.has_alt() {
                self.alt_used_for_ptt = false;
            }
        }
        act
    }
}

#[derive(Debug, Clone)]
pub struct UserKeyEvent {
    pub vk: u16,
    pub ctrl: bool,
    pub ch: String,
}

#[derive(Debug, Clone)]
pub enum HotkeySignal {
    StartPtt,
    StopPtt,
    CancelPtt,
    ToggleHandsFree(bool),
    UserKey(UserKeyEvent),
}

struct HookRuntime {
    state: Mutex<HotkeyStateMachine>,
    observe_edits: AtomicBool,
    suppress_start_menu: AtomicBool,
    signal_tx: mpsc::Sender<HotkeySignal>,
}

static HOOK_RUNTIME: Mutex<Option<Arc<HookRuntime>>> = Mutex::new(None);
static HOOK_HANDLE_RAW: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

unsafe extern "system" fn ll_keyboard_proc(n_code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    let hhook = HHOOK(HOOK_HANDLE_RAW.load(Ordering::Relaxed) as *mut _);
    if n_code >= 0 && l_param.0 != 0 {
        let kb = &*(l_param.0 as *const KBDLLHOOKSTRUCT);
        let is_injected = (kb.flags.0 & LLKHF_INJECTED.0) != 0;
        let vk = kb.vkCode as u16;

        if kb.dwExtraInfo == WISPR_INJECT_TAG || vk == VK_MASK_KEY {
            return CallNextHookEx(hhook, n_code, w_param, l_param);
        }

        let wp = w_param.0 as u32;
        let is_down = wp == WM_KEYDOWN || wp == WM_SYSKEYDOWN;
        let is_up = wp == WM_KEYUP || wp == WM_SYSKEYUP;

        if !is_injected && (is_down || is_up) {
            if let Some(rt) = HOOK_RUNTIME.lock().ok().and_then(|g| g.clone()) {
                let (stale_stop_ptt, act, ptt_now, hf_now, ctrl_down, alt_down, shift_down) = {
                    let mut sm = rt.state.lock().unwrap();
                    let stale_stop = sm.reconcile_modifiers_from_os(vk);
                    let a = sm.process_key(vk, is_down);
                    let ptt = sm.ptt_active;
                    let hf = sm.hands_free_active;
                    let c = sm.has_ctrl();
                    let al = sm.has_alt();
                    let sh = sm.has_shift();
                    (stale_stop, a, ptt, hf, c, al, sh)
                };

                if stale_stop_ptt {
                    let _ = rt.signal_tx.send(HotkeySignal::StopPtt);
                }
                if act.mask_win && rt.suppress_start_menu.load(Ordering::Relaxed) {
                    thread::spawn(send_mask_key);
                }

                if act.start_ptt {
                    let _ = rt.signal_tx.send(HotkeySignal::StartPtt);
                } else if act.stop_ptt {
                    let _ = rt.signal_tx.send(HotkeySignal::StopPtt);
                } else if act.cancel_ptt {
                    let _ = rt.signal_tx.send(HotkeySignal::CancelPtt);
                } else if act.toggle_hands_free {
                    let _ = rt.signal_tx.send(HotkeySignal::ToggleHandsFree(hf_now));
                } else if rt.observe_edits.load(Ordering::Relaxed)
                    && is_down
                    && !ptt_now
                    && !is_modifier(vk)
                {
                    let ch = if !ctrl_down && !alt_down {
                        vk_to_char(vk, kb.scanCode, shift_down)
                    } else {
                        String::new()
                    };
                    let ev = UserKeyEvent {
                        vk,
                        ctrl: ctrl_down,
                        ch,
                    };
                    let _ = rt.signal_tx.send(HotkeySignal::UserKey(ev));
                }

                if act.suppress {
                    return LRESULT(1);
                }
            }
        }
    }
    CallNextHookEx(hhook, n_code, w_param, l_param)
}

unsafe fn vk_to_char(vk: u16, scan_code: u32, shift_down: bool) -> String {
    if vk == VK_RETURN {
        return "\n".to_string();
    }
    if vk == VK_TAB {
        return "\t".to_string();
    }
    let mut state = [0u8; 256];
    if shift_down {
        state[VK_SHIFT as usize] = 0x80;
    }
    let mut buf = [0u16; 8];
    let rc = ToUnicode(vk as u32, scan_code, Some(&state), &mut buf, 0);
    if rc > 0 {
        let s = String::from_utf16_lossy(&buf[..rc as usize]);
        if let Some(c) = s.chars().next() {
            if (c as u32) >= 0x20 {
                return s;
            }
        }
    }
    String::new()
}

pub struct GlobalKeyboardManager {
    rt: Arc<HookRuntime>,
    thread_id: Arc<AtomicU32>,
    running: Arc<AtomicBool>,
}

impl GlobalKeyboardManager {
    pub fn start(
        mode: &str,
        hands_free_enabled: bool,
        suppress_start_menu: bool,
        callback: impl Fn(HotkeySignal) + Send + Sync + 'static,
    ) -> Self {
        let (signal_tx, signal_rx) = mpsc::channel::<HotkeySignal>();
        thread::spawn(move || {
            while let Ok(sig) = signal_rx.recv() {
                callback(sig);
            }
        });

        let rt = Arc::new(HookRuntime {
            state: Mutex::new(HotkeyStateMachine::new(mode, hands_free_enabled)),
            observe_edits: AtomicBool::new(false),
            suppress_start_menu: AtomicBool::new(suppress_start_menu),
            signal_tx,
        });
        *HOOK_RUNTIME.lock().unwrap() = Some(Arc::clone(&rt));

        let tid = Arc::new(AtomicU32::new(0));
        let running = Arc::new(AtomicBool::new(true));
        let tid_c = Arc::clone(&tid);
        let run_c = Arc::clone(&running);

        thread::spawn(move || unsafe {
            tid_c.store(GetCurrentThreadId(), Ordering::Relaxed);
            if let Ok(hh) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), HINSTANCE::default(), 0) {
                HOOK_HANDLE_RAW.store(hh.0 as isize, Ordering::Relaxed);
                let mut msg = MSG::default();
                while run_c.load(Ordering::Relaxed) && GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let _ = UnhookWindowsHookEx(hh);
                HOOK_HANDLE_RAW.store(0, Ordering::Relaxed);
            }
        });

        Self {
            rt,
            thread_id: tid,
            running,
        }
    }

    pub fn set_observe_edits(&self, enabled: bool) {
        self.rt.observe_edits.store(enabled, Ordering::Relaxed);
    }

    pub fn update_mode(&self, mode: &str, hands_free_enabled: bool) {
        if let Ok(mut sm) = self.rt.state.lock() {
            sm.set_mode(mode, hands_free_enabled);
        }
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
        let tid = self.thread_id.load(Ordering::Relaxed);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        *HOOK_RUNTIME.lock().unwrap() = None;
    }
}
