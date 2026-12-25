use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

use crate::win32_helpers::{dpapi_decrypt_string, dpapi_encrypt_string, is_dpapi_encrypted};

pub const APP_NAME: &str = "বাংলা ভয়েস টাইপ";
pub const APP_NAME_EN: &str = "BanglaVoiceTypeRust";
pub const APP_VERSION: &str = "2.1.0";
pub const GITHUB_REPO_URL: &str = "https://github.com/rafizulhasan/Bangla-Voice-Type";
pub const GITHUB_RELEASES_API_URL: &str =
    "https://api.github.com/repos/rafizulhasan/Bangla-Voice-Type/releases/latest";
pub const DEVELOPER_NAME: &str = "MD. RAFIZUL HASAN";
pub const DEVELOPER_TELEGRAM_URL: &str = "https://t.me/mdrafizulhasan";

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
    pub webspeech_speed_mode: String,
    pub tech_term_fix: bool,
    pub webspeech_port: u16,
    pub groq_api_key: String,
    pub gemini_api_key: String,
    pub dictation_mode: String,
    pub continuous_pause_sec: f32,
    pub hotkey_mode: String,
    pub toggle_hotkey: String,
    pub start_hotkey: String,
    pub stop_hotkey: String,
    pub rewrite_hotkey: String,
    pub input_device_name: Option<String>,
    pub theme: String,
    pub hud_mode: String,
    pub hud_preview_bubble: bool,
    pub hud_x: Option<i32>,
    pub hud_y: Option<i32>,
    pub sound_cues: bool,
    pub smart_punctuation: bool,
    pub smart_cleanup: bool,
    pub auto_fallback: bool,
    pub app_aware_tone: bool,
    pub translate_to_english: bool,
    pub custom_dictionary: String,
    pub voice_macros: String,
    pub typing_mode: String,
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
            webspeech_speed_mode: "fast".to_string(),
            tech_term_fix: true,
            webspeech_port: 47892,
            groq_api_key: String::new(),
            gemini_api_key: String::new(),
            dictation_mode: "single".to_string(),
            continuous_pause_sec: 1.3,
            hotkey_mode: "toggle".to_string(),
            toggle_hotkey: "F4".to_string(),
            start_hotkey: "F4".to_string(),
            stop_hotkey: "F9".to_string(),
            rewrite_hotkey: "Control+Shift+F4".to_string(),
            input_device_name: None,
            theme: "dark".to_string(),
            hud_mode: "always".to_string(),
            hud_preview_bubble: true,
            hud_x: None,
            hud_y: None,
            sound_cues: true,
            smart_punctuation: true,
            smart_cleanup: true,
            auto_fallback: true,
            app_aware_tone: true,
            translate_to_english: false,
            custom_dictionary: String::new(),
            voice_macros: String::new(),
            typing_mode: "smart".to_string(),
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
                if !matches!(cfg.engine.as_str(), "webspeech" | "google" | "groq" | "gemini") {
                    cfg.engine = "google".to_string();
                }
                if !matches!(cfg.webspeech_speed_mode.as_str(), "fast" | "smart") {
                    cfg.webspeech_speed_mode = "fast".to_string();
                }
                cfg.webspeech_port = cfg.webspeech_port.clamp(1024, 65535);
                if !matches!(cfg.dictation_mode.as_str(), "single" | "continuous") {
                    cfg.dictation_mode = "single".to_string();
                }
                if !matches!(cfg.hotkey_mode.as_str(), "toggle" | "dual" | "ptt") {
                    cfg.hotkey_mode = "toggle".to_string();
                }
                if !matches!(cfg.typing_mode.as_str(), "smart" | "unicode" | "clipboard") {
                    cfg.typing_mode = "smart".to_string();
                }
                if !matches!(cfg.theme.as_str(), "dark" | "light") {
                    cfg.theme = "dark".to_string();
                }
                if !matches!(cfg.hud_mode.as_str(), "always" | "recording" | "hidden") {
                    cfg.hud_mode = "always".to_string();
                }
                cfg.continuous_pause_sec = cfg.continuous_pause_sec.clamp(0.75, 3.5);
                cfg.auto_stop_silence_sec = cfg.auto_stop_silence_sec.clamp(0.0, 15.0);
                cfg.paste_delay_ms = cfg.paste_delay_ms.clamp(60, 500);
                cfg.history.truncate(40);

                // Transparently decrypt DPAPI-protected keys and migrate legacy plaintext keys on disk
                let mut needs_encrypt_migration = false;
                if !cfg.groq_api_key.trim().is_empty() {
                    if is_dpapi_encrypted(&cfg.groq_api_key) {
                        cfg.groq_api_key = dpapi_decrypt_string(&cfg.groq_api_key).unwrap_or_default();
                    } else {
                        needs_encrypt_migration = true;
                    }
                }
                if !cfg.gemini_api_key.trim().is_empty() {
                    if is_dpapi_encrypted(&cfg.gemini_api_key) {
                        cfg.gemini_api_key = dpapi_decrypt_string(&cfg.gemini_api_key).unwrap_or_default();
                    } else {
                        needs_encrypt_migration = true;
                    }
                }
                if needs_encrypt_migration {
                    cfg.save();
                }
                cfg
            }
            Err(_) => Self::default(),
        }
    }

    pub fn save(&mut self) {
        self.history.truncate(40);
        self.continuous_pause_sec = self.continuous_pause_sec.clamp(0.75, 3.5);
        self.auto_stop_silence_sec = self.auto_stop_silence_sec.clamp(0.0, 15.0);
        self.paste_delay_ms = self.paste_delay_ms.clamp(60, 500);
        if !matches!(self.engine.as_str(), "webspeech" | "google" | "groq" | "gemini") {
            self.engine = "google".to_string();
        }
        if !matches!(self.webspeech_speed_mode.as_str(), "fast" | "smart") {
            self.webspeech_speed_mode = "fast".to_string();
        }
        self.webspeech_port = self.webspeech_port.clamp(1024, 65535);
        if !matches!(self.hotkey_mode.as_str(), "toggle" | "dual" | "ptt") {
            self.hotkey_mode = "toggle".to_string();
        }
        if !matches!(self.typing_mode.as_str(), "smart" | "unicode" | "clipboard") {
            self.typing_mode = "smart".to_string();
        }

        // Encrypt API keys with Windows DPAPI on disk while keeping in-memory struct decrypted
        let mut disk_copy = self.clone();
        if !disk_copy.groq_api_key.trim().is_empty() {
            if let Ok(enc) = dpapi_encrypt_string(&disk_copy.groq_api_key) {
                disk_copy.groq_api_key = enc;
            }
        }
        if !disk_copy.gemini_api_key.trim().is_empty() {
            if let Ok(enc) = dpapi_encrypt_string(&disk_copy.gemini_api_key) {
                disk_copy.gemini_api_key = enc;
            }
        }

        let path = get_config_path();
        if let Ok(json) = serde_json::to_string_pretty(&disk_copy) {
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
