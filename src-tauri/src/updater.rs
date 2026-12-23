use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Serialize;

use crate::audio_engine::http_client;
use crate::config::{APP_NAME_EN, APP_VERSION, GITHUB_RELEASES_API_URL, GITHUB_REPO_URL};

const MIN_EXE_SIZE_BYTES: u64 = 500_000;
const MAX_EXE_SIZE_BYTES: u64 = 150 * 1024 * 1024;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Serialize)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub has_update: bool,
    pub release_name: String,
    pub release_url: String,
    pub release_notes: String,
    pub published_at: String,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub asset_size_bytes: Option<u64>,
}

/// Parse a version tag such as `"v2.1.0"`, `"2.1"`, or `"2.1.0-beta.1"` into `(major, minor, patch)`.
pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    if trimmed.is_empty() {
        return None;
    }
    let core = trimmed.split(['-', '+']).next()?.trim();
    if core.is_empty() {
        return None;
    }
    let mut parts = core.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = match parts.next() {
        Some(p) if !p.is_empty() => p.parse().ok()?,
        Some(_) => return None,
        None => 0,
    };
    let patch: u64 = match parts.next() {
        Some(p) if !p.is_empty() => p.parse().ok()?,
        Some(_) => return None,
        None => 0,
    };
    Some((major, minor, patch))
}

/// Returns `true` when `latest` represents a strictly newer semantic version than `current`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

/// Select the preferred Windows executable asset from a GitHub release `assets` JSON array.
pub fn pick_exe_asset(assets: &[serde_json::Value]) -> Option<(String, String, Option<u64>)> {
    let mut fallback: Option<(String, String, Option<u64>)> = None;
    for asset in assets {
        let name = asset["name"].as_str().unwrap_or("").trim();
        let url = asset["browser_download_url"].as_str().unwrap_or("").trim();
        let size = asset["size"].as_u64();
        if name.is_empty() || url.is_empty() || !name.to_ascii_lowercase().ends_with(".exe") {
            continue;
        }
        if name.eq_ignore_ascii_case("BanglaVoiceType-Rust.exe") {
            return Some((name.to_string(), url.to_string(), size));
        }
        if fallback.is_none() {
            fallback = Some((name.to_string(), url.to_string(), size));
        }
    }
    fallback
}

/// Restrict updater downloads strictly to this project's GitHub Releases HTTPS endpoints.
pub fn is_allowed_download_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.starts_with(&format!("{GITHUB_REPO_URL}/releases/download/"))
        || trimmed.starts_with("https://objects.githubusercontent.com/")
}

fn truncate_notes(raw: &str, max_chars: usize) -> String {
    let cleaned = raw.trim();
    if cleaned.chars().count() <= max_chars {
        return cleaned.to_string();
    }
    let clipped: String = cleaned.chars().take(max_chars).collect();
    format!("{}…", clipped.trim_end())
}

/// Escape a path or string for inclusion inside a PowerShell single-quoted literal.
pub fn ps_single_quote(value: &str) -> String {
    value.replace('\'', "''")
}

fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".bvt-write-probe-{}", std::process::id()));
    match fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Check GitHub Releases API for a newer version of Bangla Voice Type.
pub async fn check_for_updates() -> Result<UpdateInfo, String> {
    let client = http_client();
    let resp = client
        .get(GITHUB_RELEASES_API_URL)
        .header("User-Agent", format!("{APP_NAME_EN}/{APP_VERSION}"))
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| "ইন্টারনেট সংযোগ পাওয়া যায়নি — নেটওয়ার্ক চেক করে আবার চেষ্টা করুন।".to_string())?;

    let status = resp.status().as_u16();
    if status == 404 {
        return Err(
            "কোনো পাবলিক রিলিজ পাওয়া যায়নি — রিপোজিটরিটি প্রাইভেট থাকতে পারে অথবা এখনো নতুন রিলিজ প্রকাশিত হয়নি।"
                .to_string(),
        );
    }
    if status == 403 || status == 429 {
        return Err(
            "GitHub API লিমিট সাময়িকভাবে পূর্ণ — একটু পর চেষ্টা করুন অথবা Releases পেজ দেখুন।"
                .to_string(),
        );
    }
    if status != 200 {
        return Err(format!("আপডেট সার্ভার ত্রুটি (HTTP {status})।"));
    }

    let val: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("রিলিজ তথ্য পড়া যায়নি: {e}"))?;

    let tag = val["tag_name"].as_str().unwrap_or("").trim().to_string();
    let latest_version = tag.trim_start_matches(['v', 'V']).to_string();
    if latest_version.is_empty() {
        return Err("রিলিজের ভার্সন তথ্য পাওয়া যায়নি।".to_string());
    }

    let has_update = is_newer_version(APP_VERSION, &tag);
    let release_name = val["name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| format!("v{latest_version}"));
    let release_url = val["html_url"]
        .as_str()
        .filter(|s| s.starts_with(GITHUB_REPO_URL))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| format!("{GITHUB_REPO_URL}/releases"));
    let release_notes = val["body"]
        .as_str()
        .map(|s| truncate_notes(s, 900))
        .unwrap_or_default();
    let published_at = val["published_at"]
        .as_str()
        .map(|s| s.chars().take(10).collect::<String>())
        .unwrap_or_default();

    let (asset_name, asset_url, asset_size_bytes) = val["assets"]
        .as_array()
        .and_then(|arr| pick_exe_asset(arr))
        .map(|(n, u, s)| (Some(n), Some(u), s))
        .unwrap_or((None, None, None));

    Ok(UpdateInfo {
        current_version: APP_VERSION.to_string(),
        latest_version,
        has_update,
        release_name,
        release_url,
        release_notes,
        published_at,
        asset_name,
        asset_url,
        asset_size_bytes,
    })
}

