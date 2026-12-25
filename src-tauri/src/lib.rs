pub mod audio_engine;
pub mod config;
pub mod typer;
pub mod updater;
pub mod webspeech_bridge;
pub mod win32_helpers;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Local;
use serde::Serialize;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, Position, Size, State, WindowEvent,
    Wry,
};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

use audio_engine::{
    build_engine_chain, engine_display_name, list_input_devices, play_cue, run_recording_session,
    run_retry_transcription, test_engine_api_key, InputDeviceOption, SessionParams,
    TranscriptionPayload, VoiceSessionHandle,
};
use config::{
    set_windows_startup, AppConfig, APP_NAME, APP_VERSION, DEVELOPER_NAME,
    DEVELOPER_TELEGRAM_URL, GITHUB_REPO_URL,
};
use typer::{
    apply_custom_replacements, apply_smart_punctuation, clean_spoken_text_local,
    copy_to_clipboard, expand_voice_macros, normalize_tech_terms, normalize_whitespace_only,
    postprocess_for_app_tone, type_text_system_wide,
};
use updater::{check_for_updates as check_github_updates, download_and_prepare_update, UpdateInfo};
use webspeech_bridge::{
    open_helper_in_chrome, WebSpeechBridge, WebSpeechSessionParams, WebSpeechStatus,
};
use win32_helpers::{
    apply_no_activate, capture_selected_text, get_foreground_app_info, is_foreground_window,
    is_shortcut_held, parse_shortcut_vks, wait_for_pid_exit,
};

pub struct TrayHandles {
    pub toggle_rec: MenuItem<Wry>,
    pub hud_chk: CheckMenuItem<Wry>,
    pub live_chk: CheckMenuItem<Wry>,
    pub translate_chk: CheckMenuItem<Wry>,
    pub ws_smart_chk: CheckMenuItem<Wry>,
    pub eng_webspeech: CheckMenuItem<Wry>,
    pub eng_google: CheckMenuItem<Wry>,
    pub eng_groq: CheckMenuItem<Wry>,
    pub eng_gemini: CheckMenuItem<Wry>,
    pub lang_bn_bd: CheckMenuItem<Wry>,
    pub lang_bn_en: CheckMenuItem<Wry>,
    pub lang_bn_in: CheckMenuItem<Wry>,
    pub lang_en_us: CheckMenuItem<Wry>,
}

pub struct AppState {
    pub config: Mutex<AppConfig>,
    pub engine_state: Mutex<String>,
    pub session_handle: Mutex<Option<VoiceSessionHandle>>,
    pub webspeech: Arc<WebSpeechBridge>,
    pub last_audio: Mutex<Option<Vec<i16>>>,
    pub force_quit: AtomicBool,
    pub restarting: AtomicBool,
    pub last_hotkey: Mutex<Option<Instant>>,
    pub tray_handles: Mutex<Option<TrayHandles>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppMeta {
    pub developer_name: String,
    pub developer_telegram_url: String,
    pub github_url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BootstrapPayload {
    pub config: AppConfig,
    pub engine_state: String,
    pub devices: Vec<InputDeviceOption>,
    pub version: String,
    pub has_last_audio: bool,
    pub webspeech_status: WebSpeechStatus,
    pub meta: AppMeta,
}

#[derive(Debug, Clone, Serialize)]
pub struct TypedNotification {
    pub text: String,
    pub is_chunk: bool,
    pub pasted: bool,
    pub engine_used: String,
    pub fallback_from: Option<String>,
    pub is_rewrite: bool,
    pub translated: bool,
    pub macro_expanded: bool,
    pub app_tone: String,
}

fn normalize_shortcut(raw: &str) -> String {
    let parts: Vec<String> = raw
        .split('+')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|part| match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => "Control".to_string(),
            "shift" => "Shift".to_string(),
            "alt" => "Alt".to_string(),
            "space" => "Space".to_string(),
            "enter" | "return" => "Enter".to_string(),
            "tab" => "Tab".to_string(),
            "esc" | "escape" => "Escape".to_string(),
            "backspace" => "Backspace".to_string(),
            "insert" => "Insert".to_string(),
            "delete" => "Delete".to_string(),
            "home" => "Home".to_string(),
            "end" => "End".to_string(),
            "page up" | "pageup" => "PageUp".to_string(),
            "page down" | "pagedown" => "PageDown".to_string(),
            "pause" => "Pause".to_string(),
            "scroll lock" | "scrolllock" => "ScrollLock".to_string(),
            other => {
                if other.starts_with('f') && other[1..].chars().all(|c| c.is_ascii_digit()) {
                    other.to_ascii_uppercase()
                } else if other.len() == 1 && other.chars().all(|c| c.is_ascii_alphanumeric()) {
                    other.to_ascii_uppercase()
                } else {
                    let mut chars = part.chars();
                    match chars.next() {
                        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                        None => String::new(),
                    }
                }
            }
        })
        .collect();
    if parts.is_empty() {
        "F4".to_string()
    } else {
        parts.join("+")
    }
}

fn emit_state_and_sync(app: &AppHandle, new_state: &str) {
    if let Some(st) = app.try_state::<AppState>() {
        *st.engine_state.lock().unwrap() = new_state.to_string();
        if let Some(th) = st.tray_handles.lock().unwrap().as_ref() {
            let rec_text = match new_state {
                "recording" => "রেকর্ডিং বন্ধ করুন",
                "processing" => "রূপান্তর হচ্ছে...",
                _ => "রেকর্ডিং শুরু করুন",
            };
            let _ = th.toggle_rec.set_text(rec_text);
        }
    }
    let _ = app.emit("engine-state", new_state.to_string());
    sync_hud_visibility(app);
}

fn sync_tray_checks(app: &AppHandle) {
    let Some(st) = app.try_state::<AppState>() else {
        return;
    };
    let cfg = st.config.lock().unwrap().clone();
    let guard = st.tray_handles.lock().unwrap();
    if let Some(th) = guard.as_ref() {
        let _ = th.hud_chk.set_checked(cfg.hud_mode != "hidden");
        let _ = th.live_chk.set_checked(cfg.dictation_mode == "continuous");
        let _ = th.translate_chk.set_checked(cfg.translate_to_english);
        let _ = th.ws_smart_chk.set_checked(cfg.webspeech_speed_mode == "smart");
        let _ = th.eng_webspeech.set_checked(cfg.engine == "webspeech");
        let _ = th.eng_google.set_checked(cfg.engine == "google");
        let _ = th.eng_groq.set_checked(cfg.engine == "groq");
        let _ = th.eng_gemini.set_checked(cfg.engine == "gemini");
        let _ = th.lang_bn_bd.set_checked(cfg.language == "bn-BD");
        let _ = th.lang_bn_en.set_checked(cfg.language == "bn-en");
        let _ = th.lang_bn_in.set_checked(cfg.language == "bn-IN");
        let _ = th.lang_en_us.set_checked(cfg.language == "en-US");
    }
    if let Some(tray) = app.tray_by_id("main-tray") {
        let _ = tray.set_tooltip(Some(format!("{APP_NAME} — {}", cfg.engine)));
    }
}

