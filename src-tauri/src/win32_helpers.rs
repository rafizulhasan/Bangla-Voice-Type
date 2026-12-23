use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use windows_sys::Win32::Foundation::{CloseHandle, GlobalFree, LocalFree, HANDLE, HWND};
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData, OpenClipboard,
    SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, VK_BACK, VK_C, VK_CONTROL, VK_DELETE, VK_END, VK_ESCAPE, VK_F1, VK_F10,
    VK_F11, VK_F12, VK_F2, VK_F3, VK_F4, VK_F5, VK_F6, VK_F7, VK_F8, VK_F9, VK_HOME, VK_INSERT,
    VK_LWIN, VK_MENU, VK_NEXT, VK_PAUSE, VK_PRIOR, VK_RETURN, VK_RWIN, VK_SCROLL, VK_SHIFT,
    VK_SPACE, VK_TAB, VK_V,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowLongPtrW, GetWindowTextW, GetWindowThreadProcessId,
    SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};

const DPAPI_PREFIX: &str = "dpapi:";
const DPAPI_ENTROPY: &[u8] = b"BanglaVoiceTypeRust-v2-dpapi-entropy";

// Standard Win32 clipboard format IDs
const CF_BITMAP: u32 = 2;
const CF_METAFILEPICT: u32 = 3;
const CF_PALETTE: u32 = 9;
const CF_UNICODETEXT: u32 = 13;
const CF_ENHMETAFILE: u32 = 14;
const CF_OWNERDISPLAY: u32 = 0x0080;
const CF_DSPTEXT: u32 = 0x0081;
const CF_DSPBITMAP: u32 = 0x0082;
const CF_DSPMETAFILEPICT: u32 = 0x0083;
const CF_DSPENHMETAFILE: u32 = 0x008E;
const CF_GDIOBJFIRST: u32 = 0x0300;
const CF_GDIOBJLAST: u32 = 0x03FF;
const MAX_CLIPBOARD_BACKUP_BYTES: usize = 24 * 1024 * 1024;

/// Wait for an exiting previous instance PID to terminate cleanly before single-instance lock runs.
pub fn wait_for_pid_exit(pid: u32, timeout_ms: u32) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !handle.is_null() {
            WaitForSingleObject(handle, timeout_ms);
            CloseHandle(handle);
        }
    }
}

/// Prevent Windows from activating or stealing keyboard focus when clicking the floating HUD.
pub fn apply_no_activate(hwnd: isize) {
    unsafe {
        let handle = hwnd as HWND;
        let style = GetWindowLongPtrW(handle, GWL_EXSTYLE);
        SetWindowLongPtrW(
            handle,
            GWL_EXSTYLE,
            style | (WS_EX_NOACTIVATE as isize) | (WS_EX_TOOLWINDOW as isize),
        );
    }
}

/// Check if the given window currently holds foreground keyboard focus.
pub fn is_foreground_window(hwnd: isize) -> bool {
    unsafe { GetForegroundWindow() == (hwnd as HWND) }
}

/// Information about the currently active foreground Windows application.
#[derive(Debug, Clone, Default)]
pub struct ForegroundAppInfo {
    pub exe_name: String,
    pub window_title: String,
    pub tone: String,
}

