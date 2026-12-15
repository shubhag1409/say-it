use crate::audio_dsp::{
    compute_visualizer_bars, normalize_quiet_utterance, resample_linear, HangoverAgc,
    PersistentMicCalibration, VoiceFrontendPipeline,
};
use crate::binary_store::BinaryStore;
use crate::config::{AppConfig, AppPaths, UiAppearanceConfig, GLOBAL_APP_ID};
use crate::correction_watcher::{
    extract_corrections, isolate_edited_region, KeystrokeShadowBuffer,
};
use crate::hotkey::{
    HotkeyStateMachine, UserKeyEvent, VK_BACK, VK_ESCAPE, VK_LCONTROL, VK_LEFT, VK_LMENU,
    VK_LSHIFT, VK_LWIN, VK_RIGHT, VK_SPACE,
};
use crate::moonshine::{ModelArch, MoonshineTranscriber};
use crate::personalizer::Personalizer;
use crate::text_refiner::{
    apply_spoken_formatting_cues, format_dictated_points, refine_sentence,
    remove_fillers_and_stutters,
};
use crate::win_context::{classify_ui_context, ActiveWindowContext};
use crate::word_predictor::{phonetic_code, tight_phonetic_code};
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_paths(tag: &str) -> AppPaths {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("wispr_byte_test_{tag}_{ns}"));
    let p = AppPaths {
        data_dir: root.join("data"),
        logs_dir: root.join("logs"),
        models_dir: root.join("models"),
        root,
    };
    let _ = std::fs::create_dir_all(&p.data_dir);
    let _ = std::fs::create_dir_all(&p.logs_dir);
    let _ = std::fs::create_dir_all(&p.models_dir);
    p
}

fn ctx(ui_id: &str, cat: &str, name: &str) -> ActiveWindowContext {
    ActiveWindowContext {
        hwnd: 100,
        process_name: ui_id.split("::").next().unwrap_or(ui_id).to_string(),
        window_title: name.to_string(),
        ui_id: ui_id.to_string(),
        display_name: name.to_string(),
        category: cat.to_string(),
        is_legacy_console: false,
    }
}

#[test]
fn test_encrypted_binary_ssd_storage_not_plaintext_or_csv() {
    let paths = temp_paths("bin");
    let store = BinaryStore::open(paths.clone());

    let id = store.append_history(
        "notepad.exe",
        "Notepad",
        "this is a secret plea",
        "This is a secret PLIEEEEEL.",
        1.5,
        210.0,
        "medium_streaming",
    );
    assert_eq!(id, 1);

    let hist_bytes = std::fs::read(paths.data_dir.join("history.bin")).unwrap();
    assert_eq!(&hist_bytes[..4], b"WB01");
    let as_lossy = String::from_utf8_lossy(&hist_bytes);
    assert!(!as_lossy.contains("PLIEEEEEL"));
    assert!(!as_lossy.contains("notepad.exe"));

    let recent = store.read_recent_history(10);
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].final_text, "This is a secret PLIEEEEEL.");

    let custom_app = UiAppearanceConfig {
        app_theme: "claude".to_string(),
        wave_theme: "custom".to_string(),
        custom_wave_mode: "solid".to_string(),
        custom_wave_from: "#60a5fa".to_string(),
        custom_wave_to: "#f472b6".to_string(),
        overlay_width: "long".to_string(),
        overlay_show_duration: false,
    };
    store.save_appearance(&custom_app);
    assert_eq!(store.load_appearance(), custom_app);
    let del_id = recent[0].id;
    store.delete_history(del_id);
    assert!(store.read_recent_history(10).is_empty());

    let _ = std::fs::remove_dir_all(&paths.root);
}


#[test]
fn test_phonetic_plieeeeel_and_per_ui_overrides() {
    let paths = temp_paths("pers");
    let store = BinaryStore::open(paths.clone());
    let pers = Personalizer::new();
    let cfg = AppConfig::default();

    store.upsert_correction(
        "plie",
        "PLIEEEEEL",
        &phonetic_code("plie"),
        &tight_phonetic_code("plie"),
        GLOBAL_APP_ID,
        1.0,
    );

    let gmail = ctx("chrome.exe::gmail", "email", "Gmail");
    for variant in ["plie", "plea", "ply", "plee"] {
        let r = pers.personalize(&store, &format!("I made a {variant} today."), &gmail, &cfg);
        assert_eq!(r.final_text, "I made a PLIEEEEEL today.", "variant={variant}");
    }
    for safe in ["play", "please", "plan", "apple"] {
        let r = pers.personalize(&store, &format!("Let us {safe} today."), &gmail, &cfg);
        assert_eq!(r.final_text, format!("Let us {safe} today."));
    }

    store.upsert_correction(
        "jason",
        "json",
        &phonetic_code("jason"),
        &tight_phonetic_code("jason"),
        "code.exe",
        1.0,
    );
    let code = ctx("code.exe", "code", "VS Code");
    let rc = pers.personalize(&store, "parse jason payload.", &code, &cfg);
    assert_eq!(rc.final_text, "parse json payload");

    let _ = std::fs::remove_dir_all(&paths.root);
}