/// Download a verified Windows executable update from GitHub Releases and launch a detached
/// swap-and-restart helper script that waits for `pid` to exit before replacing `current_exe`.
pub async fn download_and_prepare_update(
    asset_url: &str,
    expected_size: Option<u64>,
    current_exe: PathBuf,
    pid: u32,
) -> Result<String, String> {
    if !is_allowed_download_url(asset_url) {
        return Err("অননুমোদিত ডাউনলোড লিংক — রিলিজ পেজ থেকে ম্যানুয়ালি ডাউনলোড করুন।".to_string());
    }

    let exe_dir = current_exe
        .parent()
        .ok_or_else(|| "বর্তমান অ্যাপের ফোল্ডার নির্ধারণ করা যায়নি।".to_string())?;
    if !is_dir_writable(exe_dir) {
        return Err(
            "এই ফোল্ডারে স্বয়ংক্রিয় আপডেট লেখার অনুমতি নেই — Releases পেজ থেকে নতুন ফাইলটি ডাউনলোড করুন।"
                .to_string(),
        );
    }

    let client = http_client();
    let resp = client
        .get(asset_url.trim())
        .header("User-Agent", format!("{APP_NAME_EN}/{APP_VERSION}"))
        .timeout(Duration::from_secs(120))
        .send()
        .await
        .map_err(|_| "আপডেট ডাউনলোড করা যায়নি — ইন্টারনেট সংযোগ চেক করুন।".to_string())?;

    if !resp.status().is_success() {
        return Err(format!(
            "আপডেট ডাউনলোড ব্যর্থ হয়েছে (HTTP {})।",
            resp.status().as_u16()
        ));
    }

    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("ডাউনলোড ডেটা রিড ত্রুটি: {e}"))?;

    let len = bytes.len() as u64;
    if len < MIN_EXE_SIZE_BYTES || len > MAX_EXE_SIZE_BYTES || !bytes.starts_with(b"MZ") {
        return Err(
            "ডাউনলোড করা ফাইলটি বৈধ Windows অ্যাপ নয় — Releases পেজ থেকে ম্যানুয়ালি ডাউনলোড করুন।"
                .to_string(),
        );
    }
    if let Some(expected) = expected_size {
        if expected > 0 && len != expected {
            return Err(
                "ডাউনলোড অসম্পূর্ণ হয়েছে (ফাইল সাইজ মেলেনি) — অনুগ্রহ করে আবার চেষ্টা করুন।"
                    .to_string(),
            );
        }
    }

    let temp_dir = std::env::temp_dir();
    let temp_exe = temp_dir.join(format!("BanglaVoiceType-update-{pid}.exe"));
    let script_path = temp_dir.join(format!("BanglaVoiceType-apply-{pid}.ps1"));

    fs::write(&temp_exe, &bytes)
        .map_err(|e| format!("আপডেট ফাইল টেম্প ফোল্ডারে সেভ করা যায়নি: {e}"))?;

    let target_esc = ps_single_quote(&current_exe.to_string_lossy());
    let temp_esc = ps_single_quote(&temp_exe.to_string_lossy());
    let backup_esc = ps_single_quote(&format!("{}.bak", current_exe.to_string_lossy()));

    let script = format!(
        "$ErrorActionPreference = 'Stop'\r\n\
         $target = '{target_esc}'\r\n\
         $source = '{temp_esc}'\r\n\
         $backup = '{backup_esc}'\r\n\
         $oldPid = {pid}\r\n\
         for ($i = 0; $i -lt 50; $i++) {{\r\n\
           if (-not (Get-Process -Id $oldPid -ErrorAction SilentlyContinue)) {{ break }}\r\n\
           Start-Sleep -Milliseconds 250\r\n\
         }}\r\n\
         $copied = $false\r\n\
         for ($i = 0; $i -lt 12; $i++) {{\r\n\
           try {{\r\n\
             if (Test-Path -LiteralPath $target) {{\r\n\
               Copy-Item -LiteralPath $target -Destination $backup -Force\r\n\
             }}\r\n\
             Copy-Item -LiteralPath $source -Destination $target -Force\r\n\
             $copied = $true\r\n\
             break\r\n\
           }} catch {{\r\n\
             Start-Sleep -Milliseconds 300\r\n\
           }}\r\n\
         }}\r\n\
         if ($copied) {{\r\n\
           Remove-Item -LiteralPath $backup -Force -ErrorAction SilentlyContinue\r\n\
           Remove-Item -LiteralPath $source -Force -ErrorAction SilentlyContinue\r\n\
           Start-Process -FilePath $target\r\n\
         }} elseif (Test-Path -LiteralPath $backup) {{\r\n\
           Copy-Item -LiteralPath $backup -Destination $target -Force -ErrorAction SilentlyContinue\r\n\
         }}\r\n\
         Remove-Item -LiteralPath $MyInvocation.MyCommand.Path -Force -ErrorAction SilentlyContinue\r\n"
    );

    // Prepend UTF-8 BOM so Windows PowerShell 5.1 parses non-ASCII (e.g. Bangla) paths reliably
    let mut script_bytes = vec![0xEF_u8, 0xBB, 0xBF];
    script_bytes.extend_from_slice(script.as_bytes());
    fs::write(&script_path, &script_bytes)
        .map_err(|e| format!("আপডেট স্ক্রিপ্ট তৈরি করা যায়নি: {e}"))?;

    let mut cmd = Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-WindowStyle",
        "Hidden",
        "-File",
        &script_path.to_string_lossy(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    cmd.spawn()
        .map_err(|e| format!("আপডেট ইনস্টলার চালু করা যায়নি: {e}"))?;

    Ok("নতুন আপডেট ডাউনলোড সম্পন্ন হয়েছে — অ্যাপটি রিস্টার্ট হয়ে আপডেট হচ্ছে...".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_semver_comparison() {
        assert_eq!(parse_semver("v2.0.0"), Some((2, 0, 0)));
        assert_eq!(parse_semver("2.1"), Some((2, 1, 0)));
        assert_eq!(parse_semver("V3.4.5-rc.1"), Some((3, 4, 5)));
        assert_eq!(parse_semver("invalid"), None);
        assert!(is_newer_version("2.0.0", "v2.0.1"));
        assert!(is_newer_version("2.0.0", "2.1.0"));
        assert!(is_newer_version("2.9.9", "3.0.0"));
        assert!(!is_newer_version("2.0.0", "v2.0.0"));
        assert!(!is_newer_version("2.1.0", "2.0.9"));
    }

    #[test]
    fn test_pick_exe_asset() {
        let assets = vec![
            serde_json::json!({
                "name": "notes.txt",
                "browser_download_url": "https://github.com/rafizulhasan/Bangla-Voice-Type/releases/download/v2.1.0/notes.txt",
                "size": 100
            }),
            serde_json::json!({
                "name": "helper.exe",
                "browser_download_url": "https://github.com/rafizulhasan/Bangla-Voice-Type/releases/download/v2.1.0/helper.exe",
                "size": 2000
            }),
            serde_json::json!({
                "name": "BanglaVoiceType-Rust.exe",
                "browser_download_url": "https://github.com/rafizulhasan/Bangla-Voice-Type/releases/download/v2.1.0/BanglaVoiceType-Rust.exe",
                "size": 7000000
            }),
        ];
        let picked = pick_exe_asset(&assets).expect("should pick preferred exe");
        assert_eq!(picked.0, "BanglaVoiceType-Rust.exe");
        assert_eq!(picked.2, Some(7000000));
    }

    #[test]
    fn test_allowed_download_url() {
        assert!(is_allowed_download_url(
            "https://github.com/rafizulhasan/Bangla-Voice-Type/releases/download/v2.1.0/BanglaVoiceType-Rust.exe"
        ));
        assert!(is_allowed_download_url(
            "https://objects.githubusercontent.com/github-production-release-asset/123"
        ));
        assert!(!is_allowed_download_url("https://evil.example.com/app.exe"));
        assert!(!is_allowed_download_url("http://github.com/rafizulhasan/Bangla-Voice-Type/releases/download/v2.1.0/a.exe"));
    }

    #[test]
    fn test_ps_single_quote_escape() {
        assert_eq!(
            ps_single_quote("D:\\Rafiz's Apps\\app.exe"),
            "D:\\Rafiz''s Apps\\app.exe"
        );
    }
}
