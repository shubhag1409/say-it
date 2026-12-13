use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const APP_NAME: &str = "Say it";
pub const GLOBAL_APP_ID: &str = "__global__";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub language: String,
    pub model_arch: String, // medium_streaming | small_streaming | tiny_streaming | base | tiny
    pub input_device_name: Option<String>,
    pub vad_threshold: f32,
    pub vad_max_segment_duration: f32,
    pub keyterm_boost: f32,
    pub hotkey_mode: String, // ctrl_alt | ctrl_win | ctrl_space | right_alt | f8
    pub suppress_start_menu: bool,
    pub hands_free_hotkey_enabled: bool,
    pub slow_speech_mode: bool,
    pub word_prediction_enabled: bool,
    pub live_preview_enabled: bool,
    pub auto_learn_corrections: bool,
    pub correction_watch_seconds: f32,
    pub per_app_adaptation: bool,
    pub smart_punctuation: bool,
    pub remove_fillers: bool,
    pub paste_injection_threshold_chars: usize,
    pub restore_clipboard: bool,
    pub append_trailing_space: bool,
    pub show_overlay_when_idle: bool,
    pub run_at_startup: bool,
    pub sound_feedback: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            language: "en".to_string(),
            model_arch: "medium_streaming".to_string(),
            input_device_name: None,
            vad_threshold: 0.22,
            vad_max_segment_duration: 30.0,
            keyterm_boost: 2.5,
            hotkey_mode: "ctrl_alt".to_string(),
            suppress_start_menu: true,
            hands_free_hotkey_enabled: true,
            slow_speech_mode: true,
            word_prediction_enabled: true,
            live_preview_enabled: false,
            auto_learn_corrections: true,
            correction_watch_seconds: 22.0,
            per_app_adaptation: true,
            smart_punctuation: true,
            remove_fillers: true,
            paste_injection_threshold_chars: 12,
            restore_clipboard: true,
            append_trailing_space: false,
            show_overlay_when_idle: true,
            run_at_startup: true,
            sound_feedback: true,
        }
    }
}

/// UI appearance and overlay pill preferences copied from SayIt1, stored in `appearance.bin`
/// separately so `AppConfig` binary layout remains backward-compatible with `config.bin`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UiAppearanceConfig {
    pub app_theme: String,             // "light" | "dark" | "claude" | "teal" | "teal-dark"
    pub wave_theme: String,            // "black-white" | "black-blue" | "black-rainbow" | "custom"
    pub custom_wave_mode: String,      // "solid" | "gradient"
    pub custom_wave_from: String,      // "#a78bfa"
    pub custom_wave_to: String,        // "#f472b6"
    pub overlay_width: String,         // "short" | "medium" | "long"
    pub overlay_show_duration: bool,
}

impl Default for UiAppearanceConfig {
    fn default() -> Self {
        Self {
            app_theme: "teal-dark".to_string(),
            wave_theme: "black-rainbow".to_string(),
            custom_wave_mode: "gradient".to_string(),
            custom_wave_from: "#a78bfa".to_string(),
            custom_wave_to: "#f472b6".to_string(),
            overlay_width: "medium".to_string(),
            overlay_show_duration: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub root: PathBuf,
    pub data_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub models_dir: PathBuf,
}

impl AppPaths {
    pub fn ensure() -> Self {
        let custom_override = std::env::var("SAY_IT_DATA_DIR")
            .ok()
            .or_else(|| std::env::var("WISPR_BYTE_DATA_DIR").ok());
        let using_default_local = custom_override.is_none();
        let root = if let Some(override_dir) = custom_override {
            PathBuf::from(override_dir)
        } else if let Ok(local) = std::env::var("LOCALAPPDATA") {
            PathBuf::from(local).join("SayIt")
        } else {
            PathBuf::from(".").join("SayItData")
        };

        let data_dir = root.join("data");
        let logs_dir = root.join("logs");
        let models_dir = root.join("models");

        let _ = std::fs::create_dir_all(&data_dir);
        let _ = std::fs::create_dir_all(&logs_dir);
        let _ = std::fs::create_dir_all(&models_dir);

        // One-time non-destructive migration of existing WisprByte encrypted vault -> SayIt
        if using_default_local && !data_dir.join("config.bin").exists() {
            if let Ok(local) = std::env::var("LOCALAPPDATA") {
                let legacy_data = PathBuf::from(local).join("WisprByte").join("data");
                if legacy_data.join("vault.key").exists() {
                    if let Ok(entries) = std::fs::read_dir(&legacy_data) {
                        for ent in entries.flatten() {
                            let src = ent.path();
                            if src.is_file() {
                                if let Some(name) = src.file_name() {
                                    let dst = data_dir.join(name);
                                    if !dst.exists() {
                                        let _ = std::fs::copy(&src, &dst);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        Self {
            root,
            data_dir,
            logs_dir,
            models_dir,
        }
    }
}