#[test]
fn test_slow_speech_word_prediction_and_refiner() {
    let paths = temp_paths("pred");
    let store = BinaryStore::open(paths.clone());
    let pers = Personalizer::new();
    let cfg = AppConfig::default();

    store.record_text_stats("deploy kubernetes", "code.exe", 4);
    let code = ctx("code.exe", "code", "VS Code");
    assert_eq!(
        pers.personalize(&store, "deploy kubernet", &code, &cfg).final_text,
        "deploy kubernetes"
    );
    assert_eq!(
        pers.personalize(&store, "open this app", &code, &cfg).final_text,
        "open this app"
    );

    assert_eq!(
        remove_fillers_and_stutters("um I was uh thinking to to go erm check the the logs"),
        "I was thinking to go check the logs"
    );
    assert_eq!(
        refine_sentence("how are you doing today", true, true, true, &HashSet::new()),
        "How are you doing today?"
    );
    assert_eq!(
        refine_sentence(
            "First. Check the waves. Second. Boost quiet voice.",
            true,
            true,
            true,
            &HashSet::new()
        ),
        "1. Check the waves.\n2. Boost quiet voice."
    );
    assert_eq!(
        refine_sentence(
            "Here are three improvements: faster waves, quiet voice boost, and smart points.",
            true,
            true,
            true,
            &HashSet::new()
        ),
        "Here are three improvements:\n1. Faster waves.\n2. Quiet voice boost.\n3. Smart points."
    );
    assert_eq!(
        format_dictated_points("First I went home"),
        "First I went home"
    );
    assert_eq!(
        apply_spoken_formatting_cues("Hello comma world new line next line item question mark"),
        "Hello, world\n\nitem?"
    );

    let _ = std::fs::remove_dir_all(&paths.root);
}


#[test]
fn test_correction_extraction_and_shadow_buffer() {
    let (cands, _) = extract_corrections("I made a plea for help", "I made a PLIEEEEEL for help");
    assert_eq!(cands.len(), 1);
    assert_eq!(cands[0].spoken_phrase, "plea");
    assert_eq!(cands[0].target_text, "PLIEEEEEL");

    let (empty, _) = extract_corrections("hello world", "hello world today");
    assert!(empty.is_empty());

    let reg = isolate_edited_region("Notes: I made a plea", "Notes: I made a PLIEEEEEL", "I made a plea", Some("Notes: "));
    assert_eq!(reg.as_deref(), Some("I made a PLIEEEEEL"));

    let mut buf = KeystrokeShadowBuffer::new("make a plea");
    buf.apply_key(&UserKeyEvent { vk: VK_BACK, ctrl: true, ch: String::new() });
    for ch in "PLIEEEEEL".chars() {
        buf.apply_key(&UserKeyEvent { vk: ch as u16, ctrl: false, ch: ch.to_string() });
    }
    assert_eq!(buf.text(), "make a PLIEEEEEL");
    buf.apply_key(&UserKeyEvent { vk: VK_LEFT, ctrl: false, ch: String::new() });
    buf.apply_key(&UserKeyEvent { vk: VK_RIGHT, ctrl: false, ch: String::new() });
}