/// Classify an application's writing tone profile (`"code"`, `"casual"`, `"formal"`, or `"neutral"`).
pub fn classify_app_tone(exe_name: &str, window_title: &str) -> &'static str {
    let exe = exe_name.trim().to_ascii_lowercase();
    let title = window_title.trim().to_ascii_lowercase();

    const CODE_EXES: &[&str] = &[
        "code.exe",
        "code - insiders.exe",
        "cursor.exe",
        "windsurf.exe",
        "antigravity.exe",
        "windowsterminal.exe",
        "wt.exe",
        "powershell.exe",
        "pwsh.exe",
        "cmd.exe",
        "devenv.exe",
        "idea64.exe",
        "pycharm64.exe",
        "clion64.exe",
        "rustrover64.exe",
        "webstorm64.exe",
        "goland64.exe",
        "studio64.exe",
        "sublime_text.exe",
        "notepad++.exe",
        "zed.exe",
        "wezterm-gui.exe",
        "alacritty.exe",
        "mintty.exe",
    ];
    if CODE_EXES.contains(&exe.as_str()) {
        return "code";
    }

    const CASUAL_EXES: &[&str] = &[
        "whatsapp.exe",
        "telegram.exe",
        "discord.exe",
        "messenger.exe",
        "viber.exe",
        "slack.exe",
        "signal.exe",
        "skype.exe",
        "imo.exe",
    ];
    if CASUAL_EXES.contains(&exe.as_str()) {
        return "casual";
    }

    const FORMAL_EXES: &[&str] = &[
        "winword.exe",
        "outlook.exe",
        "olk.exe",
        "thunderbird.exe",
        "excel.exe",
        "powerpnt.exe",
        "soffice.bin",
        "wps.exe",
        "notion.exe",
        "onenote.exe",
    ];
    if FORMAL_EXES.contains(&exe.as_str()) {
        return "formal";
    }

    // Browser or web-wrapper window title inspection
    if title.contains("messenger")
        || title.contains("whatsapp")
        || title.contains("facebook")
        || title.contains("telegram")
        || title.contains("discord")
        || title.contains("instagram")
        || title.contains("chat")
    {
        return "casual";
    }
    if title.contains("gmail")
        || title.contains("google docs")
        || title.contains("google sheets")
        || title.contains("outlook")
        || title.contains("linkedin")
        || title.contains("overleaf")
        || title.contains("notion")
        || title.contains("compose")
        || title.contains("mail")
    {
        return "formal";
    }
    if title.contains("github")
        || title.contains("gitlab")
        || title.contains("stack overflow")
        || title.contains("visual studio code")
        || title.contains("terminal")
    {
        return "code";
    }

    "neutral"
}

/// Inspect the current Windows foreground window's executable name, title, and tone profile.
pub fn get_foreground_app_info() -> ForegroundAppInfo {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return ForegroundAppInfo {
                exe_name: String::new(),
                window_title: String::new(),
                tone: "neutral".to_string(),
            };
        }

        let mut title_buf = [0u16; 512];
        let title_len = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
        let window_title = if title_len > 0 {
            String::from_utf16_lossy(&title_buf[..title_len as usize])
        } else {
            String::new()
        };

        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        let mut exe_name = String::new();
        if pid != 0 {
            let proc_handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if !proc_handle.is_null() {
                let mut path_buf = [0u16; 520];
                let mut size = path_buf.len() as u32;
                if QueryFullProcessImageNameW(proc_handle, 0, path_buf.as_mut_ptr(), &mut size) != 0
                    && size > 0
                {
                    let full = String::from_utf16_lossy(&path_buf[..size as usize]);
                    if let Some(name) = std::path::Path::new(&full)
                        .file_name()
                        .and_then(|s| s.to_str())
                    {
                        exe_name = name.to_string();
                    }
                }
                CloseHandle(proc_handle);
            }
        }

        let tone = classify_app_tone(&exe_name, &window_title).to_string();
        ForegroundAppInfo {
            exe_name,
            window_title,
            tone,
        }
    }
}

/// Wait briefly for physically held modifier keys (Ctrl/Alt/Shift/Win) to be released
/// before injecting synthetic keyboard events so Ctrl+V or Unicode typing isn't corrupted.
pub fn wait_modifiers_released(max_wait_ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
    let mods = [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN];
    loop {
        let any_down = unsafe {
            mods.iter()
                .any(|&vk| (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0)
        };
        if !any_down || Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(12));
    }
}

/// Send Ctrl+C via Win32 SendInput cleanly after ensuring stale modifiers aren't held.
pub fn send_ctrl_c() {
    wait_modifiers_released(180);
    unsafe {
        let make_key = |vk: u16, flags: u32| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };

        let inputs = [
            make_key(VK_CONTROL, 0),
            make_key(VK_C, 0),
            make_key(VK_C, KEYEVENTF_KEYUP),
            make_key(VK_CONTROL, KEYEVENTF_KEYUP),
        ];

        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        );
    }
}

/// Read UTF-16 Unicode text directly from the Windows clipboard.
pub fn read_clipboard_unicode_text() -> Option<String> {
    if !open_clipboard_retry(8) {
        return None;
    }
    let result = unsafe {
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() {
            None
        } else {
            let size = GlobalSize(handle);
            let ptr = GlobalLock(handle) as *const u16;
            if ptr.is_null() || size < 2 {
                if !ptr.is_null() {
                    GlobalUnlock(handle);
                }
                None
            } else {
                let max_units = size / 2;
                let slice = std::slice::from_raw_parts(ptr, max_units);
                let end = slice.iter().position(|&u| u == 0).unwrap_or(max_units);
                let text = String::from_utf16_lossy(&slice[..end]);
                GlobalUnlock(handle);
                Some(text)
            }
        }
    };
    unsafe {
        CloseClipboard();
    }
    result
}