fn place_hud_default(app: &AppHandle) {
    let Some(hud) = app.get_webview_window("hud") else {
        return;
    };
    if let Ok(Some(monitor)) = hud.primary_monitor() {
        let scale = monitor.scale_factor();
        let m_pos = monitor.position();
        let m_size = monitor.size();
        let hud_size = hud
            .outer_size()
            .unwrap_or(PhysicalSize::new((140.0 * scale) as u32, (50.0 * scale) as u32));
        let x = m_pos.x + ((m_size.width as i32 - hud_size.width as i32) / 2);
        let y = m_pos.y + m_size.height as i32 - hud_size.height as i32 - (68.0 * scale) as i32;
        let _ = hud.set_position(Position::Physical(PhysicalPosition::new(x, y)));
    }
}

fn sync_hud_visibility(app: &AppHandle) {
    let Some(st) = app.try_state::<AppState>() else {
        return;
    };
    let cfg = st.config.lock().unwrap().clone();
    let state_str = st.engine_state.lock().unwrap().clone();
    let should_show =
        cfg.hud_mode == "always" || (cfg.hud_mode == "recording" && state_str != "idle");

    if let Some(hud) = app.get_webview_window("hud") {
        if should_show {
            if let Ok(hwnd) = hud.hwnd() {
                apply_no_activate(hwnd.0 as isize);
            }
            let _ = hud.show();
        } else {
            let _ = hud.hide();
        }
    }
}

fn allow_hotkey(app: &AppHandle) -> bool {
    let Some(st) = app.try_state::<AppState>() else {
        return false;
    };
    let mut last = st.last_hotkey.lock().unwrap();
    let now = Instant::now();
    if let Some(prev) = *last {
        if now.duration_since(prev) < Duration::from_millis(280) {
            return false;
        }
    }
    *last = Some(now);
    true
}

fn register_hotkeys(app: &AppHandle) -> Result<(), String> {
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();

    let Some(st) = app.try_state::<AppState>() else {
        return Ok(());
    };
    let cfg = st.config.lock().unwrap().clone();

    let main_keys: Vec<String> = if cfg.hotkey_mode == "dual" {
        vec![
            normalize_shortcut(&cfg.start_hotkey),
            normalize_shortcut(&cfg.stop_hotkey),
        ]
    } else {
        vec![normalize_shortcut(&cfg.toggle_hotkey)]
    };

    if cfg.hotkey_mode == "dual" {
        let sk = normalize_shortcut(&cfg.start_hotkey);
        let ek = normalize_shortcut(&cfg.stop_hotkey);
        if sk.eq_ignore_ascii_case(&ek) {
            gs.on_shortcut(sk.as_str(), |app, _, event| {
                if event.state() == ShortcutState::Pressed && allow_hotkey(app) {
                    toggle_recording_internal(app);
                }
            })
            .map_err(|e| format!("শর্টকাট কী ({sk}) সেট করা যায়নি: {e}"))?;
        } else {
            gs.on_shortcut(sk.as_str(), |app, _, event| {
                if event.state() == ShortcutState::Pressed && allow_hotkey(app) {
                    start_recording_internal(app);
                }
            })
            .map_err(|e| format!("শুরু শর্টকাট ({sk}) সেট করা যায়নি: {e}"))?;

            gs.on_shortcut(ek.as_str(), |app, _, event| {
                if event.state() == ShortcutState::Pressed && allow_hotkey(app) {
                    stop_recording_internal(app);
                }
            })
            .map_err(|e| format!("বন্ধ শর্টকাট ({ek}) সেট করা যায়নি: {e}"))?;
        }
    } else if cfg.hotkey_mode == "ptt" {
        let tk = normalize_shortcut(&cfg.toggle_hotkey);
        let vks = parse_shortcut_vks(&tk);
        gs.on_shortcut(tk.as_str(), move |app, _, event| {
            if event.state() == ShortcutState::Pressed {
                let is_idle = app
                    .try_state::<AppState>()
                    .map(|st| *st.engine_state.lock().unwrap() == "idle")
                    .unwrap_or(false);
                if is_idle && allow_hotkey(app) && start_recording_internal(app) {
                    let app_watch = app.clone();
                    let watch_vks = vks.clone();
                    std::thread::spawn(move || {
                        // Brief grace period before polling key release
                        std::thread::sleep(Duration::from_millis(120));
                        let mut released_ticks = 0u8;
                        loop {
                            let still_rec = app_watch
                                .try_state::<AppState>()
                                .map(|st| *st.engine_state.lock().unwrap() == "recording")
                                .unwrap_or(false);
                            if !still_rec {
                                break;
                            }
                            if is_shortcut_held(&watch_vks) {
                                released_ticks = 0;
                            } else {
                                released_ticks += 1;
                                if released_ticks >= 3 {
                                    stop_recording_internal(&app_watch);
                                    break;
                                }
                            }
                            std::thread::sleep(Duration::from_millis(25));
                        }
                    });
                }
            }
        })
        .map_err(|e| format!("পুশ-টু-টক কী ({tk}) সেট করা যায়নি: {e}"))?;
    } else {
        let tk = normalize_shortcut(&cfg.toggle_hotkey);
        gs.on_shortcut(tk.as_str(), |app, _, event| {
            if event.state() == ShortcutState::Pressed && allow_hotkey(app) {
                toggle_recording_internal(app);
            }
        })
        .map_err(|e| format!("শর্টকাট কী ({tk}) সেট করা যায়নি: {e}"))?;
    }

    // Optional dedicated Voice Rewrite shortcut for editing selected text via voice command
    if !cfg.rewrite_hotkey.trim().is_empty() {
        let rk = normalize_shortcut(&cfg.rewrite_hotkey);
        let collides = main_keys.iter().any(|k| k.eq_ignore_ascii_case(&rk));
        if !collides {
            let _ = gs.on_shortcut(rk.as_str(), |app, _, event| {
                if event.state() == ShortcutState::Pressed && allow_hotkey(app) {
                    toggle_rewrite_recording_internal(app);
                }
            });
        }
    }

    Ok(())
}

fn start_recording_internal(app: &AppHandle) -> bool {
    start_recording_with_rewrite(app, None)
}

fn toggle_rewrite_recording_internal(app: &AppHandle) -> String {
    let Some(st) = app.try_state::<AppState>() else {
        return "busy".to_string();
    };
    let cur = st.engine_state.lock().unwrap().clone();
    if cur == "recording" {
        stop_recording_internal(app);
        return "stopped".to_string();
    }
    if cur != "idle" {
        return "busy".to_string();
    }

    let (has_llm_key, sound_cues) = {
        let cfg = st.config.lock().unwrap();
        (
            !cfg.groq_api_key.trim().is_empty() || !cfg.gemini_api_key.trim().is_empty(),
            cfg.sound_cues,
        )
    };
    if !has_llm_key {
        play_cue("error", sound_cues);
        let _ = app.emit(
            "voice-error",
            "ভয়েস এডিট ব্যবহার করতে সেটিংস থেকে ফ্রি Groq অথবা Gemini API Key দিন।".to_string(),
        );
        return "no_key".to_string();
    }

    let app_clone = app.clone();
    std::thread::spawn(move || {
        match capture_selected_text() {
            Some(selected) => {
                start_recording_with_rewrite(&app_clone, Some(selected));
            }
            None => {
                play_cue("error", sound_cues);
                let _ = app_clone.emit(
                    "voice-error",
                    "কোনো টেক্সট সিলেক্ট করা নেই — আগে লেখা সিলেক্ট করে ভয়েস এডিট কী চাপুন।".to_string(),
                );
            }
        }
    });
    "capturing".to_string()
}

