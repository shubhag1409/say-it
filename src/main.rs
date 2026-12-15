#![windows_subsystem = "windows"]

mod audio_dsp;
mod bandit_rl;
mod binary_store;
mod config;
mod correction_watcher;
mod hotkey;
mod injector;
mod moonshine;
mod personalizer;
mod text_refiner;
mod ui;
mod win_context;
mod word_predictor;

#[cfg(test)]
mod tests;

use crate::audio_dsp::{
    compute_visualizer_bars, normalize_quiet_utterance, play_dictation_cue, AudioCapture,
    AudioStreamEvent, CaptureSessionInfo, MicKind, PersistentMicCalibration, VoiceFrontendPipeline,
};
use crate::binary_store::BinaryStore;
use crate::config::{AppConfig, AppPaths, UiAppearanceConfig};
use crate::correction_watcher::CorrectionWatcher;
use crate::hotkey::{GlobalKeyboardManager, HotkeySignal};
use crate::injector::{copy_text_to_clipboard, inject_text, is_foreground_target_still_active};
use crate::moonshine::{ModelArch, MoonshineLib, MoonshineTranscriber, WordConfidence};
use crate::personalizer::Personalizer;
use crate::ui::dashboard::DashboardManager;
use crate::ui::overlay_pill::OverlayPill;
use crate::ui::tray::{
    TrayIcon, IDM_OPEN_DASHBOARD, IDM_QUIT, IDM_RELOAD_MODEL, IDM_TOGGLE_IDLE_PILL,
    IDM_TOGGLE_STARTUP,
};
use crate::ui::{
    WM_APP_HOTKEY_SWITCH, WM_APP_MODEL_STATUS, WM_APP_OPEN_DASHBOARD, WM_APP_PILL_EVENT,
    WM_APP_REFRESH_DASHBOARD, WM_APP_TRAY,
};
use crate::win_context::{
    extract_screen_keyterms, get_active_window_context, is_startup_enabled, read_caret_text_before,
    set_startup_enabled, ActiveWindowContext,
};
use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Instant;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{SetProcessWorkingSetSizeEx, SETPROCESSWORKINGSETSIZEEX_FLAGS};
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcess};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, FindWindowW, GetMessageW, PostMessageW,
    PostQuitMessage, RegisterClassW, SendMessageTimeoutW, TranslateMessage, SMTO_ABORTIFHUNG,
    WM_COMMAND, WM_COPYDATA, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WNDCLASSW,
};

const CTRL_WINDOW_CLASS: &str = "SayItHiddenControllerClass";
const CTRL_WINDOW_TITLE: &str = "SayItControllerWindow";

static MOONSHINE_LIB: OnceLock<Result<MoonshineLib, String>> = OnceLock::new();

fn get_moonshine_lib() -> Result<&'static MoonshineLib, String> {
    match MOONSHINE_LIB.get_or_init(MoonshineLib::load) {
        Ok(lib) => Ok(lib),
        Err(e) => Err(e.clone()),
    }
}

#[derive(Debug)]
enum PillUiEvent {
    ShowConnecting(String),
    ShowListening { hands_free: bool },
    AudioLevels([f32; 10]),
    ShowProcessing,
    SetIdle,
    ShowLearned(String),
    ShowNotice(String, bool),
}

#[derive(Default)]
struct StreamCaptureResult {
    raw_text: String,
    word_confs: Vec<WordConfidence>,
    had_speech: bool,
    was_quiet_boosted: bool,
    mic_name: String,
    text_before: Option<String>,
}

struct ControllerState {
    hwnd: HWND,
    paths: AppPaths,
    store: Arc<BinaryStore>,
    config: Mutex<AppConfig>,
    appearance: Mutex<UiAppearanceConfig>,
    personalizer: Personalizer,
    capture: Mutex<AudioCapture>,
    mic_cal_map: Mutex<HashMap<String, PersistentMicCalibration>>,
    transcriber: Mutex<Option<Arc<MoonshineTranscriber>>>,
    model_loading: AtomicBool,
    is_recording: AtomicBool,
    hands_free_mode: AtomicBool,
    active_ctx: Mutex<Option<ActiveWindowContext>>,
    stream_worker_stop: Mutex<Arc<AtomicBool>>,
    stream_thread: Mutex<Option<thread::JoinHandle<StreamCaptureResult>>>,
    pill: OverlayPill,
    tray: TrayIcon,
    dashboard: DashboardManager,
    watcher: Mutex<Option<Arc<CorrectionWatcher>>>,
    keyboard: Mutex<Option<Arc<GlobalKeyboardManager>>>,
    pill_queue: Mutex<Vec<PillUiEvent>>,
    status_queue: Mutex<Vec<String>>,
}

