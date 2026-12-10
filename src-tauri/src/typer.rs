use std::collections::HashSet;
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use arboard::Clipboard;
use regex::Regex;

use crate::win32_helpers::send_ctrl_v;

fn bangla_reduplications() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        [
            "ধীরে", "আস্তে", "বড়", "বড়", "ছোট", "বার", "মাঝে", "সাথে", "একটু",
            "ঘরে", "দিন", "ভালো", "নতুন", "কত", "যখন", "যেমন", "কখন", "কার",
            "কে", "কী", "কি", "সব", "হালকা", "মৃদু", "পাশে", "কাছে", "দূরে",
            "উপরে", "নিচে", "ভিতরে", "বাইরে", "আগে", "পরে", "হাঁটতে", "খেতে",
            "বলতে", "চলতে", "পড়তে", "পড়তে", "লিখতে", "দেখতে", "শুনতে", "কাজ",
            "টুকরো", "ফোঁটা", "রকম", "নানা", "গল্প", "হাসি", "কান্না", "গরম",
            "ঠান্ডা", "মিষ্টি", "লাল", "সবুজ", "সাদা", "কালো", "বেশি", "কম",
        ]
        .into_iter()
        .collect()
    })
}

fn filler_tokens() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        [
            "উম", "উম্ম", "উম্মম", "অ্যাঁ", "এ্যাঁ", "আহহ", "হুম্ম", "হুম্মম", "uh", "um", "umm", "uhh",
        ]
        .into_iter()
        .collect()
    })
}

fn strip_punct(tok: &str) -> String {
    tok.trim_matches(|c: char| matches!(c, ',' | '.' | '।' | '?' | '!'))
        .to_lowercase()
}

/// Remove accidental stutters, filler sounds, and duplicate words/phrases locally.
pub fn clean_spoken_text_local(text: &str, enabled: bool) -> String {
    let cleaned = text.trim();
    if !enabled || cleaned.is_empty() {
        return cleaned.to_string();
    }

    let mut tokens: Vec<&str> = cleaned.split_whitespace().collect();
    if tokens.len() > 1 {
        let fillers = filler_tokens();
        tokens.retain(|t| !fillers.contains(strip_punct(t).as_str()));
    }

    let redups = bangla_reduplications();
    let mut deduped: Vec<String> = Vec::with_capacity(tokens.len());
    for tok in tokens {
        let base = strip_punct(tok);
        if let Some(prev) = deduped.last() {
            let prev_base = strip_punct(prev);
            if base == prev_base && !redups.contains(base.as_str()) {
                continue;
            }
        }
        deduped.push(tok.to_string());
    }

    // Collapse accidental 3-word and 2-word consecutive phrase repetitions
    for span in [3usize, 2usize] {
        let mut i = 0;
        let mut out: Vec<String> = Vec::with_capacity(deduped.len());
        while i < deduped.len() {
            if i + 2 * span <= deduped.len() {
                let first: Vec<String> = deduped[i..i + span].iter().map(|s| strip_punct(s)).collect();
                let second: Vec<String> = deduped[i + span..i + 2 * span]
                    .iter()
                    .map(|s| strip_punct(s))
                    .collect();
                if first == second {
                    out.extend(deduped[i..i + span].iter().cloned());
                    i += 2 * span;
                    continue;
                }
            }
            out.push(deduped[i].clone());
            i += 1;
        }
        deduped = out;
    }

    deduped.join(" ").trim().to_string()
}

