use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

pub const APP_NAME: &str = "বাংলা ভয়েস টাইপ";
pub const APP_NAME_EN: &str = "BanglaVoiceTypeRust";
pub const APP_VERSION: &str = "2.0.0";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub text: String,
    pub timestamp: String,
    pub language: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub language: String,
    pub engine: String,
    pub groq_api_key: String,
    pub gemini_api_key: String,
    pub dictation_mode: String,
    pub continuous_pause_sec: f32,
    pub hotkey_mode: String,
    pub toggle_hotkey: String,
    pub start_hotkey: String,
    pub stop_hotkey: String,
    pub input_device_name: Option<String>,
    pub theme: String,
    pub hud_mode: String,
    pub hud_x: Option<i32>,
    pub hud_y: Option<i32>,
    pub sound_cues: bool,
    pub smart_punctuation: bool,
    pub smart_cleanup: bool,
    pub append_space: bool,
    pub paste_delay_ms: u64,
    pub minimize_to_tray: bool,
    pub start_with_windows: bool,
    pub auto_stop_silence_sec: f32,
    pub history: Vec<HistoryEntry>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            language: "bn-BD".to_string(),
            engine: "google".to_string(),
            groq_api_key: String::new(),
            gemini_api_key: String::new(),
            dictation_mode: "single".to_string(),
            continuous_pause_sec: 1.3,
            hotkey_mode: "toggle".to_string(),
            toggle_hotkey: "F4".to_string(),
            start_hotkey: "F4".to_string(),
            stop_hotkey: "F9".to_string(),
            input_device_name: None,
            theme: "dark".to_string(),
            hud_mode: "always".to_string(),
            hud_x: None,
            hud_y: None,
            sound_cues: true,
            smart_punctuation: true,
            smart_cleanup: true,
            append_space: true,
            paste_delay_ms: 120,
            minimize_to_tray: true,
            start_with_windows: false,
            auto_stop_silence_sec: 0.0,
            history: Vec::new(),
        }
    }
}

pub fn get_config_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(APP_NAME_EN);
    let _ = fs::create_dir_all(&base);
    base
}

pub fn get_config_path() -> PathBuf {
    get_config_dir().join("config.json")
}

impl AppConfig {
    pub fn load() -> Self {
        let path = get_config_path();
        if !path.exists() {
            return Self::default();
        }
        match fs::read_to_string(&path) {
            Ok(raw) => {
                let mut cfg: AppConfig = serde_json::from_str(&raw).unwrap_or_default();
                if !matches!(cfg.engine.as_str(), "google" | "groq" | "gemini") {
                    cfg.engine = "google".to_string();
                }
                if !matches!(cfg.dictation_mode.as_str(), "single" | "continuous") {
                    cfg.dictation_mode = "single".to_string();
                }
                if !matches!(cfg.theme.as_str(), "dark" | "light") {
                    cfg.theme = "dark".to_string();
                }
                if !matches!(cfg.hud_mode.as_str(), "always" | "recording" | "hidden") {
                    cfg.hud_mode = "always".to_string();
                }
                cfg.history.truncate(40);
                cfg
            }
            Err(_) => Self::default(),
        }
    }

    pub fn save(&mut self) {
        self.history.truncate(40);
        let path = get_config_path();
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = fs::write(path, json);
        }
    }

    pub fn add_history(&mut self, text: String, timestamp: String, language: String) {
        self.history.insert(
            0,
            HistoryEntry {
                text,
                timestamp,
                language,
            },
        );
        self.save();
    }
}

pub fn set_windows_startup(enabled: bool) -> bool {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let path = r"Software\Microsoft\Windows\CurrentVersion\Run";
    let Ok(key) = hkcu.open_subkey_with_flags(path, KEY_SET_VALUE) else {
        return false;
    };

    if enabled {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let cmd = format!("\"{}\" --minimized", exe.display());
        key.set_value(APP_NAME_EN, &cmd).is_ok()
    } else {
        let _ = key.delete_value(APP_NAME_EN);
        true
    }
}