unsafe impl Send for ControllerState {}
unsafe impl Sync for ControllerState {}

static CONTROLLER: Mutex<Option<Arc<ControllerState>>> = Mutex::new(None);

fn clone_controller() -> Option<Arc<ControllerState>> {
    CONTROLLER.lock().ok().and_then(|g| g.clone())
}

fn clone_watcher(st: &ControllerState) -> Option<Arc<CorrectionWatcher>> {
    st.watcher.lock().ok().and_then(|g| g.clone())
}

fn clone_keyboard(st: &ControllerState) -> Option<Arc<GlobalKeyboardManager>> {
    st.keyboard.lock().ok().and_then(|g| g.clone())
}

fn log_line(paths: &AppPaths, msg: &str) {
    let log_path = paths.logs_dir.join("say_it.log");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
        let secs = binary_store::now_unix_secs() as u64;
        let _ = writeln!(f, "[{secs}] {msg}");
    }
}

fn trim_working_set() {
    unsafe {
        let _ = SetProcessWorkingSetSizeEx(
            GetCurrentProcess(),
            usize::MAX,
            usize::MAX,
            SETPROCESSWORKINGSETSIZEEX_FLAGS(0),
        );
    }
}

fn post_pill(st: &Arc<ControllerState>, ev: PillUiEvent) {
    st.pill_queue.lock().unwrap().push(ev);
    unsafe {
        let _ = PostMessageW(st.hwnd, WM_APP_PILL_EVENT, WPARAM(0), LPARAM(0));
    }
}

fn post_status(st: &Arc<ControllerState>, msg: String) {
    st.status_queue.lock().unwrap().push(msg);
    unsafe {
        let _ = PostMessageW(st.hwnd, WM_APP_MODEL_STATUS, WPARAM(0), LPARAM(0));
    }
}

fn load_model_async(st: Arc<ControllerState>) {
    if st.model_loading.swap(true, Ordering::SeqCst) {
        return;
    }
    thread::spawn(move || {
        let cfg = st.config.lock().unwrap().clone();
        post_status(&st, format!("Loading Moonshine ({})...", cfg.model_arch));
        log_line(&st.paths, &format!("Loading model {}", cfg.model_arch));

        let res = (|| -> Result<Arc<MoonshineTranscriber>, String> {
            let lib = get_moonshine_lib()?;
            let arch = ModelArch::from_name(&cfg.model_arch);
            let st_prog = Arc::clone(&st);
            let model_dir = lib.resolve_or_download_model(&st.paths, &cfg.language, arch, move |frac, file| {
                let pct = (frac * 100.0) as i32;
                post_status(&st_prog, format!("Downloading {file} ({pct}%)..."));
            })?;
            let effective_vad = if cfg.slow_speech_mode && (cfg.vad_threshold - 0.28).abs() < 0.005 {
                0.22
            } else {
                cfg.vad_threshold
            };
            let tr = MoonshineTranscriber::open(
                lib,
                &model_dir,
                arch,
                effective_vad,
                cfg.vad_max_segment_duration,
                cfg.keyterm_boost,
            )?;
            Ok(Arc::new(tr))
        })();

        match res {
            Ok(tr) => {
                *st.transcriber.lock().unwrap() = Some(tr);
                st.model_loading.store(false, Ordering::SeqCst);
                post_status(&st, format!("Ready · {}", cfg.model_arch));
                log_line(&st.paths, &format!("Model ready ({})", cfg.model_arch));
                trim_working_set();
            }
            Err(err) => {
                st.model_loading.store(false, Ordering::SeqCst);
                post_status(&st, format!("Model error: {err}"));
                post_pill(&st, PillUiEvent::ShowNotice(err.clone(), true));
                log_line(&st.paths, &format!("Model error: {err}"));
            }
        }
    });
}

fn apply_app_keyterms(
    tr: &MoonshineTranscriber,
    store: &BinaryStore,
    ui_id: &str,
    window_title: &str,
    text_before: Option<&str>,
) {
    let raw_terms = store.get_keyterms_for_app(ui_id, 60);
    let mut natural: Vec<String> = raw_terms
        .into_iter()
        .filter(|t| {
            let len = t.chars().count();
            (2..=28).contains(&len) && !t.contains(',') && !has_triple_repeat(t)
        })
        .take(45)
        .collect();
    let screen_terms = extract_screen_keyterms(window_title, text_before, 20);
    for st in screen_terms {
        if natural.len() >= 60 {
            break;
        }
        if !natural.iter().any(|existing| existing.eq_ignore_ascii_case(&st)) {
            natural.push(st);
        }
    }
    tr.set_keyterms(&natural);
}