/// Capture currently highlighted text from the foreground window via Ctrl+C while preserving
/// the user's rich clipboard contents.
pub fn capture_selected_text() -> Option<String> {
    let snapshot = snapshot_rich_clipboard();
    if open_clipboard_retry(6) {
        unsafe {
            EmptyClipboard();
            CloseClipboard();
        }
    }

    send_ctrl_c();
    thread::sleep(Duration::from_millis(120));

    let captured = read_clipboard_unicode_text().and_then(|s| {
        if s.trim().is_empty() {
            None
        } else {
            Some(s)
        }
    });

    if let Some(snap) = snapshot {
        restore_rich_clipboard(snap);
    }

    captured
}

/// Send Ctrl+V via Win32 SendInput cleanly after ensuring stale modifiers aren't held.
pub fn send_ctrl_v() {
    wait_modifiers_released(140);
    unsafe {
        let make_key = |vk: u16, flags: u32| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };

        let inputs = [
            make_key(VK_CONTROL, 0),
            make_key(VK_V, 0),
            make_key(VK_V, KEYEVENTF_KEYUP),
            make_key(VK_CONTROL, KEYEVENTF_KEYUP),
        ];

        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        );
    }
}

/// Directly inject Unicode text via Win32 SendInput (`KEYEVENTF_UNICODE`) without touching clipboard.
pub fn send_unicode_text(text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }
    wait_modifiers_released(140);

    let mut inputs: Vec<INPUT> = Vec::with_capacity(text.len() * 2);
    let make_vk = |vk: u16, flags: u32| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let make_uni = |code_unit: u16, flags: u32| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: 0,
                wScan: code_unit,
                dwFlags: KEYEVENTF_UNICODE | flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };

    for ch in text.chars() {
        if ch == '\r' {
            continue;
        }
        if ch == '\n' {
            inputs.push(make_vk(VK_RETURN, 0));
            inputs.push(make_vk(VK_RETURN, KEYEVENTF_KEYUP));
            continue;
        }
        let mut utf16 = [0u16; 2];
        for &mut unit in ch.encode_utf16(&mut utf16) {
            inputs.push(make_uni(unit, 0));
            inputs.push(make_uni(unit, KEYEVENTF_KEYUP));
        }
    }

    // Send in moderate batches so target apps process UTF-16 events smoothly
    const CHUNK_EVENTS: usize = 64;
    for chunk in inputs.chunks(CHUNK_EVENTS) {
        let sent = unsafe {
            SendInput(
                chunk.len() as u32,
                chunk.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
        if sent == 0 {
            return Err("সরাসরি Unicode টাইপিং ব্যর্থ হয়েছে।".to_string());
        }
        if inputs.len() > CHUNK_EVENTS {
            thread::sleep(Duration::from_millis(6));
        }
    }

    Ok(())
}

/// Captured snapshot of all HGLOBAL-backed Windows clipboard formats (text, HTML, RTF, DIB images, file drops, etc.).
pub struct ClipboardSnapshot {
    formats: Vec<(u32, Vec<u8>)>,
}

fn is_unsafe_handle_format(fmt: u32) -> bool {
    matches!(
        fmt,
        CF_BITMAP
            | CF_METAFILEPICT
            | CF_PALETTE
            | CF_ENHMETAFILE
            | CF_OWNERDISPLAY
            | CF_DSPTEXT
            | CF_DSPBITMAP
            | CF_DSPMETAFILEPICT
            | CF_DSPENHMETAFILE
    ) || (CF_GDIOBJFIRST..=CF_GDIOBJLAST).contains(&fmt)
}

fn open_clipboard_retry(retries: usize) -> bool {
    for _ in 0..retries {
        if unsafe { OpenClipboard(null_mut()) } != 0 {
            return true;
        }
        thread::sleep(Duration::from_millis(12));
    }
    false
}

/// Snapshot all safe HGLOBAL clipboard formats before pasting so images, files, and rich text survive.
pub fn snapshot_rich_clipboard() -> Option<ClipboardSnapshot> {
    if !open_clipboard_retry(8) {
        return None;
    }

    let mut formats: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut total_bytes = 0usize;

    unsafe {
        let mut fmt = EnumClipboardFormats(0);
        while fmt != 0 {
            if !is_unsafe_handle_format(fmt) {
                let handle = GetClipboardData(fmt);
                if !handle.is_null() {
                    let size = GlobalSize(handle);
                    if size > 0 && total_bytes.saturating_add(size) <= MAX_CLIPBOARD_BACKUP_BYTES {
                        let ptr = GlobalLock(handle) as *const u8;
                        if !ptr.is_null() {
                            let bytes = std::slice::from_raw_parts(ptr, size).to_vec();
                            GlobalUnlock(handle);
                            total_bytes += bytes.len();
                            formats.push((fmt, bytes));
                        }
                    }
                }
            }
            fmt = EnumClipboardFormats(fmt);
        }
        CloseClipboard();
    }

    Some(ClipboardSnapshot { formats })
}

/// Set UTF-16 Unicode text onto the Windows clipboard directly.
pub fn set_clipboard_unicode_text(text: &str) -> Result<(), String> {
    if !open_clipboard_retry(10) {
        return Err("ক্লিপবোর্ড খোলা যায়নি।".to_string());
    }

    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = utf16.len() * std::mem::size_of::<u16>();

    unsafe {
        EmptyClipboard();
        let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
        if hmem.is_null() {
            CloseClipboard();
            return Err("ক্লিপবোর্ড মেমরি বরাদ্দ করা যায়নি।".to_string());
        }
        let dst = GlobalLock(hmem) as *mut u8;
        if dst.is_null() {
            GlobalFree(hmem);
            CloseClipboard();
            return Err("ক্লিপবোর্ড মেমরি লক করা যায়নি।".to_string());
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr() as *const u8, dst, byte_len);
        GlobalUnlock(hmem);

        if SetClipboardData(CF_UNICODETEXT, hmem as HANDLE).is_null() {
            GlobalFree(hmem);
            CloseClipboard();
            return Err("ক্লিপবোর্ডে টেক্সট সেট করা যায়নি।".to_string());
        }
        CloseClipboard();
    }

    Ok(())
}

/// Restore a previously captured multi-format Windows clipboard snapshot.
pub fn restore_rich_clipboard(snapshot: ClipboardSnapshot) {
    if snapshot.formats.is_empty() {
        return;
    }
    if !open_clipboard_retry(10) {
        return;
    }

    unsafe {
        EmptyClipboard();
        for (fmt, bytes) in snapshot.formats {
            if bytes.is_empty() {
                continue;
            }
            let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
            if hmem.is_null() {
                continue;
            }
            let dst = GlobalLock(hmem) as *mut u8;
            if dst.is_null() {
                GlobalFree(hmem);
                continue;
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
            GlobalUnlock(hmem);
            if SetClipboardData(fmt, hmem as HANDLE).is_null() {
                GlobalFree(hmem);
            }
        }
        CloseClipboard();
    }
}

/// Map a normalized shortcut string (e.g., "F4", "Control+Space") to Win32 virtual-key codes.
pub fn parse_shortcut_vks(shortcut: &str) -> Vec<u16> {
    shortcut
        .split('+')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .filter_map(|part| match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => Some(VK_CONTROL),
            "shift" => Some(VK_SHIFT),
            "alt" => Some(VK_MENU),
            "space" => Some(VK_SPACE),
            "enter" | "return" => Some(VK_RETURN),
            "tab" => Some(VK_TAB),
            "esc" | "escape" => Some(VK_ESCAPE),
            "backspace" => Some(VK_BACK),
            "insert" => Some(VK_INSERT),
            "delete" => Some(VK_DELETE),
            "home" => Some(VK_HOME),
            "end" => Some(VK_END),
            "pageup" | "page up" => Some(VK_PRIOR),
            "pagedown" | "page down" => Some(VK_NEXT),
            "pause" => Some(VK_PAUSE),
            "scrolllock" | "scroll lock" => Some(VK_SCROLL),
            "f1" => Some(VK_F1),
            "f2" => Some(VK_F2),
            "f3" => Some(VK_F3),
            "f4" => Some(VK_F4),
            "f5" => Some(VK_F5),
            "f6" => Some(VK_F6),
            "f7" => Some(VK_F7),
            "f8" => Some(VK_F8),
            "f9" => Some(VK_F9),
            "f10" => Some(VK_F10),
            "f11" => Some(VK_F11),
            "f12" => Some(VK_F12),
            other if other.len() == 1 => {
                let b = other.as_bytes()[0];
                if b.is_ascii_alphanumeric() {
                    Some(b.to_ascii_uppercase() as u16)
                } else {
                    None
                }
            }
            _ => None,
        })
        .collect()
}

/// Check if all keys in a parsed shortcut are currently held down physically.
pub fn is_shortcut_held(vks: &[u16]) -> bool {
    if vks.is_empty() {
        return false;
    }
    unsafe {
        vks.iter()
            .all(|&vk| (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0)
    }
}

/// Returns true if a stored config secret is already DPAPI-encrypted.
pub fn is_dpapi_encrypted(value: &str) -> bool {
    value.trim().starts_with(DPAPI_PREFIX)
}

/// Encrypt a secret string using Windows DPAPI (CurrentUser scope) and encode as `dpapi:<base64>`.
pub fn dpapi_encrypt_string(plaintext: &str) -> Result<String, String> {
    let trimmed = plaintext.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if is_dpapi_encrypted(trimmed) {
        return Ok(trimmed.to_string());
    }

    let mut data_in = trimmed.as_bytes().to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: data_in.len() as u32,
        pbData: data_in.as_mut_ptr(),
    };
    let mut entropy = DPAPI_ENTROPY.to_vec();
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: entropy.len() as u32,
        pbData: entropy.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };

    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            null(),
            &entropy_blob,
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };

    if ok == 0 || out_blob.pbData.is_null() {
        return Err("DPAPI এনক্রিপশন ব্যর্থ হয়েছে।".to_string());
    }

    let encoded = unsafe {
        let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let b64 = base64::engine::general_purpose::STANDARD.encode(slice);
        LocalFree(out_blob.pbData as *mut c_void);
        b64
    };

    Ok(format!("{DPAPI_PREFIX}{encoded}"))
}