fn start_recording_with_rewrite(app: &AppHandle, rewrite_selected: Option<String>) -> bool {
    let Some(st) = app.try_state::<AppState>() else {
        return false;
    };
    {
        let eng = st.engine_state.lock().unwrap();
        if *eng != "idle" {
            return false;
        }
    }

    let cfg = st.config.lock().unwrap().clone();
    let app_tone = if cfg.app_aware_tone {
        get_foreground_app_info().tone
    } else {
        "neutral".to_string()
    };
    let is_rewrite = rewrite_selected.is_some();

    let mut effective_engine = cfg.engine.clone();
    let mut fell_back_from_ws = false;

    if !is_rewrite && cfg.engine == "webspeech" {
        if st.webspeech.is_helper_ready() {
            let ws_params = WebSpeechSessionParams {
                language: cfg.language.clone(),
                dictation_mode: cfg.dictation_mode.clone(),
                speed_mode: cfg.webspeech_speed_mode.clone(),
                tech_term_fix: cfg.tech_term_fix,
                groq_key: cfg.groq_api_key.clone(),
                gemini_key: cfg.gemini_api_key.clone(),
                custom_dictionary: cfg.custom_dictionary.clone(),
                app_tone: app_tone.clone(),
                translate_to_english: cfg.translate_to_english,
            };
            let app_state_ws = app.clone();
            let app_done_ws = app.clone();
            let _ = app.emit("rewrite-mode", false);
            let _ = app.emit("active-tone", app_tone.clone());
            if st
                .webspeech
                .start_session(
                    ws_params,
                    Arc::new(move |new_state| {
                        emit_state_and_sync(&app_state_ws, new_state);
                    }),
                    Arc::new(move |payload: TranscriptionPayload| {
                        handle_transcription(&app_done_ws, payload);
                    }),
                )
                .is_ok()
            {
                play_cue("start", cfg.sound_cues);
                return true;
            }
        }

        if cfg.auto_fallback {
            let fb = build_engine_chain(
                "webspeech",
                &cfg.groq_api_key,
                &cfg.gemini_api_key,
                true,
            );
            effective_engine = fb.first().copied().unwrap_or("google").to_string();
            fell_back_from_ws = true;
            let _ = app.emit(
                "voice-info",
                format!(
                    "Chrome হেল্পার বন্ধ — স্বয়ংক্রিয়ভাবে {} ব্যবহার হচ্ছে",
                    engine_display_name(&effective_engine)
                ),
            );
        } else {
            play_cue("error", cfg.sound_cues);
            let _ = app.emit(
                "voice-error",
                "Chrome হেল্পার ট্যাব খোলা নেই — ‘Chrome খুলুন’ বাটনে ক্লিক করুন।".to_string(),
            );
            return false;
        }
    }

    play_cue("start", cfg.sound_cues);

    let stop_flag = Arc::new(AtomicBool::new(false));
    let cancel_flag = Arc::new(AtomicBool::new(false));
    *st.session_handle.lock().unwrap() = Some(VoiceSessionHandle {
        stop_flag: stop_flag.clone(),
        cancel_flag: cancel_flag.clone(),
    });

    let _ = app.emit("rewrite-mode", is_rewrite);
    let _ = app.emit("active-tone", app_tone.clone());
    emit_state_and_sync(app, "recording");

    let params = SessionParams {
        language: cfg.language,
        engine: effective_engine,
        groq_key: cfg.groq_api_key,
        gemini_key: cfg.gemini_api_key,
        dictation_mode: if is_rewrite {
            "single".to_string()
        } else {
            cfg.dictation_mode
        },
        continuous_pause_sec: cfg.continuous_pause_sec,
        auto_stop_silence_sec: cfg.auto_stop_silence_sec,
        smart_cleanup: cfg.smart_cleanup,
        auto_fallback: cfg.auto_fallback,
        app_tone,
        translate_to_english: if is_rewrite {
            false
        } else {
            cfg.translate_to_english
        },
        rewrite_selected_text: rewrite_selected,
        custom_dictionary: cfg.custom_dictionary,
        input_device_name: cfg.input_device_name,
    };

    let app_state_cb = app.clone();
    let app_done_cb = app.clone();
    let app_audio_cb = app.clone();

    run_recording_session(
        app.clone(),
        params,
        VoiceSessionHandle {
            stop_flag,
            cancel_flag,
        },
        move |new_state| {
            emit_state_and_sync(&app_state_cb, new_state);
            if new_state == "idle" {
                let _ = app_state_cb.emit("rewrite-mode", false);
                if let Some(state) = app_state_cb.try_state::<AppState>() {
                    *state.session_handle.lock().unwrap() = None;
                }
            }
        },
        move |mut payload: TranscriptionPayload| {
            if fell_back_from_ws && payload.fallback_from.is_none() {
                payload.fallback_from = Some("webspeech".to_string());
            }
            handle_transcription(&app_done_cb, payload);
        },
        move |samples: Vec<i16>| {
            // Cap retained audio to 5 minutes at 16kHz (~9.6 MB max)
            const MAX_RETRY_SAMPLES: usize = 16_000 * 300;
            let trimmed = if samples.len() > MAX_RETRY_SAMPLES {
                samples[samples.len() - MAX_RETRY_SAMPLES..].to_vec()
            } else {
                samples
            };
            if let Some(state) = app_audio_cb.try_state::<AppState>() {
                *state.last_audio.lock().unwrap() = Some(trimmed);
                let _ = app_audio_cb.emit("last-audio-ready", true);
            }
        },
    );

    true
}

fn stop_recording_internal(app: &AppHandle) -> bool {
    let Some(st) = app.try_state::<AppState>() else {
        return false;
    };
    let is_rec = *st.engine_state.lock().unwrap() == "recording";
    if !is_rec {
        return false;
    }
    let sound = st.config.lock().unwrap().sound_cues;
    if st.webspeech.is_session_active() {
        let app_done = app.clone();
        play_cue("stop", sound);
        st.webspeech.stop_session(Arc::new(move |payload| {
            handle_transcription(&app_done, payload);
        }));
        return true;
    }
    if let Some(h) = st.session_handle.lock().unwrap().as_ref() {
        h.cancel_flag.store(false, Ordering::Relaxed);
        h.stop_flag.store(true, Ordering::Relaxed);
        play_cue("stop", sound);
        return true;
    }
    false
}