fn has_triple_repeat(s: &str) -> bool {
    let mut prev = '\0';
    let mut run = 0u32;
    for ch in s.chars() {
        if ch == prev {
            run += 1;
            if run >= 3 {
                return true;
            }
        } else {
            prev = ch;
            run = 1;
        }
    }
    false
}

fn handle_start_recording(st: Arc<ControllerState>, hands_free: bool) {
    st.hands_free_mode.store(hands_free, Ordering::SeqCst);
    if st.is_recording.swap(true, Ordering::SeqCst) {
        if hands_free {
            post_pill(&st, PillUiEvent::ShowListening { hands_free: true });
        }
        return;
    }
    let tr_opt = st.transcriber.lock().unwrap().clone();
    let Some(tr) = tr_opt else {
        st.is_recording.store(false, Ordering::SeqCst);
        post_pill(&st, PillUiEvent::ShowNotice("Moonshine warming up...".to_string(), false));
        return;
    };

    if let Some(w) = clone_watcher(&st) {
        w.stop_watch(true);
    }

    let ctx = get_active_window_context();
    *st.active_ctx.lock().unwrap() = Some(ctx.clone());
    st.personalizer.get_or_create_profile(&st.store, &ctx);

    let (preferred_mic, play_sound) = {
        let g = st.config.lock().unwrap();
        (g.input_device_name.clone(), g.sound_feedback)
    };
    let start_res = st.capture.lock().unwrap().start(preferred_mic.as_deref());

    let (mut sess_info, mut rx): (CaptureSessionInfo, Receiver<AudioStreamEvent>) = match start_res {
        Ok(v) => v,
        Err(err) => {
            st.is_recording.store(false, Ordering::SeqCst);
            post_pill(&st, PillUiEvent::ShowNotice(err, true));
            return;
        }
    };

    if play_sound {
        play_dictation_cue();
    }

    let mut waiting_bt_audio = sess_info.kind == MicKind::Bluetooth;
    if waiting_bt_audio {
        post_pill(
            &st,
            PillUiEvent::ShowConnecting("Connecting on Bluetooth headphone or earbuds...".to_string()),
        );
    } else {
        post_pill(&st, PillUiEvent::ShowListening { hands_free });
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    *st.stream_worker_stop.lock().unwrap() = Arc::clone(&stop_flag);
    let mut initial_cal = st
        .mic_cal_map
        .lock()
        .unwrap()
        .get(&sess_info.device_name)
        .copied()
        .unwrap_or_default();
    initial_cal.gain_bias = st.store.read_policy_gain_bias_for_mic(&sess_info.device_name);
    let st_worker = Arc::clone(&st);
    let ctx_for_worker = ctx.clone();

    let handle = thread::spawn(move || -> StreamCaptureResult {
        // Probe UIA caret context & bias keyterms on the worker thread so audio capture never waits.
        let text_before = read_caret_text_before(240);
        apply_app_keyterms(
            &tr,
            &st_worker.store,
            &ctx_for_worker.ui_id,
            &ctx_for_worker.window_title,
            text_before.as_deref(),
        );

        let Ok(stream) = tr.create_stream() else {
            return StreamCaptureResult {
                mic_name: sess_info.device_name,
                text_before,
                ..Default::default()
            };
        };
        let mut frontend = VoiceFrontendPipeline::new(initial_cal);
        let mut latest_lines: BTreeMap<u64, String> = BTreeMap::new();
        let mut last_update = Instant::now();
        let bt_started = Instant::now();
        let mut raw_16k_fallback: Vec<f32> = Vec::new();
        let max_fb_samples = 16000 * 16;

        loop {
            let ev = match rx.recv_timeout(std::time::Duration::from_millis(25)) {
                Ok(e) => e,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    if waiting_bt_audio && bt_started.elapsed().as_millis() >= 2200 {
                        if let Ok((fb_info, fb_rx)) =
                            st_worker.capture.lock().unwrap().start_fallback_non_bluetooth()
                        {
                            sess_info = fb_info;
                            rx = fb_rx;
                            let mut fb_cal = st_worker
                                .mic_cal_map
                                .lock()
                                .unwrap()
                                .get(&sess_info.device_name)
                                .copied()
                                .unwrap_or_default();
                            fb_cal.gain_bias =
                                st_worker.store.read_policy_gain_bias_for_mic(&sess_info.device_name);
                            frontend = VoiceFrontendPipeline::new(fb_cal);
                            waiting_bt_audio = false;
                            post_pill(
                                &st_worker,
                                PillUiEvent::ShowListening {
                                    hands_free: st_worker.hands_free_mode.load(Ordering::Relaxed),
                                },
                            );
                        }
                    }
                    continue;
                }
            };

            let chunk = match ev {
                AudioStreamEvent::Samples(c) => c,
                AudioStreamEvent::Ended => break,
                AudioStreamEvent::StreamError(_err) => {
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    if sess_info.kind == MicKind::Bluetooth {
                        if let Ok((fb_info, fb_rx)) =
                            st_worker.capture.lock().unwrap().start_fallback_non_bluetooth()
                        {
                            sess_info = fb_info;
                            rx = fb_rx;
                            let mut fb_cal = st_worker
                                .mic_cal_map
                                .lock()
                                .unwrap()
                                .get(&sess_info.device_name)
                                .copied()
                                .unwrap_or_default();
                            fb_cal.gain_bias =
                                st_worker.store.read_policy_gain_bias_for_mic(&sess_info.device_name);
                            frontend = VoiceFrontendPipeline::new(fb_cal);
                            waiting_bt_audio = false;
                            post_pill(
                                &st_worker,
                                PillUiEvent::ShowListening {
                                    hands_free: st_worker.hands_free_mode.load(Ordering::Relaxed),
                                },
                            );
                            continue;
                        }
                    }
                    break;
                }
            };

            if waiting_bt_audio {
                waiting_bt_audio = false;
                post_pill(
                    &st_worker,
                    PillUiEvent::ShowListening {
                        hands_free: st_worker.hands_free_mode.load(Ordering::Relaxed),
                    },
                );
            }

            let mut merged = chunk;
            while let Ok(extra_ev) = rx.try_recv() {
                match extra_ev {
                    AudioStreamEvent::Samples(extra) => merged.extend_from_slice(&extra),
                    AudioStreamEvent::Ended | AudioStreamEvent::StreamError(_) => break,
                }
            }

            let (conditioned, clean_16k) = frontend.process_chunk_with_clean(&merged, sess_info.sample_rate);
            if !conditioned.is_empty() {
                post_pill(&st_worker, PillUiEvent::AudioLevels(compute_visualizer_bars(&conditioned)));
                if raw_16k_fallback.len() < max_fb_samples {
                    let room = max_fb_samples - raw_16k_fallback.len();
                    raw_16k_fallback.extend_from_slice(&clean_16k[..clean_16k.len().min(room)]);
                }
                let _ = stream.add_audio(&conditioned, 16000);
            }

            if last_update.elapsed().as_millis() >= 180 {
                if let Ok(lines) = stream.update_transcription() {
                    for l in lines {
                        let t = l.text.trim().to_string();
                        if !t.is_empty() {
                            latest_lines.insert(l.id, t);
                        }
                    }
                }
                last_update = Instant::now();
            }

            if stop_flag.load(Ordering::Relaxed) {
                while let Ok(extra_ev) = rx.try_recv() {
                    if let AudioStreamEvent::Samples(extra) = extra_ev {
                        let (cond, clean) = frontend.process_chunk_with_clean(&extra, sess_info.sample_rate);
                        if !cond.is_empty() {
                            if raw_16k_fallback.len() < max_fb_samples {
                                let room = max_fb_samples - raw_16k_fallback.len();
                                raw_16k_fallback.extend_from_slice(&clean[..clean.len().min(room)]);
                            }
                            let _ = stream.add_audio(&cond, 16000);
                        }
                    }
                }
                let (tail, clean_tail) = frontend.flush_with_clean();
                if !tail.is_empty() {
                    if raw_16k_fallback.len() < max_fb_samples {
                        let room = max_fb_samples - raw_16k_fallback.len();
                        raw_16k_fallback.extend_from_slice(&clean_tail[..clean_tail.len().min(room)]);
                    }
                    let _ = stream.add_audio(&tail, 16000);
                }
                // Feed a short 280 ms silence tail so Moonshine's streaming encoder flushes final phonemes.
                const END_PAD: [f32; 4480] = [0.0; 4480];
                let _ = stream.add_audio(&END_PAD, 16000);
                break;
            }
        }

        st_worker
            .mic_cal_map
            .lock()
            .unwrap()
            .insert(sess_info.device_name.clone(), frontend.agc.calibration_snapshot());
        let has_speech = frontend.agc.has_sustained_speech();
        let was_quiet_boosted = frontend.agc.max_gain_applied >= 3.5;
        let (mut final_raw, mut word_confs, mean_conf) =
            stream.stop_and_finalize_with_confidence().unwrap_or_else(|_| (String::new(), Vec::new(), 1.0));
        if final_raw.trim().is_empty() && !latest_lines.is_empty() {
            final_raw = latest_lines.into_values().collect::<Vec<_>>().join(" ");
        }

        // Hallucination guard: discard pure noise artifacts when no sustained speech occurred
        if !has_speech {
            return StreamCaptureResult {
                mic_name: sess_info.device_name,
                text_before,
                ..Default::default()
            };
        }

        let stream_words = final_raw.split_whitespace().count();
        let sparse_quiet_hit = stream_words <= 2 && raw_16k_fallback.len() >= 16000 * 2;
        let low_conf_hit = stream_words >= 3 && mean_conf < 0.62 && raw_16k_fallback.len() >= 16000;
        if (final_raw.trim().is_empty() || sparse_quiet_hit || low_conf_hit)
            && raw_16k_fallback.len() >= 2400
        {
            let norm = normalize_quiet_utterance(&raw_16k_fallback, 0.16);
            if let Ok(fb) = tr.transcribe_without_streaming(&norm, 16000) {
                let fb_words = fb.split_whitespace().count();
                if fb_words > stream_words || (low_conf_hit && fb_words >= stream_words) {
                    final_raw = fb;
                    word_confs.clear();
                }
            }
        }
        StreamCaptureResult {
            raw_text: final_raw,
            word_confs,
            had_speech: true,
            was_quiet_boosted,
            mic_name: sess_info.device_name,
            text_before,
        }
    });

    *st.stream_thread.lock().unwrap() = Some(handle);
}