#[test]
fn test_hotkey_state_machine_ctrl_alt_and_ctrl_win() {
    let mut sm = HotkeyStateMachine::new("ctrl_alt", true);
    assert!(!sm.process_key(VK_LCONTROL, true).start_ptt);
    let a = sm.process_key(VK_LMENU, true);
    assert!(a.start_ptt && a.suppress && a.mask_win);
    let b = sm.process_key(VK_LMENU, false);
    assert!(b.stop_ptt && b.suppress);
    sm.process_key(VK_LCONTROL, false);

    sm.process_key(VK_LCONTROL, true);
    sm.process_key(VK_LMENU, true);
    let hf = sm.process_key(VK_LSHIFT, true);
    assert!(hf.toggle_hands_free);
    assert!(sm.hands_free_active);
    let esc = sm.process_key(VK_ESCAPE, true);
    assert!(esc.cancel_ptt && !sm.hands_free_active);
    sm.process_key(VK_LSHIFT, false);
    sm.process_key(VK_LMENU, false);
    sm.process_key(VK_LCONTROL, false);

    // Reverse PTT order: Alt first, then Ctrl, then rapid release & restart
    assert!(!sm.process_key(VK_LMENU, true).start_ptt);
    assert!(sm.process_key(VK_LCONTROL, true).start_ptt);
    assert!(sm.process_key(VK_LCONTROL, false).stop_ptt);
    assert!(sm.process_key(VK_LCONTROL, true).start_ptt);
    assert!(sm.process_key(VK_LMENU, false).stop_ptt);
    sm.process_key(VK_LCONTROL, false);

    // Control + Shift alone must NEVER trigger hands-free or PTT (in any hotkey mode)
    for mode in ["ctrl_alt", "ctrl_space", "ctrl_win"] {
        let mut sm_cs = HotkeyStateMachine::new(mode, true);
        let a1 = sm_cs.process_key(VK_LCONTROL, true);
        let a2 = sm_cs.process_key(VK_LSHIFT, true);
        assert!(!a1.start_ptt && !a1.toggle_hands_free);
        assert!(!a2.start_ptt && !a2.toggle_hands_free);
        assert!(!sm_cs.hands_free_active && !sm_cs.ptt_active);
        sm_cs.process_key(VK_LSHIFT, false);
        sm_cs.process_key(VK_LCONTROL, false);

        let b1 = sm_cs.process_key(VK_LSHIFT, true);
        let b2 = sm_cs.process_key(VK_LCONTROL, true);
        assert!(!b1.toggle_hands_free && !b2.toggle_hands_free);
        sm_cs.process_key(VK_LCONTROL, false);
        sm_cs.process_key(VK_LSHIFT, false);
    }

    // Control + Shift + Alt (all key orders) reliably toggles Hands-Free ON and OFF
    for mode in ["ctrl_alt", "ctrl_space"] {
        let mut sm_csa = HotkeyStateMachine::new(mode, true);
        // Ctrl -> Shift -> Alt turns hands-free ON (and suppresses Alt menu activation)
        assert!(!sm_csa.process_key(VK_LCONTROL, true).toggle_hands_free);
        assert!(!sm_csa.process_key(VK_LSHIFT, true).toggle_hands_free);
        let on = sm_csa.process_key(VK_LMENU, true);
        assert!(on.toggle_hands_free && on.suppress && sm_csa.hands_free_active);
        // Key auto-repeat while holding must not double-toggle OFF
        assert!(!sm_csa.process_key(VK_LMENU, true).toggle_hands_free);
        assert!(sm_csa.hands_free_active);
        // Releasing all 3 keys keeps hands-free active without emitting StopPtt
        assert!(!sm_csa.process_key(VK_LMENU, false).stop_ptt);
        assert!(!sm_csa.process_key(VK_LSHIFT, false).stop_ptt);
        assert!(!sm_csa.process_key(VK_LCONTROL, false).stop_ptt);
        assert!(sm_csa.hands_free_active);

        // Shift -> Ctrl -> Alt toggles hands-free OFF
        sm_csa.process_key(VK_LSHIFT, true);
        sm_csa.process_key(VK_LCONTROL, true);
        let off = sm_csa.process_key(VK_LMENU, true);
        assert!(off.toggle_hands_free && !sm_csa.hands_free_active);
    }

    // Default config enables Windows startup automatically
    assert!(AppConfig::default().run_at_startup);

    let mut sm_sp = HotkeyStateMachine::new("ctrl_space", true);
    sm_sp.process_key(VK_LCONTROL, true);
    assert!(sm_sp.process_key(VK_SPACE, true).start_ptt);
    assert!(sm_sp.process_key(VK_SPACE, false).stop_ptt);
    sm_sp.process_key(VK_LCONTROL, false);

    let mut sm2 = HotkeyStateMachine::new("ctrl_win", true);
    sm2.process_key(VK_LCONTROL, true);
    assert!(sm2.process_key(VK_LWIN, true).start_ptt);
    assert!(sm2.process_key(VK_LEFT, true).cancel_ptt);

    let (ui, _, cat) = classify_ui_context("chrome.exe", "Inbox - Gmail - Google Chrome");
    assert_eq!(ui, "chrome.exe::gmail");
    assert_eq!(cat, "email");
}

#[test]
fn test_hangover_agc_noise_rejection_and_waves() {
    let mut agc = HangoverAgc::new(16000);
    let quiet: Vec<f32> = (0..1600)
        .map(|i| 0.005 * (2.0 * std::f32::consts::PI * 240.0 * (i as f32) / 16000.0).sin())
        .collect();
    let silence: Vec<f32> = (0..1600)
        .map(|i| 0.0003 * (2.0 * std::f32::consts::PI * 60.0 * (i as f32) / 16000.0).sin())
        .collect();

    let mut boosted = Vec::new();
    for _ in 0..8 {
        boosted = agc.process_chunk(&quiet);
    }
    let rms = (boosted.iter().map(|v| v * v).sum::<f32>() / boosted.len() as f32).sqrt();
    assert!(rms > 0.045, "expected boosted rms > 0.045, got {rms}");
    assert!(agc.has_sustained_speech());
    assert_eq!(compute_visualizer_bars(&silence), [0.0; 10]);
    assert!(compute_visualizer_bars(&quiet).iter().cloned().fold(0.0f32, f32::max) > 0.20);
}