/// Convert spoken punctuation phrases into clean Bangla/English punctuation marks.
pub fn apply_smart_punctuation(text: &str, language: &str, enabled: bool) -> String {
    let mut cleaned = text.trim().to_string();
    if !enabled || cleaned.is_empty() {
        return cleaned;
    }

    if language.starts_with("en") {
        let rules: &[(&str, &str)] = &[
            (r"(?i)\bnew\s+paragraph\b", "\n\n"),
            (r"(?i)\bnew\s+line\b", "\n"),
            (r"(?i)\bquestion\s+mark\b", "?"),
            (r"(?i)\bexclamation\s+(?:mark|point)\b", "!"),
            (r"(?i)\b(?:full\s+stop|period)\b", "."),
            (r"(?i)\bsemicolon\b", ";"),
            (r"(?i)\bcolon\b", ":"),
            (r"(?i)\bcomma\b", ","),
        ];
        for (pat, rep) in rules {
            if let Ok(re) = Regex::new(pat) {
                cleaned = re.replace_all(&cleaned, *rep).to_string();
            }
        }
    } else {
        // Standalone spoken Bangla punctuation phrases
        let rules: &[(&str, &str)] = &[
            (r"(?:^|\s)(?:নতুন\s+প্যারাগ্রাফ|নতুন\s+অনুচ্ছেদ)(?:\s|$)", "\n\n"),
            (r"(?:^|\s)নতুন\s+লাইন(?:\s|$)", "\n"),
            (r"(?:^|\s)(?:প্রশ্নবোধক\s+চিহ্ন|প্রশ্নবোধক)(?:\s|$)", "? "),
            (r"(?:^|\s)(?:বিস্ময়সূচক\s+চিহ্ন|বিস্ময়সূচক\s+চিহ্ন|বিস্ময়সূচক|বিস্ময়সূচক|আশ্চর্যবোধক)(?:\s|$)", "! "),
            (r"(?:^|\s)সেমিকোলন(?:\s|$)", "; "),
            (r"(?:^|\s)কোলন(?:\s|$)", ": "),
            (r"(?:^|\s)(?:দাঁড়ি|দাঁড়ি|দাড়ি|দাড়ি)(?:\s|$)", "। "),
            (r"(?:^|\s)কমা(?:\s|$)", ", "),
        ];
        for (pat, rep) in rules {
            if let Ok(re) = Regex::new(pat) {
                // Repeat replacement in case two keywords appear back-to-back
                loop {
                    let next = re.replace_all(&cleaned, *rep).to_string();
                    if next == cleaned {
                        break;
                    }
                    cleaned = next;
                }
            }
        }
    }

    if let Ok(re_space_before) = Regex::new(r"[ \t]+([।,?!;:.])") {
        cleaned = re_space_before.replace_all(&cleaned, "$1").to_string();
    }
    if let Ok(re_space_after) = Regex::new(r"([।,?!;:])([^\s\n])") {
        cleaned = re_space_after.replace_all(&cleaned, "$1 $2").to_string();
    }
    if let Ok(re_newline) = Regex::new(r"[ \t]*\n[ \t]*") {
        cleaned = re_newline.replace_all(&cleaned, "\n").to_string();
    }
    if let Ok(re_multi) = Regex::new(r"[ \t]{2,}") {
        cleaned = re_multi.replace_all(&cleaned, " ").to_string();
    }

    cleaned.trim().to_string()
}

pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let mut cb = Clipboard::new().map_err(|e| format!("ক্লিপবোর্ড খোলা যায়নি: {e}"))?;
    cb.set_text(text.to_string())
        .map_err(|e| format!("ক্লিপবোর্ডে কপি করা যায়নি: {e}"))?;
    Ok(())
}

/// Safely paste Unicode text into the active window and restore the previous clipboard.
pub fn type_text_system_wide(
    text: &str,
    append_space: bool,
    paste_delay_ms: u64,
) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }

    let mut cb = Clipboard::new().map_err(|e| format!("ক্লিপবোর্ড অ্যাক্সেস করা যায়নি: {e}"))?;
    let old_clipboard = cb.get_text().ok();

    let mut payload = text.to_string();
    if append_space && !payload.ends_with(['\n', ' ']) {
        payload.push(' ');
    }

    cb.set_text(payload)
        .map_err(|e| format!("ক্লিপবোর্ড সেট করা যায়নি: {e}"))?;

    thread::sleep(Duration::from_millis(45));
    send_ctrl_v();

    let restore_wait = paste_delay_ms.clamp(60, 500);
    thread::sleep(Duration::from_millis(restore_wait));

    if let Some(old) = old_clipboard {
        let _ = cb.set_text(old);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_smart_cleanup_and_reduplication() {
        assert_eq!(clean_spoken_text_local("আমি আমি ঢাকা যাব", true), "আমি ঢাকা যাব");
        assert_eq!(clean_spoken_text_local("এই যে এই যে কথাটা বলছি", true), "এই যে কথাটা বলছি");
        assert_eq!(clean_spoken_text_local("উম আমি ধীরে ধীরে হাঁটছি", true), "আমি ধীরে ধীরে হাঁটছি");
        assert_eq!(clean_spoken_text_local("ভালো ভালো কাজ করতে হবে", true), "ভালো ভালো কাজ করতে হবে");
    }

    #[test]
    fn test_smart_punctuation() {
        assert_eq!(
            apply_smart_punctuation("আমি বাংলায় গান গাই দাঁড়ি তুমি কেমন আছো প্রশ্নবোধক", "bn-BD", true),
            "আমি বাংলায় গান গাই। তুমি কেমন আছো?"
        );
        assert_eq!(
            apply_smart_punctuation("Hello comma world full stop", "en-US", true),
            "Hello, world."
        );
    }
}