fn cancel_recording_internal(app: &AppHandle) -> bool {
    let Some(st) = app.try_state::<AppState>() else {
        return false;
    };
    let is_rec = *st.engine_state.lock().unwrap() == "recording";
    if !is_rec {
        return false;
    }
    let sound = st.config.lock().unwrap().sound_cues;
    if st.webspeech.is_session_active() {
        play_cue("stop", sound);
        st.webspeech.cancel_session();
        let _ = app.emit("voice-info", "রেকর্ডিং বাতিল করা হয়েছে।".to_string());
        return true;
    }
    if let Some(h) = st.session_handle.lock().unwrap().as_ref() {
        h.cancel_flag.store(true, Ordering::Relaxed);
        h.stop_flag.store(true, Ordering::Relaxed);
        play_cue("stop", sound);
        let _ = app.emit("voice-info", "রেকর্ডিং বাতিল করা হয়েছে।".to_string());
        return true;
    }
    false
}

fn toggle_recording_internal(app: &AppHandle) -> String {
    let Some(st) = app.try_state::<AppState>() else {
        return "busy".to_string();
    };
    let cur = st.engine_state.lock().unwrap().clone();
    if cur == "idle" {
        start_recording_internal(app);
        "started".to_string()
    } else if cur == "recording" {
        stop_recording_internal(app);
        "stopped".to_string()
    } else {
        "busy".to_string()
    }
}

fn handle_transcription(app: &AppHandle, payload: TranscriptionPayload) {
    let Some(st) = app.try_state::<AppState>() else {
        return;
    };

    let (
        smart_cleanup,
        smart_punctuation,
        tech_term_fix,
        custom_dictionary,
        voice_macros,
        typing_mode,
        append_space,
        paste_delay_ms,
        sound_cues,
    ) = {
        let cfg = st.config.lock().unwrap();
        (
            cfg.smart_cleanup,
            cfg.smart_punctuation,
            cfg.tech_term_fix,
            cfg.custom_dictionary.clone(),
            cfg.voice_macros.clone(),
            cfg.typing_mode.clone(),
            cfg.append_space,
            cfg.paste_delay_ms,
            cfg.sound_cues,
        )
    };

    let mut formatted = if payload.llm_cleaned {
        // Skip local dedup/punctuation regex when an LLM already polished the output
        normalize_whitespace_only(&payload.text)
    } else {
        let cleaned = clean_spoken_text_local(&payload.text, smart_cleanup);
        let after_punct = apply_smart_punctuation(&cleaned, &payload.language, smart_punctuation);
        normalize_tech_terms(&after_punct, tech_term_fix)
    };
    formatted = apply_custom_replacements(&formatted, &custom_dictionary);
    let mut macro_expanded = false;
    if !payload.is_rewrite {
        let (after_macro, hit) = expand_voice_macros(&formatted, &voice_macros);
        formatted = after_macro;
        macro_expanded = hit;
        if !macro_expanded {
            formatted = postprocess_for_app_tone(&formatted, &payload.app_tone);
        }
    }
    if formatted.is_empty() {
        return;
    }

    let now_str = Local::now().format("%I:%M %p").to_string();
    {
        let mut cfg = st.config.lock().unwrap();
        cfg.add_history(formatted.clone(), now_str, payload.language.clone());
    }
    let cfg_snapshot = st.config.lock().unwrap().clone();
    let _ = app.emit("config-updated", cfg_snapshot);

    // Check if our own main window holds keyboard focus
    let main_focused = app
        .get_webview_window("main")
        .and_then(|w| w.hwnd().ok())
        .map(|h| is_foreground_window(h.0 as isize))
        .unwrap_or(false);

    let effective_append_space = if payload.is_rewrite || macro_expanded {
        false
    } else {
        append_space
    };

    if main_focused {
        let _ = copy_to_clipboard(&formatted);
        if !payload.is_chunk {
            play_cue("success", sound_cues);
        }
        let _ = app.emit(
            "transcription-done",
            TypedNotification {
                text: formatted,
                is_chunk: payload.is_chunk,
                pasted: false,
                engine_used: payload.engine_used,
                fallback_from: payload.fallback_from,
                is_rewrite: payload.is_rewrite,
                translated: payload.translated,
                macro_expanded,
                app_tone: payload.app_tone,
            },
        );
    } else {
        match type_text_system_wide(&formatted, &typing_mode, effective_append_space, paste_delay_ms) {
            Ok(()) => {
                if !payload.is_chunk {
                    play_cue("success", sound_cues);
                }
                let _ = app.emit(
                    "transcription-done",
                    TypedNotification {
                        text: formatted,
                        is_chunk: payload.is_chunk,
                        pasted: true,
                        engine_used: payload.engine_used,
                        fallback_from: payload.fallback_from,
                        is_rewrite: payload.is_rewrite,
                        translated: payload.translated,
                        macro_expanded,
                        app_tone: payload.app_tone,
                    },
                );
            }
            Err(err) => {
                play_cue("error", sound_cues);
                let _ = app.emit("voice-error", format!("টাইপ করতে সমস্যা: {err}"));
            }
        }
    }
}

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

fn broadcast_config(app: &AppHandle) {
    if let Some(st) = app.try_state::<AppState>() {
        let cfg = st.config.lock().unwrap().clone();
        let _ = app.emit("config-updated", cfg);
    }
    sync_tray_checks(app);
    sync_hud_visibility(app);
}

// ------------------------------------------------------------------ Tauri Commands
#[tauri::command]
fn get_bootstrap_state(state: State<AppState>) -> BootstrapPayload {
    BootstrapPayload {
        config: state.config.lock().unwrap().clone(),
        engine_state: state.engine_state.lock().unwrap().clone(),
        devices: list_input_devices(),
        version: APP_VERSION.to_string(),
        has_last_audio: state.last_audio.lock().unwrap().is_some(),
        webspeech_status: state.webspeech.status(),
        meta: AppMeta {
            developer_name: DEVELOPER_NAME.to_string(),
            developer_telegram_url: DEVELOPER_TELEGRAM_URL.to_string(),
            github_url: GITHUB_REPO_URL.to_string(),
        },
    }
}