fn load_wav_at_rate(rel_path: &str, target_sr: u32, max_seconds: Option<f32>) -> Vec<f32> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel_path);
    assert!(path.exists(), "missing test WAV: {}", path.display());
    let bytes = std::fs::read(&path).unwrap();
    let channels = u16::from_le_bytes(bytes[22..24].try_into().unwrap()).max(1) as usize;
    let sr = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
    let mut pcm: Vec<f32> = bytes[44..]
        .chunks_exact(2 * channels)
        .map(|frame| {
            let mut sum = 0.0f32;
            for ch in 0..channels {
                sum += i16::from_le_bytes([frame[ch * 2], frame[ch * 2 + 1]]) as f32 / 32768.0;
            }
            sum / channels as f32
        })
        .collect();
    if let Some(secs) = max_seconds {
        let cap = (sr as f32 * secs) as usize;
        if pcm.len() > cap {
            pcm.truncate(cap);
        }
    }
    resample_linear(&pcm, sr, target_sr)
}

fn synthetic_ambient_noise(len: usize, sr: u32) -> Vec<f32> {
    let mut state: u32 = 0x1234_5678;
    (0..len)
        .map(|i| {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let white = ((state >> 16) as f32 / 65535.0) * 2.0 - 1.0;
            let t = (i as f32) / (sr as f32);
            let hum = (2.0 * std::f32::consts::PI * 60.0 * t).sin()
                + 0.4 * (2.0 * std::f32::consts::PI * 120.0 * t).sin();
            white * 0.004 + hum * 0.0025
        })
        .collect()
}

#[test]
fn test_moonshine_rust_ffi_medium_streaming_and_hallucination_guard() {
    let paths = temp_paths("ms");
    let lib = crate::get_moonshine_lib().expect("moonshine.dll should load");
    let model_dir = lib
        .resolve_or_download_model(&paths, "en", ModelArch::MediumStreaming, |_, _| {})
        .expect("medium_streaming model cached");
    let tr = MoonshineTranscriber::open(lib, &model_dir, ModelArch::MediumStreaming, 0.22, 30.0, 2.5)
        .expect("open medium_streaming");

    // 1. Standard audio through full 48 kHz RNNoise -> 16 kHz AGC frontend
    let pcm48 = load_wav_at_rate(r"assets\beckett.wav", 48_000, None);
    let st = tr.create_stream().unwrap();
    let mut fe = VoiceFrontendPipeline::new(PersistentMicCalibration::default());
    for chunk in pcm48.chunks(960) {
        let cond = fe.process_chunk(chunk, 48_000);
        st.add_audio(&cond, 16000).unwrap();
    }
    let tail = fe.flush();
    st.add_audio(&tail, 16000).unwrap();
    let txt = st.stop_and_finalize().unwrap().to_lowercase();
    assert!(txt.contains("failed") && txt.contains("better"), "got: {txt}");

    // 2. Very low / whisper-level speech (0.15x * 0.0135 = 0.0020 RMS) + fan/room noise (~0.0029 RMS, <0 dB SNR) at 48 kHz
    let whisper_speech = load_wav_at_rate(r"assets\two_cities.wav", 48_000, Some(10.0));
    let bg_noise = synthetic_ambient_noise(whisper_speech.len(), 48_000);
    let noisy_whisper: Vec<f32> = whisper_speech
        .iter()
        .zip(bg_noise.iter())
        .map(|(s, n)| s * 0.15 + n)
        .collect();
    let st_quiet = tr.create_stream().unwrap();
    let mut fe_quiet = VoiceFrontendPipeline::new(PersistentMicCalibration::default());
    let mut quiet_16k_buf = Vec::new();
    for chunk in noisy_whisper.chunks(960) {
        let cond = fe_quiet.process_chunk(chunk, 48_000);
        if !cond.is_empty() {
            quiet_16k_buf.extend_from_slice(&cond);
            st_quiet.add_audio(&cond, 16000).unwrap();
        }
    }
    let q_tail = fe_quiet.flush();
    if !q_tail.is_empty() {
        quiet_16k_buf.extend_from_slice(&q_tail);
        st_quiet.add_audio(&q_tail, 16000).unwrap();
    }
    assert!(fe_quiet.agc.has_sustained_speech(), "very low noisy speech should pass guard");
    let mut quiet_txt = st_quiet.stop_and_finalize().unwrap().to_lowercase();
    if quiet_txt.split_whitespace().count() <= 3 {
        let norm = normalize_quiet_utterance(&quiet_16k_buf, 0.16);
        let fb = tr.transcribe_without_streaming(&norm, 16000).unwrap().to_lowercase();
        if fb.split_whitespace().count() > quiet_txt.split_whitespace().count() {
            quiet_txt = fb;
        }
    }
    println!("WHISPER_0.15X_TRANSCRIPT={quiet_txt}");
    assert!(
        quiet_txt.contains("best of times") && quiet_txt.contains("worst of times"),
        "expected ultra-low speech transcript, got: {quiet_txt}"
    );

    // 3. Pure ambient fan noise + 60Hz/120Hz hum -> zero sustained speech & empty transcript (no hallucinations)
    let pure_noise = synthetic_ambient_noise(48_000 * 3, 48_000);
    let st_noise = tr.create_stream().unwrap();
    let mut fe_noise = VoiceFrontendPipeline::new(PersistentMicCalibration::default());
    for chunk in pure_noise.chunks(960) {
        let cond = fe_noise.process_chunk(chunk, 48_000);
        if !cond.is_empty() {
            st_noise.add_audio(&cond, 16000).unwrap();
        }
    }
    let n_tail = fe_noise.flush();
    if !n_tail.is_empty() {
        st_noise.add_audio(&n_tail, 16000).unwrap();
    }
    assert!(!fe_noise.agc.has_sustained_speech(), "pure noise should not pass sustained-speech guard");
    let noise_txt = st_noise.stop_and_finalize().unwrap().trim().to_string();
    assert!(noise_txt.is_empty(), "expected no hallucination on noise, got: {noise_txt:?}");

    let _ = std::fs::remove_dir_all(&paths.root);
}