fn handle_cancel_recording(st: Arc<ControllerState>) {
    st.hands_free_mode.store(false, Ordering::SeqCst);
    if !st.is_recording.swap(false, Ordering::SeqCst) {
        return;
    }
    st.stream_worker_stop.lock().unwrap().store(true, Ordering::SeqCst);
    st.capture.lock().unwrap().stop(0);
    if let Some(h) = st.stream_thread.lock().unwrap().take() {
        let _ = h.join();
    }
    post_pill(&st, PillUiEvent::SetIdle);
}

fn handle_stop_recording(st: Arc<ControllerState>) {
    st.hands_free_mode.store(false, Ordering::SeqCst);
    if !st.is_recording.swap(false, Ordering::SeqCst) {
        return;
    }

    if st.config.lock().unwrap().sound_feedback {
        play_dictation_cue();
    }
    post_pill(&st, PillUiEvent::ShowProcessing);
    let t0 = Instant::now();
    st.capture.lock().unwrap().stop(120);
    st.stream_worker_stop.lock().unwrap().store(true, Ordering::SeqCst);

    let handle = st.stream_thread.lock().unwrap().take();
    let ctx = st
        .active_ctx
        .lock()
        .unwrap()
        .take()
        .unwrap_or_else(get_active_window_context);

    thread::spawn(move || {
        let cap_res = match handle {
            Some(h) => h.join().unwrap_or_default(),
            None => StreamCaptureResult::default(),
        };
        let elapsed_ms = t0.elapsed().as_secs_f32() * 1000.0;

        if !cap_res.had_speech || cap_res.raw_text.trim().is_empty() {
            post_pill(&st, PillUiEvent::SetIdle);
            trim_working_set();
            return;
        }

        let cfg = st.config.lock().unwrap().clone();
        let mut pers = st.personalizer.personalize_with_context(
            &st.store,
            &cap_res.raw_text,
            &cap_res.word_confs,
            &ctx,
            &cfg,
            cap_res.text_before.as_deref(),
        );
        pers.trace.was_quiet_boosted = cap_res.was_quiet_boosted;
        pers.trace.mic_name = cap_res.mic_name;
        if pers.final_text.trim().is_empty() {
            post_pill(&st, PillUiEvent::SetIdle);
            trim_working_set();
            return;
        }

        let pre_uia = if cfg.auto_learn_corrections && is_foreground_target_still_active(&ctx) {
            clone_watcher(&st).and_then(|w| w.capture_pre_injection_text())
        } else {
            None
        };

        let method = inject_text(
            &pers.final_text,
            &ctx,
            cfg.paste_injection_threshold_chars,
            cfg.restore_clipboard,
        );

        let aborted_focus = method == "aborted_focus_changed";
        if aborted_focus {
            let copied = copy_text_to_clipboard(&pers.final_text);
            let msg = if copied {
                "Window changed — copied to clipboard"
            } else {
                "Window changed — dictation canceled"
            };
            post_pill(&st, PillUiEvent::ShowNotice(msg.to_string(), false));
        } else {
            st.store.increment_app_counts(&ctx.ui_id, 1, 0);
        }

        st.store.record_text_stats(&pers.final_text, &ctx.ui_id, 1);
        let hist_id = st.store.append_history(
            &ctx.ui_id,
            &ctx.window_title,
            &cap_res.raw_text,
            &pers.final_text,
            0.0,
            elapsed_ms,
            &cfg.model_arch,
        );

        if !aborted_focus {
            post_pill(&st, PillUiEvent::SetIdle);
        }
        unsafe {
            let _ = PostMessageW(st.hwnd, WM_APP_REFRESH_DASHBOARD, WPARAM(0), LPARAM(0));
        }

        if cfg.auto_learn_corrections && !aborted_focus {
            if let Some(w) = clone_watcher(&st) {
                w.start_watch(hist_id, ctx, pers.final_text, pre_uia, pers.trace);
            }
        }
        trim_working_set();
    });
}