#[tauri::command]
fn retry_last_audio(
    app: AppHandle,
    state: State<AppState>,
    engine: Option<String>,
) -> Result<String, String> {
    {
        let eng = state.engine_state.lock().unwrap();
        if *eng != "idle" {
            return Err("এখন রেকর্ডিং বা প্রসেসিং চলছে — শেষ হওয়ার পর চেষ্টা করুন।".to_string());
        }
    }

    let samples = state
        .last_audio
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "পুনরায় রূপান্তরের জন্য কোনো সংরক্ষিত অডিও নেই।".to_string())?;

    let cfg = state.config.lock().unwrap().clone();
    let target_engine = engine
        .as_deref()
        .filter(|e| matches!(*e, "google" | "groq" | "gemini"))
        .unwrap_or(cfg.engine.as_str())
        .to_string();

    if target_engine == "groq" && cfg.groq_api_key.trim().is_empty() {
        return Err("Groq API Key সেট করা নেই — সেটিংস থেকে ফ্রি Key দিন।".to_string());
    }
    if target_engine == "gemini" && cfg.gemini_api_key.trim().is_empty() {
        return Err("Gemini API Key সেট করা নেই — সেটিংস থেকে ফ্রি Key দিন।".to_string());
    }

    let app_tone = if cfg.app_aware_tone {
        get_foreground_app_info().tone
    } else {
        "neutral".to_string()
    };
    let label = engine_display_name(&target_engine).to_string();
    let params = SessionParams {
        language: cfg.language,
        engine: target_engine,
        groq_key: cfg.groq_api_key,
        gemini_key: cfg.gemini_api_key,
        dictation_mode: "single".to_string(),
        continuous_pause_sec: cfg.continuous_pause_sec,
        auto_stop_silence_sec: 0.0,
        smart_cleanup: cfg.smart_cleanup,
        auto_fallback: cfg.auto_fallback && engine.is_none(),
        app_tone,
        translate_to_english: cfg.translate_to_english,
        rewrite_selected_text: None,
        custom_dictionary: cfg.custom_dictionary,
        input_device_name: cfg.input_device_name,
    };

    let app_state_cb = app.clone();
    let app_done_cb = app.clone();
    run_retry_transcription(
        app,
        samples,
        params,
        move |new_state| {
            emit_state_and_sync(&app_state_cb, new_state);
        },
        move |payload| {
            handle_transcription(&app_done_cb, payload);
        },
    );

    Ok(format!("{label} দিয়ে শেষ অডিও পুনরায় রূপান্তর হচ্ছে..."))
}

#[tauri::command]
fn list_devices() -> Vec<InputDeviceOption> {
    list_input_devices()
}

#[tauri::command]
fn toggle_recording(app: AppHandle) -> String {
    toggle_recording_internal(&app)
}

#[tauri::command]
fn cancel_recording(app: AppHandle) -> bool {
    cancel_recording_internal(&app)
}

#[tauri::command]
fn set_language(app: AppHandle, state: State<AppState>, language: String) {
    {
        let mut cfg = state.config.lock().unwrap();
        cfg.language = language;
        cfg.save();
    }
    broadcast_config(&app);
}

#[tauri::command]
fn set_engine(app: AppHandle, state: State<AppState>, engine: String) -> bool {
    {
        let cfg = state.config.lock().unwrap();
        if engine == "groq" && cfg.groq_api_key.trim().is_empty() {
            return false;
        }
        if engine == "gemini" && cfg.gemini_api_key.trim().is_empty() {
            return false;
        }
    }
    {
        let mut cfg = state.config.lock().unwrap();
        cfg.engine = engine;
        cfg.save();
    }
    broadcast_config(&app);
    true
}

#[tauri::command]
fn set_dictation_mode(app: AppHandle, state: State<AppState>, mode: String) -> Result<(), String> {
    if *state.engine_state.lock().unwrap() != "idle" {
        return Err("রেকর্ডিং বন্ধ করে মোড পরিবর্তন করুন।".to_string());
    }
    {
        let mut cfg = state.config.lock().unwrap();
        cfg.dictation_mode = if mode == "continuous" {
            "continuous".to_string()
        } else {
            "single".to_string()
        };
        cfg.save();
    }
    broadcast_config(&app);
    Ok(())
}

#[tauri::command]
fn toggle_theme(app: AppHandle, state: State<AppState>) {
    {
        let mut cfg = state.config.lock().unwrap();
        cfg.theme = if cfg.theme == "dark" {
            "light".to_string()
        } else {
            "dark".to_string()
        };
        cfg.save();
    }
    broadcast_config(&app);
}

#[tauri::command]
fn toggle_hud_quick(app: AppHandle, state: State<AppState>) {
    {
        let mut cfg = state.config.lock().unwrap();
        cfg.hud_mode = if cfg.hud_mode == "hidden" {
            "always".to_string()
        } else {
            "hidden".to_string()
        };
        cfg.save();
    }
    broadcast_config(&app);
}

#[tauri::command]
fn set_quick_flag(app: AppHandle, state: State<AppState>, key: String, value: bool) {
    {
        let mut cfg = state.config.lock().unwrap();
        match key.as_str() {
            "smart_cleanup" => cfg.smart_cleanup = value,
            "smart_punctuation" => cfg.smart_punctuation = value,
            "tech_term_fix" => cfg.tech_term_fix = value,
            "sound_cues" => cfg.sound_cues = value,
            "translate_to_english" => cfg.translate_to_english = value,
            "app_aware_tone" => cfg.app_aware_tone = value,
            _ => {}
        }
        cfg.save();
    }
    broadcast_config(&app);
}

#[tauri::command]
fn set_webspeech_speed_mode(app: AppHandle, state: State<AppState>, mode: String) {
    {
        let mut cfg = state.config.lock().unwrap();
        cfg.webspeech_speed_mode = if mode == "smart" {
            "smart".to_string()
        } else {
            "fast".to_string()
        };
        cfg.save();
    }
    broadcast_config(&app);
}

#[tauri::command]
fn open_webspeech_helper(state: State<AppState>) -> Result<String, String> {
    open_helper_in_chrome(&state.webspeech.helper_url())
}

#[tauri::command]
fn get_webspeech_status(state: State<AppState>) -> WebSpeechStatus {
    state.webspeech.status()
}

#[tauri::command]
fn save_settings(
    app: AppHandle,
    state: State<AppState>,
    mut new_config: AppConfig,
) -> Result<(), String> {
    let prev_startup;
    let preserved_history;
    {
        let old = state.config.lock().unwrap();
        prev_startup = old.start_with_windows;
        preserved_history = old.history.clone();
        if new_config.hud_x.is_none() {
            new_config.hud_x = old.hud_x;
            new_config.hud_y = old.hud_y;
        }
    }

    new_config.history = preserved_history;
    if new_config.start_with_windows != prev_startup {
        set_windows_startup(new_config.start_with_windows);
    }
    new_config.save();
    *state.config.lock().unwrap() = new_config;

    broadcast_config(&app);
    register_hotkeys(&app)?;
    Ok(())
}

#[tauri::command]
fn pause_hotkeys(app: AppHandle) {
    let _ = app.global_shortcut().unregister_all();
}

#[tauri::command]
fn resume_hotkeys(app: AppHandle) -> Result<(), String> {
    register_hotkeys(&app)
}

#[tauri::command]
async fn test_api_key(engine: String, api_key: String) -> Result<String, String> {
    test_engine_api_key(&engine, &api_key).await
}

#[tauri::command]
fn copy_text(text: String) -> Result<(), String> {
    copy_to_clipboard(&text)
}

#[tauri::command]
fn delete_history_item(app: AppHandle, state: State<AppState>, index: usize) {
    {
        let mut cfg = state.config.lock().unwrap();
        if index < cfg.history.len() {
            cfg.history.remove(index);
            cfg.save();
        }
    }
    broadcast_config(&app);
}