/// Decrypt a `dpapi:<base64>` secret using Windows DPAPI. Passes through legacy plaintext unchanged.
pub fn dpapi_decrypt_string(stored: &str) -> Result<String, String> {
    let trimmed = stored.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let Some(b64) = trimmed.strip_prefix(DPAPI_PREFIX) else {
        return Ok(trimmed.to_string());
    };

    let mut cipher = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|_| "এনক্রিপ্টেড API Key ডিকোড করা যায়নি।".to_string())?;
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: cipher.len() as u32,
        pbData: cipher.as_mut_ptr(),
    };
    let mut entropy = DPAPI_ENTROPY.to_vec();
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: entropy.len() as u32,
        pbData: entropy.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };

    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            null_mut(),
            &entropy_blob,
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };

    if ok == 0 || out_blob.pbData.is_null() {
        return Err("DPAPI ডিক্রিপশন ব্যর্থ হয়েছে।".to_string());
    }

    let plain = unsafe {
        let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let text = String::from_utf8_lossy(slice).to_string();
        LocalFree(out_blob.pbData as *mut c_void);
        text
    };

    Ok(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dpapi_roundtrip() {
        let secret = "gsk_test_secret_1234567890_বাংলা";
        let encrypted = dpapi_encrypt_string(secret).expect("dpapi encrypt");
        assert!(is_dpapi_encrypted(&encrypted));
        assert!(!encrypted.contains("gsk_test_secret"));
        let decrypted = dpapi_decrypt_string(&encrypted).expect("dpapi decrypt");
        assert_eq!(decrypted, secret);

        // Legacy plaintext passthrough
        assert_eq!(dpapi_decrypt_string("AIza_legacy").unwrap(), "AIza_legacy");
        assert_eq!(dpapi_encrypt_string("").unwrap(), "");
    }

    #[test]
    fn test_parse_shortcut_vks() {
        assert_eq!(parse_shortcut_vks("F4"), vec![VK_F4]);
        assert_eq!(
            parse_shortcut_vks("Control+Shift+Space"),
            vec![VK_CONTROL, VK_SHIFT, VK_SPACE]
        );
        assert_eq!(parse_shortcut_vks("Alt+A"), vec![VK_MENU, b'A' as u16]);
    }

    #[test]
    fn test_classify_app_tone() {
        assert_eq!(classify_app_tone("Code.exe", "lib.rs - Visual Studio Code"), "code");
        assert_eq!(classify_app_tone("WindowsTerminal.exe", "PowerShell"), "code");
        assert_eq!(classify_app_tone("WINWORD.EXE", "Report.docx - Word"), "formal");
        assert_eq!(classify_app_tone("chrome.exe", "Inbox - Gmail - Google Chrome"), "formal");
        assert_eq!(classify_app_tone("chrome.exe", "Messenger - Google Chrome"), "casual");
        assert_eq!(classify_app_tone("WhatsApp.exe", "WhatsApp"), "casual");
        assert_eq!(classify_app_tone("notepad.exe", "Untitled - Notepad"), "neutral");
    }
}