unsafe extern "system" fn main_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP_PILL_EVENT => {
            if let Some(st) = clone_controller() {
                let events: Vec<PillUiEvent> = st.pill_queue.lock().unwrap().drain(..).collect();
                for ev in events {
                    match ev {
                        PillUiEvent::ShowConnecting(msg) => st.pill.show_connecting(&msg),
                        PillUiEvent::ShowListening { hands_free } => st.pill.show_listening(hands_free),
                        PillUiEvent::AudioLevels(bars) => st.pill.set_audio_levels(bars),
                        PillUiEvent::ShowProcessing => st.pill.show_processing(),
                        PillUiEvent::SetIdle => st.pill.set_idle(),
                        PillUiEvent::ShowLearned(s) => st.pill.show_learned_toast(&s),
                        PillUiEvent::ShowNotice(m, is_err) => st.pill.show_notice(&m, is_err),
                    }
                }
            }
            LRESULT(0)
        }
        WM_APP_MODEL_STATUS => {
            if let Some(st) = clone_controller() {
                let msgs: Vec<String> = st.status_queue.lock().unwrap().drain(..).collect();
                if let Some(last) = msgs.last() {
                    st.tray.set_status(last);
                }
            }
            LRESULT(0)
        }
        WM_APP_OPEN_DASHBOARD => {
            if let Some(st) = clone_controller() {
                open_dashboard(&st);
            }
            LRESULT(0)
        }
        WM_APP_REFRESH_DASHBOARD => {
            if let Some(st) = clone_controller() {
                st.dashboard.refresh_if_open();
            }
            LRESULT(0)
        }
        WM_APP_HOTKEY_SWITCH => {
            if let Some(st) = clone_controller() {
                st.pill.show_startup_animation();
            }
            LRESULT(0)
        }
        WM_COPYDATA => {
            if lparam.0 != 0 {
                let cds = &*(lparam.0 as *const COPYDATASTRUCT);
                if !cds.lpData.is_null() && cds.cbData > 0 {
                    let bytes = std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize);
                    let cmd = String::from_utf8_lossy(bytes).trim().to_string();
                    if let Some(st) = clone_controller() {
                        if let Some(hk) = cmd.strip_prefix("hotkey:") {
                            let (cfg_clone, hf) = {
                                let mut cfg = st.config.lock().unwrap();
                                cfg.hotkey_mode = hk.to_string();
                                cfg.show_overlay_when_idle = true;
                                (cfg.clone(), cfg.hands_free_hotkey_enabled)
                            };
                            st.store.save_config(&cfg_clone);
                            if let Some(kb) = clone_keyboard(&st) {
                                kb.update_mode(hk, hf);
                            }
                            st.pill.set_show_when_idle(true);
                            st.pill.show_startup_animation();
                        } else if cmd == "show" {
                            open_dashboard(&st);
                        }
                    }
                }
            }
            LRESULT(1)
        }
        WM_APP_TRAY => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if ev != WM_LBUTTONUP && ev != WM_LBUTTONDBLCLK && ev != WM_RBUTTONUP {
                return LRESULT(0);
            }
            if let Some(st) = clone_controller() {
                if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                    open_dashboard(&st);
                } else if ev == WM_RBUTTONUP {
                    let (show_idle, startup) = {
                        let cfg = st.config.lock().unwrap();
                        (cfg.show_overlay_when_idle, cfg.run_at_startup || is_startup_enabled())
                    };
                    st.tray.show_context_menu(show_idle, startup);
                }
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as u32;
            if let Some(st) = clone_controller() {
                match id {
                    IDM_OPEN_DASHBOARD => open_dashboard(&st),
                    IDM_TOGGLE_IDLE_PILL => {
                        let (cfg_clone, enabled) = {
                            let mut cfg = st.config.lock().unwrap();
                            cfg.show_overlay_when_idle = !cfg.show_overlay_when_idle;
                            (cfg.clone(), cfg.show_overlay_when_idle)
                        };
                        st.store.save_config(&cfg_clone);
                        st.pill.set_show_when_idle(enabled);
                    }
                    IDM_TOGGLE_STARTUP => {
                        let cfg_clone = {
                            let mut cfg = st.config.lock().unwrap();
                            let next = !(cfg.run_at_startup || is_startup_enabled());
                            let ok = set_startup_enabled(next);
                            cfg.run_at_startup = if ok { next } else { is_startup_enabled() };
                            cfg.clone()
                        };
                        st.store.save_config(&cfg_clone);
                    }
                    IDM_RELOAD_MODEL => {
                        load_model_async(st);
                    }
                    IDM_QUIT => {
                        if let Some(w) = clone_watcher(&st) {
                            w.stop_watch(true);
                        }
                        if let Some(kb) = clone_keyboard(&st) {
                            kb.stop();
                        }
                        st.capture.lock().unwrap().stop(0);
                        PostQuitMessage(0);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn open_dashboard(st: &Arc<ControllerState>) {
    let cfg = st.config.lock().unwrap().clone();
    let app = st.appearance.lock().unwrap().clone();
    let st_save = Arc::clone(st);
    let st_app = Arc::clone(st);
    let st_reload = Arc::clone(st);
    st.dashboard.open_or_focus(
        cfg,
        app,
        move |new_cfg| {
            *st_save.config.lock().unwrap() = new_cfg.clone();
            if let Some(kb) = clone_keyboard(&st_save) {
                kb.update_mode(&new_cfg.hotkey_mode, new_cfg.hands_free_hotkey_enabled);
            }
            st_save.pill.set_show_when_idle(new_cfg.show_overlay_when_idle);
        },
        move |new_app| {
            *st_app.appearance.lock().unwrap() = new_app.clone();
            st_app.pill.apply_appearance(new_app);
        },
        move || {
            load_model_async(Arc::clone(&st_reload));
        },
    );
}

fn notify_existing_instance(cmd: &str) {
    unsafe {
        let cls = HSTRING::from(CTRL_WINDOW_CLASS);
        let title = HSTRING::from(CTRL_WINDOW_TITLE);
        if let Ok(hwnd) = FindWindowW(&cls, &title) {
            if !hwnd.0.is_null() {
                let bytes = cmd.as_bytes();
                let cds = COPYDATASTRUCT {
                    dwData: 1,
                    cbData: bytes.len() as u32,
                    lpData: bytes.as_ptr() as *mut _,
                };
                let mut res: usize = 0;
                let _ = SendMessageTimeoutW(
                    hwnd,
                    WM_COPYDATA,
                    WPARAM(0),
                    LPARAM(&cds as *const _ as isize),
                    SMTO_ABORTIFHUNG,
                    2000,
                    Some(&mut res),
                );
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut forced_hotkey: Option<String> = None;
    let mut open_dash = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--hotkey" if i + 1 < args.len() => {
                forced_hotkey = Some(args[i + 1].clone());
                i += 2;
            }
            "--dashboard" => {
                open_dash = true;
                i += 1;
            }
            _ => i += 1,
        }
    }

    unsafe {
        let mname = HSTRING::from("Local\\SayItSingleInstanceMutex");
        let _mutex = CreateMutexW(None, false, &mname);
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let cmd = match forced_hotkey {
                Some(h) => format!("hotkey:{h}"),
                None => "show".to_string(),
            };
            notify_existing_instance(&cmd);
            return;
        }
    }

    let paths = AppPaths::ensure();
    let store = Arc::new(BinaryStore::open(paths.clone()));
    let mut cfg = store.load_config();
    let autostart_marker = paths.data_dir.join(".autostart_v1_applied");
    if !autostart_marker.exists() {
        cfg.run_at_startup = true;
        store.save_config(&cfg);
        let _ = std::fs::write(&autostart_marker, b"1");
    }
    if cfg.run_at_startup {
        let ok = set_startup_enabled(true);
        if !ok && !is_startup_enabled() {
            cfg.run_at_startup = false;
        }
    }
    if let Some(hk) = forced_hotkey {
        cfg.hotkey_mode = hk;
        cfg.show_overlay_when_idle = true;
        store.save_config(&cfg);
    }

    let hwnd = unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls = HSTRING::from(CTRL_WINDOW_CLASS);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(main_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            Default::default(),
            &cls,
            &HSTRING::from(CTRL_WINDOW_TITLE),
            Default::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            hinst,
            None,
        )
        .unwrap_or_default()
    };

    let appearance = store.load_appearance();
    let pill = OverlayPill::create(hwnd, cfg.show_overlay_when_idle, appearance.clone());
    let tray = TrayIcon::create(hwnd);
    let dashboard = DashboardManager::new(hwnd, Arc::clone(&store));

    let state = Arc::new(ControllerState {
        hwnd,
        paths: paths.clone(),
        store: Arc::clone(&store),
        config: Mutex::new(cfg.clone()),
        appearance: Mutex::new(appearance),
        personalizer: Personalizer::new(),
        capture: Mutex::new(AudioCapture::new()),
        mic_cal_map: Mutex::new(HashMap::new()),
        transcriber: Mutex::new(None),
        model_loading: AtomicBool::new(false),
        is_recording: AtomicBool::new(false),
        hands_free_mode: AtomicBool::new(false),
        active_ctx: Mutex::new(None),
        stream_worker_stop: Mutex::new(Arc::new(AtomicBool::new(false))),
        stream_thread: Mutex::new(None),
        pill,
        tray,
        dashboard,
        watcher: Mutex::new(None),
        keyboard: Mutex::new(None),
        pill_queue: Mutex::new(Vec::new()),
        status_queue: Mutex::new(Vec::new()),
    });

    *CONTROLLER.lock().unwrap() = Some(Arc::clone(&state));

    let st_watch = Arc::clone(&state);
    let st_learned = Arc::clone(&state);
    let watcher = Arc::new(CorrectionWatcher::new(
        Arc::clone(&store),
        cfg.correction_watch_seconds,
        move |obs| {
            if let Some(kb) = clone_keyboard(&st_watch) {
                kb.set_observe_edits(obs);
            }
        },
        move |pairs, _ctx| {
            let summary = pairs
                .iter()
                .take(2)
                .map(|c| format!("{} -> {}", c.spoken_phrase, c.target_text))
                .collect::<Vec<_>>()
                .join(", ");
            post_pill(&st_learned, PillUiEvent::ShowLearned(summary));
            unsafe {
                let _ = PostMessageW(st_learned.hwnd, WM_APP_REFRESH_DASHBOARD, WPARAM(0), LPARAM(0));
            }
        },
    ));
    *state.watcher.lock().unwrap() = Some(Arc::clone(&watcher));

    let st_kb = Arc::clone(&state);
    let kb = Arc::new(GlobalKeyboardManager::start(
        &cfg.hotkey_mode,
        cfg.hands_free_hotkey_enabled,
        cfg.suppress_start_menu,
        move |sig| match sig {
            HotkeySignal::StartPtt => handle_start_recording(Arc::clone(&st_kb), false),
            HotkeySignal::StopPtt => handle_stop_recording(Arc::clone(&st_kb)),
            HotkeySignal::CancelPtt => handle_cancel_recording(Arc::clone(&st_kb)),
            HotkeySignal::ToggleHandsFree(active) => {
                if active {
                    handle_start_recording(Arc::clone(&st_kb), true);
                } else {
                    handle_stop_recording(Arc::clone(&st_kb));
                }
            }
            HotkeySignal::UserKey(ev) => {
                if let Some(w) = clone_watcher(&st_kb) {
                    w.handle_user_key_event(&ev);
                }
            }
        },
    ));
    *state.keyboard.lock().unwrap() = Some(kb);

    log_line(
        &paths,
        &format!("Say it Rust started (hotkey={}, model={})", cfg.hotkey_mode, cfg.model_arch),
    );

    if open_dash {
        open_dashboard(&state);
    } else if cfg.show_overlay_when_idle {
        state.pill.show_startup_animation();
    }

    load_model_async(Arc::clone(&state));

    unsafe {
        let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