#[tauri::command]
fn clear_history(app: AppHandle, state: State<AppState>) {
    {
        let mut cfg = state.config.lock().unwrap();
        cfg.history.clear();
        cfg.save();
    }
    broadcast_config(&app);
}

#[tauri::command]
fn reset_hud_position(app: AppHandle, state: State<AppState>) {
    {
        let mut cfg = state.config.lock().unwrap();
        cfg.hud_x = None;
        cfg.hud_y = None;
        cfg.save();
    }
    place_hud_default(&app);
}

#[tauri::command]
fn save_hud_position(app: AppHandle, state: State<AppState>) {
    if let Some(hud) = app.get_webview_window("hud") {
        if let Ok(pos) = hud.outer_position() {
            let mut cfg = state.config.lock().unwrap();
            cfg.hud_x = Some(pos.x);
            cfg.hud_y = Some(pos.y);
            cfg.save();
        }
    }
}

#[tauri::command]
fn resize_hud(app: AppHandle, width: u32, height: u32) {
    let Some(hud) = app.get_webview_window("hud") else {
        return;
    };
    let scale = hud.scale_factor().unwrap_or(1.0);
    let target_w = (width as f64 * scale).round() as u32;
    let target_h = (height as f64 * scale).round() as u32;
    if let (Ok(old_pos), Ok(old_size)) = (hud.outer_position(), hud.outer_size()) {
        // Anchor horizontal center AND bottom edge so a preview bubble grows upward without shifting the pill
        let old_cx = old_pos.x + (old_size.width as i32 / 2);
        let old_bottom = old_pos.y + old_size.height as i32;
        let new_x = old_cx - (target_w as i32 / 2);
        let new_y = (old_bottom - target_h as i32).max(0);
        let _ = hud.set_size(Size::Physical(PhysicalSize::new(target_w, target_h)));
        let _ = hud.set_position(Position::Physical(PhysicalPosition::new(new_x, new_y)));
    } else {
        let _ = hud.set_size(Size::Physical(PhysicalSize::new(target_w, target_h)));
    }
    if let Ok(hwnd) = hud.hwnd() {
        apply_no_activate(hwnd.0 as isize);
    }
}

#[tauri::command]
fn show_main_window(app: AppHandle) {
    show_main(&app);
}

#[tauri::command]
fn minimize_main_window(app: AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.minimize();
    }
}

fn is_allowed_external_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.starts_with("https://console.groq.com/")
        || trimmed.starts_with("https://aistudio.google.com/")
    {
        return true;
    }
    if trimmed == DEVELOPER_TELEGRAM_URL {
        return true;
    }
    trimmed == GITHUB_REPO_URL || trimmed.starts_with(&format!("{GITHUB_REPO_URL}/"))
}

#[tauri::command]
fn open_external_url(url: String) -> Result<(), String> {
    if !is_allowed_external_url(&url) {
        return Err("অননুমোদিত URL".to_string());
    }
    std::process::Command::new("cmd")
        .args(["/C", "start", "", url.trim()])
        .spawn()
        .map_err(|e| format!("ব্রাউজার খোলা যায়নি: {e}"))?;
    Ok(())
}

#[tauri::command]
async fn check_for_updates() -> Result<UpdateInfo, String> {
    check_github_updates().await
}

#[tauri::command]
async fn install_app_update(
    app: AppHandle,
    state: State<'_, AppState>,
    asset_url: String,
    expected_size: Option<u64>,
) -> Result<String, String> {
    if state.restarting.load(Ordering::SeqCst) {
        return Err("ইতিমধ্যেই একটি আপডেট বা রিস্টার্ট প্রক্রিয়া চলছে।".to_string());
    }
    let current_exe =
        std::env::current_exe().map_err(|e| format!("এক্সিকিউটেবল পাথ পাওয়া যায়নি: {e}"))?;
    let pid = std::process::id();

    let msg = download_and_prepare_update(&asset_url, expected_size, current_exe, pid).await?;

    // Cancel any active recording cleanly before exiting so the updater script can swap the binary
    if let Some(h) = state.session_handle.lock().unwrap().as_ref() {
        h.cancel_flag.store(true, Ordering::Relaxed);
        h.stop_flag.store(true, Ordering::Relaxed);
    }
    state.restarting.store(true, Ordering::SeqCst);
    state.force_quit.store(true, Ordering::Relaxed);
    let _ = app.global_shortcut().unregister_all();

    let app_exit = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(140));
        app_exit.exit(0);
    });

    Ok(msg)
}

fn restart_service_internal(app: &AppHandle) -> Result<(), String> {
    let Some(st) = app.try_state::<AppState>() else {
        return Err("অ্যাপ স্টেট পাওয়া যায়নি।".to_string());
    };
    if st.restarting.swap(true, Ordering::SeqCst) {
        return Ok(());
    }

    // Cancel any active recording stream cleanly before shutdown
    if let Some(h) = st.session_handle.lock().unwrap().as_ref() {
        h.cancel_flag.store(true, Ordering::Relaxed);
        h.stop_flag.store(true, Ordering::Relaxed);
    }

    let _ = app.emit("voice-info", "সার্ভিস রিস্টার্ট হচ্ছে...".to_string());
    let _ = app.global_shortcut().unregister_all();

    let exe_path = std::env::current_exe().map_err(|e| {
        st.restarting.store(false, Ordering::SeqCst);
        format!("এক্সিকিউটেবল পাথ পাওয়া যায়নি: {e}")
    })?;

    let pid_arg = std::process::id().to_string();
    if let Err(e) = std::process::Command::new(&exe_path)
        .args(["--wait-pid", &pid_arg])
        .spawn()
    {
        st.restarting.store(false, Ordering::SeqCst);
        return Err(format!("সার্ভিস পুনরায় চালু করা যায়নি: {e}"));
    }

    st.force_quit.store(true, Ordering::Relaxed);
    let app_exit = app.clone();
    std::thread::spawn(move || {
        // Brief pause lets IPC command reply reach UI before process exits
        std::thread::sleep(Duration::from_millis(80));
        app_exit.exit(0);
    });

    Ok(())
}

#[tauri::command]
fn restart_service(app: AppHandle) -> Result<(), String> {
    restart_service_internal(&app)
}

#[tauri::command]
fn close_or_hide_main_window(app: AppHandle, state: State<AppState>) {
    let to_tray = state.config.lock().unwrap().minimize_to_tray;
    if to_tray {
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.hide();
        }
    } else {
        state.force_quit.store(true, Ordering::Relaxed);
        let _ = app.global_shortcut().unregister_all();
        app.exit(0);
    }
}