#[test]
fn test_dashboard_nonblocking_reentrancy_and_tray() {
    use crate::ui::dashboard::DashboardManager;
    use crate::ui::tray::TrayIcon;
    use std::sync::Arc;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, FindWindowW, PeekMessageW, SendMessageW, TranslateMessage, MSG,
        PM_REMOVE, WM_CLOSE,
    };

    let paths = temp_paths("dash_ui");
    let store = Arc::new(BinaryStore::open(paths.clone()));
    store.ensure_app_profile("chrome.exe", "Google Chrome", "browser", true, false, false);
    store.upsert_correction("wristband", "Wispr Byte", "R", "R", GLOBAL_APP_ID, 1.0);
    store.append_history("chrome.exe", "Chrome", "test", "Test.", 1.2, 420.0, "medium_streaming");
    store.append_history("chrome.exe", "Chrome", "two", "Two.", 1.0, 580.0, "medium_streaming");

    let (hist, total, avg) = store.read_history_for_dashboard(10);
    assert_eq!(hist.len(), 2);
    assert_eq!(total, 2);
    assert!((avg - 500.0).abs() < 1.0);
    let (h_count, h_avg) = store.history_summary_stats();
    assert_eq!((h_count, h_avg.round() as i32), (2, 500));

    let tray = TrayIcon::create(HWND::default());
    tray.set_status("Ready");

    // Repeated open_or_focus + refresh_if_open must never deadlock on DASH_CTX or block UI thread
    let dash = DashboardManager::new(HWND::default(), Arc::clone(&store));
    let t0 = std::time::Instant::now();
    dash.open_or_focus(AppConfig::default(), UiAppearanceConfig::default(), |_| {}, |_| {}, || {});
    dash.refresh_if_open();
    dash.open_or_focus(AppConfig::default(), UiAppearanceConfig::default(), |_| {}, |_| {}, || {});
    assert!(t0.elapsed().as_secs_f32() < 3.0, "dashboard open/re-focus stalled");

    // Pump async WebView2 creation + WM_APP_DASH_DATA / WM_APP_MICS_READY messages on UI thread
    unsafe {
        let cls = windows::core::HSTRING::from("SayItWebDashboardClass");
        let title = windows::core::HSTRING::from("SayIt");
        let hwnd = FindWindowW(&cls, &title).unwrap_or_default();
        assert!(!hwnd.0.is_null(), "dashboard HWND should exist");

        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        let mut msg = MSG::default();
        while std::time::Instant::now() < deadline {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        SendMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    let _ = std::fs::remove_dir_all(&paths.root);
}


#[test]
fn test_ssd_bandit_rl_reward_penalty_and_bounding() {
    use crate::bandit_rl::{
        evaluate_trace_outcomes, BanditOutcome, DecisionKind, DictationDecisionTrace,
        MAX_POLICY_ARMS,
    };

    let paths = temp_paths("bandit_rl");
    let store = BinaryStore::open(paths.clone());
    let pers = Personalizer::new();
    let cfg = AppConfig::default();
    let ctx = ActiveWindowContext {
        hwnd: 1,
        process_name: "chrome.exe".to_string(),
        window_title: "Compose - Gmail".to_string(),
        ui_id: "chrome.exe::gmail".to_string(),
        display_name: "Gmail (Google Chrome)".to_string(),
        category: "email".to_string(),
        is_legacy_console: false,
    };

    // Teach fuzzy correction: "plie" -> "PLIEEEEEL"
    store.upsert_correction(
        "plie",
        "PLIEEEEEL",
        &phonetic_code("plie"),
        &tight_phonetic_code("plie"),
        &ctx.ui_id,
        1.0,
    );

    // 1. Before any penalty, phonetic match "plee" -> "PLIEEEEEL" is applied cleanly
    let r1 = pers.personalize(&store, "send my plee now", &ctx, &cfg);
    assert!(r1.final_text.contains("PLIEEEEEL"), "got: {}", r1.final_text);

    // 2. Simulate user accepting that dictation -> +1 reward stored on SSD policy.bin
    let accept_outcomes = evaluate_trace_outcomes(&r1.trace, &r1.final_text, None, false, 3.0);
    assert!(!accept_outcomes.is_empty());
    store.record_bandit_outcomes(&accept_outcomes, 0.03);
    assert!(store.read_policy_gain_bias() > 0.0);

    // 3. Teach unwanted fuzzy match: "close" -> "loose" and simulate user reverting it twice -> -2 penalty twice
    store.upsert_correction(
        "close",
        "loose",
        &phonetic_code("close"),
        &tight_phonetic_code("close"),
        &ctx.ui_id,
        1.0,
    );
    let trace_bad = DictationDecisionTrace {
        app_id: ctx.ui_id.clone(),
        mic_name: String::new(),
        applied_rules: vec![(true, "close".to_string(), "loose".to_string())],
        predicted_completion: None,
        used_point_format: false,
        was_quiet_boosted: true,
    };
    let pen1 = evaluate_trace_outcomes(&trace_bad, "Stay loose.", Some("Stay close."), false, 2.0);
    assert!(pen1.iter().any(|o| o.reward < 0.0));
    store.record_bandit_outcomes(&pen1, -0.05);
    store.record_bandit_outcomes(&pen1, 0.0);

    // Now the RL policy on SSD blocks the unwanted fuzzy rule ("klos" phonetic match -> "loose")!
    let r2 = pers.personalize(&store, "klos the door", &ctx, &cfg);
    assert!(
        !r2.final_text.contains("loose"),
        "penalized fuzzy rule should be suppressed, got: {}",
        r2.final_text
    );

    // 4. Verify PointFormatting suppression after user removes numbered list formatting twice
    let trace_pts = DictationDecisionTrace {
        app_id: ctx.ui_id.clone(),
        mic_name: String::new(),
        applied_rules: Vec::new(),
        predicted_completion: None,
        used_point_format: true,
        was_quiet_boosted: false,
    };
    let pen_pts = evaluate_trace_outcomes(
        &trace_pts,
        "1. First item\n2. Second item",
        Some("First item and second item"),
        false,
        2.5,
    );
    store.record_bandit_outcomes(&pen_pts, 0.0);
    store.record_bandit_outcomes(&pen_pts, 0.0);
    let r3 = pers.personalize(&store, "Point one alpha Point two beta", &ctx, &cfg);
    assert!(
        !r3.final_text.contains("\n2."),
        "penalized point formatting should suppress in same UI, got: {:?}",
        r3.final_text
    );

    // 5. Verify encrypted binary policy.bin exists on SSD and is NOT plaintext JSON/CSV, bounded to MAX_POLICY_ARMS
    let bulk: Vec<BanditOutcome> = (0..(MAX_POLICY_ARMS + 100))
        .map(|i| BanditOutcome {
            kind: DecisionKind::ExactRule,
            app_id: ctx.ui_id.clone(),
            action: format!("w{i}->t{i}"),
            reward: 1.0,
        })
        .collect();
    store.record_bandit_outcomes(&bulk, 0.0);
    let (arms, rewards, penalties) = store.read_policy_summary();
    assert!(arms <= MAX_POLICY_ARMS, "policy arms must stay bounded <= {MAX_POLICY_ARMS}, got {arms}");
    assert!(rewards > 0.0 && penalties > 0.0);

    let raw_policy = std::fs::read(paths.data_dir.join("policy.bin")).unwrap();
    assert_eq!(&raw_policy[..4], b"WB01");
    let policy_str = String::from_utf8_lossy(&raw_policy);
    assert!(!policy_str.contains("PLIEEEEEL") && !policy_str.contains("w500"));

    let _ = std::fs::remove_dir_all(&paths.root);
}

#[test]
fn test_bluetooth_headset_auto_priority_and_per_mic_bias() {
    use crate::audio_dsp::{classify_mic_device, pick_best_auto_device_name, MicKind};
    use crate::bandit_rl::BanditOutcome;

    let laptop_mic = "Microphone Array (Intel® Smart Sound Technology for Digital Microphones)".to_string();
    let bt_buds = "Headset (OnePlus Buds Pro Hands-Free AG Audio)".to_string();
    let usb_headset = "Headset Microphone (HyperX Cloud II USB Audio)".to_string();
    let loopback = "Stereo Mix (Senary Audio)".to_string();

    assert_eq!(classify_mic_device(&laptop_mic), MicKind::LaptopBuiltIn);
    assert_eq!(classify_mic_device(&bt_buds), MicKind::Bluetooth);
    assert_eq!(classify_mic_device(&usb_headset), MicKind::WiredHeadset);
    assert_eq!(classify_mic_device(&loopback), MicKind::VirtualLoopback);

    // 1. Bluetooth earbuds + laptop mic + loopback -> picks Bluetooth earbuds first
    let devs_with_bt = vec![laptop_mic.clone(), loopback.clone(), usb_headset.clone(), bt_buds.clone()];
    assert_eq!(
        pick_best_auto_device_name(&devs_with_bt, Some(&laptop_mic)),
        Some(bt_buds.as_str())
    );

    // 2. USB wired headset + laptop mic -> picks wired headset over laptop array
    let devs_wired = vec![laptop_mic.clone(), loopback.clone(), usb_headset.clone()];
    assert_eq!(
        pick_best_auto_device_name(&devs_wired, Some(&laptop_mic)),
        Some(usb_headset.as_str())
    );

    // 3. No headphones connected -> cleanly uses laptop built-in mic, ignoring loopback
    let devs_laptop_only = vec![loopback, laptop_mic.clone()];
    assert_eq!(
        pick_best_auto_device_name(&devs_laptop_only, Some(&laptop_mic)),
        Some(laptop_mic.as_str())
    );

    // 4. Per-mic gain_bias stays isolated on SSD policy.bin without schema change
    let paths = temp_paths("bt_bias");
    let store = BinaryStore::open(paths.clone());
    store.record_bandit_outcomes_for_mic(&Vec::<BanditOutcome>::new(), &bt_buds, 0.12);
    store.record_bandit_outcomes_for_mic(&Vec::<BanditOutcome>::new(), &laptop_mic, -0.08);
    assert!((store.read_policy_gain_bias_for_mic(&bt_buds) - 0.12).abs() < 1e-4);
    assert!((store.read_policy_gain_bias_for_mic(&laptop_mic) + 0.08).abs() < 1e-4);

    let _ = std::fs::remove_dir_all(&paths.root);
}

#[test]
fn test_injector_target_window_recheck_blocks_wrong_app_and_tab_switch() {
    use crate::injector::is_same_target_window;

    let gmail_tab = ActiveWindowContext {
        hwnd: 0x1234,
        process_name: "chrome.exe".to_string(),
        window_title: "Inbox - Gmail - Google Chrome".to_string(),
        ui_id: "chrome.exe::gmail".to_string(),
        display_name: "Gmail (Google Chrome)".to_string(),
        category: "email".to_string(),
        is_legacy_console: false,
    };

    // Minor title update in same app & HWND stays allowed
    let mut gmail_updated_title = gmail_tab.clone();
    gmail_updated_title.window_title = "Inbox (2) - Gmail - Google Chrome".to_string();
    assert!(is_same_target_window(&gmail_tab, &gmail_updated_title));

    // Switching to another app window (different HWND) is blocked
    let slack_window = ActiveWindowContext {
        hwnd: 0x5678,
        process_name: "slack.exe".to_string(),
        window_title: "Slack".to_string(),
        ui_id: "slack.exe".to_string(),
        display_name: "Slack".to_string(),
        category: "chat".to_string(),
        is_legacy_console: false,
    };
    assert!(!is_same_target_window(&gmail_tab, &slack_window));

    // Switching tabs inside the same Chrome HWND (gmail -> slack) is also blocked
    let chrome_slack_tab = ActiveWindowContext {
        hwnd: 0x1234,
        process_name: "chrome.exe".to_string(),
        window_title: "Slack - Google Chrome".to_string(),
        ui_id: "chrome.exe::slack".to_string(),
        display_name: "Slack (Google Chrome)".to_string(),
        category: "chat".to_string(),
        is_legacy_console: false,
    };
    assert!(!is_same_target_window(&gmail_tab, &chrome_slack_tab));
}

#[test]
fn test_injector_newline_uses_shift_enter_in_gui_apps() {
    use crate::hotkey::{VK_LSHIFT, VK_RETURN};
    use crate::injector::{build_unicode_inputs, should_use_shift_enter_for_newline};
    use windows::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_KEYUP;

    let chat_ctx = ctx("slack.exe", "chat", "Slack");
    assert!(should_use_shift_enter_for_newline(&chat_ctx));

    let code_ctx = ctx("code.exe", "code", "VS Code");
    assert!(should_use_shift_enter_for_newline(&code_ctx));

    let mut legacy_cmd = ctx("cmd.exe", "terminal", "Command Prompt");
    legacy_cmd.is_legacy_console = true;
    assert!(!should_use_shift_enter_for_newline(&legacy_cmd));

    // Verify "a\nb" emits Shift+Enter (VK_LSHIFT down -> VK_RETURN down -> VK_RETURN up -> VK_LSHIFT up)
    let inputs = build_unicode_inputs("a\nb", true);
    let vk_seq: Vec<(u16, bool)> = unsafe {
        inputs
            .iter()
            .map(|inp| {
                let ki = inp.Anonymous.ki;
                (ki.wVk.0, (ki.dwFlags.0 & KEYEVENTF_KEYUP.0) != 0)
            })
            .collect()
    };

    // 'a' down/up (2 unicode events), '\n' Shift+Enter (4 vk events), 'b' down/up (2 unicode events)
    assert_eq!(vk_seq.len(), 8);
    assert_eq!(vk_seq[2], (VK_LSHIFT, false));
    assert_eq!(vk_seq[3], (VK_RETURN, false));
    assert_eq!(vk_seq[4], (VK_RETURN, true));
    assert_eq!(vk_seq[5], (VK_LSHIFT, true));
}

#[test]
fn test_word_confidence_gating_and_caret_context_formatting() {
    use crate::moonshine::WordConfidence;

    let paths = temp_paths("conf_ctx");
    let store = BinaryStore::open(paths.clone());
    let pers = Personalizer::new();
    let cfg = AppConfig::default();
    let gmail = ctx("chrome.exe::gmail", "email", "Gmail");

    store.upsert_correction(
        "plie",
        "PLIEEEEEL",
        &phonetic_code("plie"),
        &tight_phonetic_code("plie"),
        GLOBAL_APP_ID,
        1.0,
    );

    // High confidence on "plee" blocks fuzzy phonetic overwrite; low confidence allows it.
    let high_conf = vec![WordConfidence {
        text: "plee".to_string(),
        confidence: 0.92,
    }];
    let kept = pers.personalize_with_context(&store, "my plee.", &high_conf, &gmail, &cfg, None);
    assert_eq!(kept.final_text, "My plee.");

    let low_conf = vec![WordConfidence {
        text: "plee".to_string(),
        confidence: 0.45,
    }];
    let fixed = pers.personalize_with_context(&store, "my plee.", &low_conf, &gmail, &cfg, None);
    assert_eq!(fixed.final_text, "My PLIEEEEEL.");

    // Mid-sentence cursor context adds leading space and suppresses forced uppercase.
    let cont = pers.personalize_with_context(
        &store,
        "this works well",
        &[],
        &gmail,
        &cfg,
        Some("Hello"),
    );
    assert_eq!(cont.final_text, " this works well.");

    // After sentence boundary + trailing space, no extra space and capitalizes cleanly.
    let new_sent = pers.personalize_with_context(
        &store,
        "this works well",
        &[],
        &gmail,
        &cfg,
        Some("Hello. "),
    );
    assert_eq!(new_sent.final_text, "This works well.");

    let _ = std::fs::remove_dir_all(&paths.root);
}

#[test]
fn test_screen_keyterms_clipboard_filter_and_clean_fallback() {
    use crate::injector::clipboard_format_is_copyable;
    use crate::win_context::extract_screen_keyterms;

    let terms = extract_screen_keyterms(
        "audio_dsp.rs - wispr-byte - Visual Studio Code",
        Some("Check MoonshineTranscriber with Shubham before deploy"),
        16,
    );
    assert!(terms.iter().any(|t| t == "audio_dsp"));
    assert!(terms.iter().any(|t| t == "MoonshineTranscriber"));
    assert!(terms.iter().any(|t| t == "Shubham"));
    assert!(!terms.iter().any(|t| t == "Visual" || t == "Studio" || t == "Code"));

    assert!(clipboard_format_is_copyable(13)); // CF_UNICODETEXT
    assert!(clipboard_format_is_copyable(8)); // CF_DIB
    assert!(!clipboard_format_is_copyable(2)); // CF_BITMAP
    assert!(!clipboard_format_is_copyable(14)); // CF_ENHMETAFILE

    let mut fe = VoiceFrontendPipeline::new(PersistentMicCalibration::default());
    let quiet: Vec<f32> = (0..4800)
        .map(|i| 0.004 * (2.0 * std::f32::consts::PI * 240.0 * (i as f32) / 48000.0).sin())
        .collect();
    let (cond, clean) = fe.process_chunk_with_clean(&quiet, 48_000);
    assert!(!cond.is_empty() && cond.len() == clean.len());
    let cond_rms = (cond.iter().map(|v| v * v).sum::<f32>() / cond.len() as f32).sqrt();
    let clean_rms = (clean.iter().map(|v| v * v).sum::<f32>() / clean.len() as f32).sqrt();
    assert!(cond_rms > clean_rms, "AGC should boost conditioned > pre-AGC clean");
}

#[test]
fn test_dictation_chime_wav_header_and_bounds() {
    use crate::audio_dsp::build_chime_wav_bytes;

    let wav = build_chime_wav_bytes();
    assert!(wav.len() > 44 && wav.len() < 16_384);
    assert_eq!(&wav[0..4], b"RIFF");
    assert_eq!(&wav[8..16], b"WAVEfmt ");
    assert_eq!(&wav[36..40], b"data");
    let sr = u32::from_le_bytes(wav[24..28].try_into().unwrap());
    assert_eq!(sr, 24_000);
    let data_len = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
    assert_eq!(wav.len(), 44 + data_len);
    // Verify chime stays soft and never clips
    let max_abs = wav[44..]
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs())
        .max()
        .unwrap_or(0);
    assert!(max_abs > 1000 && max_abs < 10_000, "unexpected chime peak: {max_abs}");
}