fn setup_tray(app: &AppHandle, cfg: &AppConfig) -> tauri::Result<()> {
    let toggle_rec = MenuItem::with_id(app, "toggle_rec", "রেকর্ডিং শুরু করুন", true, None::<&str>)?;
    let show_item = MenuItem::with_id(app, "show_main", "মূল উইন্ডো দেখান", true, None::<&str>)?;
    let hud_chk = CheckMenuItem::with_id(
        app,
        "toggle_hud",
        "ভাসমান মিনি বার দেখাও",
        true,
        cfg.hud_mode != "hidden",
        None::<&str>,
    )?;
    let live_chk = CheckMenuItem::with_id(
        app,
        "toggle_live",
        "লাইভ কনটিনিউয়াস মোড",
        true,
        cfg.dictation_mode == "continuous",
        None::<&str>,
    )?;
    let translate_chk = CheckMenuItem::with_id(
        app,
        "toggle_translate",
        "বাংলা → English অনুবাদ মোড",
        true,
        cfg.translate_to_english,
        None::<&str>,
    )?;
    let ws_smart_chk = CheckMenuItem::with_id(
        app,
        "toggle_ws_smart",
        "স্মার্ট অটো-ফিক্স (~0.5s)",
        true,
        cfg.webspeech_speed_mode == "smart",
        None::<&str>,
    )?;
    let open_ws_helper = MenuItem::with_id(
        app,
        "open_ws_helper",
        "Chrome হেল্পার ট্যাব খুলুন",
        true,
        None::<&str>,
    )?;

    let eng_webspeech = CheckMenuItem::with_id(
        app,
        "eng_webspeech",
        "Live WebSpeech (Chrome ~0.1s)",
        true,
        cfg.engine == "webspeech",
        None::<&str>,
    )?;
    let eng_google = CheckMenuItem::with_id(
        app,
        "eng_google",
        "Google Free (ডিফল্ট)",
        true,
        cfg.engine == "google",
        None::<&str>,
    )?;
    let eng_groq = CheckMenuItem::with_id(
        app,
        "eng_groq",
        "Groq Whisper Large-v3 (ফ্রি Key)",
        true,
        cfg.engine == "groq",
        None::<&str>,
    )?;
    let eng_gemini = CheckMenuItem::with_id(
        app,
        "eng_gemini",
        "Google Gemini AI (ফ্রি Key)",
        true,
        cfg.engine == "gemini",
        None::<&str>,
    )?;
    let eng_sub = Submenu::with_items(
        app,
        "ভয়েস ইঞ্জিন (ফ্রি)",
        true,
        &[&eng_webspeech, &eng_google, &eng_groq, &eng_gemini],
    )?;

    let lang_bn_bd = CheckMenuItem::with_id(
        app,
        "lang_bn_bd",
        "বাংলা (বাংলাদেশ)",
        true,
        cfg.language == "bn-BD",
        None::<&str>,
    )?;
    let lang_bn_en = CheckMenuItem::with_id(
        app,
        "lang_bn_en",
        "বাংলা + English (Auto)",
        true,
        cfg.language == "bn-en",
        None::<&str>,
    )?;
    let lang_bn_in = CheckMenuItem::with_id(
        app,
        "lang_bn_in",
        "বাংলা (ভারত)",
        true,
        cfg.language == "bn-IN",
        None::<&str>,
    )?;
    let lang_en_us = CheckMenuItem::with_id(
        app,
        "lang_en_us",
        "English (US)",
        true,
        cfg.language == "en-US",
        None::<&str>,
    )?;
    let lang_sub = Submenu::with_items(
        app,
        "ভাষা নির্বাচন",
        true,
        &[&lang_bn_bd, &lang_bn_en, &lang_bn_in, &lang_en_us],
    )?;

    let about_item = MenuItem::with_id(app, "about_app", "সম্পর্কে ও আপডেট", true, None::<&str>)?;
    let restart_item = MenuItem::with_id(app, "restart_service", "সার্ভিস রিস্টার্ট", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "সম্পূর্ণ বন্ধ করুন", true, None::<&str>)?;

    let sep1 = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;

    let menu = Menu::with_items(
        app,
        &[
            &toggle_rec,
            &sep1,
            &show_item,
            &hud_chk,
            &live_chk,
            &ws_smart_chk,
            &translate_chk,
            &open_ws_helper,
            &eng_sub,
            &lang_sub,
            &sep2,
            &about_item,
            &restart_item,
            &quit_item,
        ],
    )?;

    if let Some(st) = app.try_state::<AppState>() {
        *st.tray_handles.lock().unwrap() = Some(TrayHandles {
            toggle_rec: toggle_rec.clone(),
            hud_chk: hud_chk.clone(),
            live_chk: live_chk.clone(),
            translate_chk: translate_chk.clone(),
            ws_smart_chk: ws_smart_chk.clone(),
            eng_webspeech: eng_webspeech.clone(),
            eng_google: eng_google.clone(),
            eng_groq: eng_groq.clone(),
            eng_gemini: eng_gemini.clone(),
            lang_bn_bd: lang_bn_bd.clone(),
            lang_bn_en: lang_bn_en.clone(),
            lang_bn_in: lang_bn_in.clone(),
            lang_en_us: lang_en_us.clone(),
        });
    }

    let icon = app
        .default_window_icon()
        .cloned()
        .expect("Default icon missing");

    TrayIconBuilder::with_id("main-tray")
        .icon(icon)
        .tooltip(format!("{APP_NAME} — প্রস্তুত"))
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let app = tray.app_handle();
                if let Some(w) = app.get_webview_window("main") {
                    if w.is_visible().unwrap_or(false) && !w.is_minimized().unwrap_or(false) {
                        let _ = w.hide();
                    } else {
                        show_main(app);
                    }
                }
            }
        })
        .on_menu_event(|app, event| {
            let id = event.id().as_ref();
            match id {
                "toggle_rec" => {
                    toggle_recording_internal(app);
                }
                "show_main" => {
                    show_main(app);
                }
                "toggle_hud" => {
                    if let Some(st) = app.try_state::<AppState>() {
                        let mut cfg = st.config.lock().unwrap();
                        cfg.hud_mode = if cfg.hud_mode == "hidden" {
                            "always".to_string()
                        } else {
                            "hidden".to_string()
                        };
                        cfg.save();
                    }
                    broadcast_config(app);
                }
                "toggle_live" => {
                    if let Some(st) = app.try_state::<AppState>() {
                        if *st.engine_state.lock().unwrap() == "idle" {
                            let mut cfg = st.config.lock().unwrap();
                            cfg.dictation_mode = if cfg.dictation_mode == "continuous" {
                                "single".to_string()
                            } else {
                                "continuous".to_string()
                            };
                            cfg.save();
                        }
                    }
                    broadcast_config(app);
                }
                "toggle_translate" => {
                    if let Some(st) = app.try_state::<AppState>() {
                        let mut cfg = st.config.lock().unwrap();
                        cfg.translate_to_english = !cfg.translate_to_english;
                        cfg.save();
                    }
                    broadcast_config(app);
                }
                "toggle_ws_smart" => {
                    if let Some(st) = app.try_state::<AppState>() {
                        let mut cfg = st.config.lock().unwrap();
                        cfg.webspeech_speed_mode = if cfg.webspeech_speed_mode == "smart" {
                            "fast".to_string()
                        } else {
                            "smart".to_string()
                        };
                        cfg.save();
                    }
                    broadcast_config(app);
                }
                "open_ws_helper" => {
                    if let Some(st) = app.try_state::<AppState>() {
                        let url = st.webspeech.helper_url();
                        match open_helper_in_chrome(&url) {
                            Ok(msg) => {
                                let _ = app.emit("voice-info", msg);
                            }
                            Err(err) => {
                                let _ = app.emit("voice-error", err);
                            }
                        }
                    }
                }
                "eng_webspeech" | "eng_google" | "eng_groq" | "eng_gemini" => {
                    let target = id.trim_start_matches("eng_");
                    let needs_key = if let Some(st) = app.try_state::<AppState>() {
                        let cfg = st.config.lock().unwrap();
                        (target == "groq" && cfg.groq_api_key.trim().is_empty())
                            || (target == "gemini" && cfg.gemini_api_key.trim().is_empty())
                    } else {
                        false
                    };
                    if needs_key {
                        show_main(app);
                        let _ = app.emit("open-settings-engine", target.to_string());
                    } else if let Some(st) = app.try_state::<AppState>() {
                        let mut cfg = st.config.lock().unwrap();
                        cfg.engine = target.to_string();
                        cfg.save();
                    }
                    broadcast_config(app);
                }
                "lang_bn_bd" | "lang_bn_en" | "lang_bn_in" | "lang_en_us" => {
                    let code = match id {
                        "lang_bn_en" => "bn-en",
                        "lang_bn_in" => "bn-IN",
                        "lang_en_us" => "en-US",
                        _ => "bn-BD",
                    };
                    if let Some(st) = app.try_state::<AppState>() {
                        let mut cfg = st.config.lock().unwrap();
                        cfg.language = code.to_string();
                        cfg.save();
                    }
                    broadcast_config(app);
                }
                "about_app" => {
                    show_main(app);
                    let _ = app.emit("open-about-modal", true);
                }
                "restart_service" => {
                    if let Err(err) = restart_service_internal(app) {
                        let _ = app.emit("voice-error", err);
                    }
                }
                "quit" => {
                    if let Some(st) = app.try_state::<AppState>() {
                        st.force_quit.store(true, Ordering::Relaxed);
                    }
                    let _ = app.global_shortcut().unregister_all();
                    app.exit(0);
                }
                _ => {}
            }
        })
        .build(app)?;

    Ok(())
}

fn parse_wait_pid(args: &[String]) -> Option<u32> {
    args.windows(2).find_map(|pair| {
        if pair[0] == "--wait-pid" {
            pair[1].parse::<u32>().ok()
        } else {
            None
        }
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(old_pid) = parse_wait_pid(&args) {
        wait_for_pid_exit(old_pid, 5000);
        std::thread::sleep(Duration::from_millis(80));
    }

    let initial_cfg = AppConfig::load();
    let webspeech = WebSpeechBridge::new(initial_cfg.webspeech_port);
    let start_minimized = args.iter().any(|a| a == "--minimized");

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main(app);
        }))
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .manage(AppState {
            config: Mutex::new(initial_cfg.clone()),
            engine_state: Mutex::new("idle".to_string()),
            session_handle: Mutex::new(None),
            webspeech: webspeech.clone(),
            last_audio: Mutex::new(None),
            force_quit: AtomicBool::new(false),
            restarting: AtomicBool::new(false),
            last_hotkey: Mutex::new(None),
            tray_handles: Mutex::new(None),
        })
        .setup(move |app| {
            let handle = app.handle();
            webspeech.start_server(handle.clone());
            setup_tray(handle, &initial_cfg)?;

            if let Some(hud) = app.get_webview_window("hud") {
                if let Ok(hwnd) = hud.hwnd() {
                    apply_no_activate(hwnd.0 as isize);
                }
                if let (Some(x), Some(y)) = (initial_cfg.hud_x, initial_cfg.hud_y) {
                    let _ = hud.set_position(Position::Physical(PhysicalPosition::new(x, y)));
                } else {
                    place_hud_default(handle);
                }
                sync_hud_visibility(handle);
            }

            if !start_minimized {
                show_main(handle);
            }

            if let Err(err) = register_hotkeys(handle) {
                let _ = handle.emit("voice-error", err);
            }

            // Quiet non-blocking background update check shortly after startup
            let bg_handle = handle.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(4));
                let rt = audio_engine::shared_runtime();
                if let Ok(info) = rt.block_on(check_github_updates()) {
                    if info.has_update {
                        let _ = bg_handle.emit("update-available", info);
                    }
                }
            });

            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "main" {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    let app = window.app_handle();
                    if let Some(st) = app.try_state::<AppState>() {
                        let force = st.force_quit.load(Ordering::Relaxed);
                        let to_tray = st.config.lock().unwrap().minimize_to_tray;
                        if !force && to_tray {
                            api.prevent_close();
                            let _ = window.hide();
                        }
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_bootstrap_state,
            retry_last_audio,
            list_devices,
            toggle_recording,
            cancel_recording,
            set_language,
            set_engine,
            set_dictation_mode,
            toggle_theme,
            toggle_hud_quick,
            set_quick_flag,
            set_webspeech_speed_mode,
            open_webspeech_helper,
            get_webspeech_status,
            save_settings,
            pause_hotkeys,
            resume_hotkeys,
            test_api_key,
            copy_text,
            delete_history_item,
            clear_history,
            reset_hud_position,
            save_hud_position,
            resize_hud,
            show_main_window,
            minimize_main_window,
            open_external_url,
            check_for_updates,
            install_app_update,
            restart_service,
            close_or_hide_main_window,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Bangla Voice Type");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_wait_pid() {
        let args = vec![
            "BanglaVoiceType-Rust.exe".to_string(),
            "--wait-pid".to_string(),
            "12345".to_string(),
        ];
        assert_eq!(parse_wait_pid(&args), Some(12345));
        assert_eq!(parse_wait_pid(&["app.exe".to_string()]), None);
        assert_eq!(
            parse_wait_pid(&["app.exe".to_string(), "--wait-pid".to_string(), "bad".to_string()]),
            None
        );
    }

    #[test]
    fn test_normalize_shortcut() {
        assert_eq!(normalize_shortcut("ctrl+shift+f4"), "Control+Shift+F4");
        assert_eq!(normalize_shortcut("f9"), "F9");
        assert_eq!(normalize_shortcut(""), "F4");
    }

    #[test]
    fn test_allowed_external_url() {
        assert!(is_allowed_external_url("https://console.groq.com/keys"));
        assert!(is_allowed_external_url("https://aistudio.google.com/apikey"));
        assert!(is_allowed_external_url("https://t.me/mdrafizulhasan"));
        assert!(is_allowed_external_url("https://github.com/rafizulhasan/Bangla-Voice-Type"));
        assert!(is_allowed_external_url("https://github.com/rafizulhasan/Bangla-Voice-Type/releases/tag/v2.1.0"));
        assert!(!is_allowed_external_url("https://t.me/mdrafizulhasan_evil"));
        assert!(!is_allowed_external_url("https://github.com/rafizulhasan/Bangla-Voice-Type-fake"));
        assert!(!is_allowed_external_url("https://example.com"));
    }
}
