use std::collections::HashSet;
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use arboard::Clipboard;
use regex::Regex;

use crate::win32_helpers::{
    restore_rich_clipboard, send_ctrl_v, send_unicode_text, set_clipboard_unicode_text,
    snapshot_rich_clipboard,
};

fn normalize_bangla_nfc_core(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{FEFF}' => continue,
            '\u{09DC}' => {
                // ড় -> ড + ় (Unicode NFC)
                out.push('\u{09A1}');
                out.push('\u{09BC}');
            }
            '\u{09DD}' => {
                // ঢ় -> ঢ + ় (Unicode NFC)
                out.push('\u{09A2}');
                out.push('\u{09BC}');
            }
            '\u{09DF}' => {
                // য় -> য + ় (Unicode NFC)
                out.push('\u{09AF}');
                out.push('\u{09BC}');
            }
            '\u{09C7}' => match chars.peek().copied() {
                Some('\u{09BE}') => {
                    chars.next();
                    out.push('\u{09CB}'); // ো
                }
                Some('\u{09D7}') => {
                    chars.next();
                    out.push('\u{09CC}'); // ৌ
                }
                _ => out.push(c),
            },
            '\u{0985}' if matches!(chars.peek().copied(), Some('\u{09BE}')) => {
                chars.next();
                out.push('\u{0986}'); // আ
            }
            _ => out.push(c),
        }
    }
    out
}

/// Canonicalize common Bangla Unicode variants so comparisons and punctuation rules stay
/// consistent across Windows IMEs and speech engines.
pub fn normalize_bangla_nfc(text: &str) -> String {
    normalize_bangla_nfc_core(text)
}

fn bangla_reduplications() -> &'static HashSet<String> {
    static SET: OnceLock<HashSet<String>> = OnceLock::new();
    SET.get_or_init(|| {
        [
            "ধীরে", "আস্তে", "বড়", "ছোট", "বার", "মাঝে", "সাথে", "একটু",
            "ঘরে", "দিন", "ভালো", "নতুন", "কত", "যখন", "যেমন", "কখন", "কার",
            "কে", "কী", "কি", "সব", "হালকা", "মৃদু", "পাশে", "কাছে", "দূরে",
            "উপরে", "নিচে", "ভিতরে", "বাইরে", "আগে", "পরে", "হাঁটতে", "খেতে",
            "বলতে", "চলতে", "পড়তে", "লিখতে", "দেখতে", "শুনতে", "কাজ",
            "টুকরো", "ফোঁটা", "রকম", "নানা", "গল্প", "হাসি", "কান্না", "গরম",
            "ঠান্ডা", "মিষ্টি", "লাল", "সবুজ", "সাদা", "কালো", "বেশি", "কম",
            "খুব", "রোজ", "হাজার", "ঘুরে", "পায়ে", "চোখে", "হাতে", "মুখে", "মনে",
        ]
        .into_iter()
        .map(normalize_bangla_nfc_core)
        .collect()
    })
}

fn filler_tokens() -> &'static HashSet<String> {
    static SET: OnceLock<HashSet<String>> = OnceLock::new();
    SET.get_or_init(|| {
        [
            "উম", "উম্ম", "উম্মম", "অ্যাঁ", "এ্যাঁ", "আহহ", "হুম্ম", "হুম্মম", "uh", "um", "umm", "uhh",
        ]
        .into_iter()
        .map(normalize_bangla_nfc_core)
        .collect()
    })
}

fn strip_punct(tok: &str) -> String {
    normalize_bangla_nfc_core(tok.trim_matches(|c: char| matches!(c, ',' | '.' | '।' | '?' | '!')))
        .to_lowercase()
}

fn en_punct_rules() -> &'static Vec<(Regex, &'static str)> {
    static RULES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    RULES.get_or_init(|| {
        [
            (r"(?i)\bnew\s+paragraph\b", "\n\n"),
            (r"(?i)\bnew\s+line\b", "\n"),
            (r"(?i)\bquestion\s+mark\b", "?"),
            (r"(?i)\bexclamation\s+(?:mark|point)\b", "!"),
            (r"(?i)\b(?:full\s+stop|period)\b", "."),
            (r"(?i)\bsemicolon\b", ";"),
            (r"(?i)\bcolon\b", ":"),
            (r"(?i)\bcomma\b", ","),
        ]
        .into_iter()
        .filter_map(|(pat, rep)| Regex::new(pat).ok().map(|re| (re, rep)))
        .collect()
    })
}

fn bn_punct_rules() -> &'static Vec<(Regex, &'static str)> {
    static RULES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    RULES.get_or_init(|| {
        [
            (r"(^|[ \t\n])(?:নতুন[ \t]+প্যারাগ্রাফ|নতুন[ \t]+অনুচ্ছেদ|নেক্সট[ \t]+প্যারা|নিউ[ \t]+প্যারাগ্রাফ)([ \t\n]|$)", "$1\n\n$2"),
            (r"(^|[ \t\n])(?:নতুন[ \t]+লাইন|নিউ[ \t]+লাইন)([ \t\n]|$)", "$1\n$2"),
            (r"(^|[ \t\n])(?:প্রশ্নবোধক[ \t]+চিহ্ন|প্রশ্নবোধক|কোশ্চেন[ \t]+মার্ক)([ \t\n]|$)", "$1? $2"),
            (r"(^|[ \t\n])(?:বিস্ময়সূচক[ \t]+চিহ্ন|বিস্ময়সূচক|আশ্চর্যবোধক)([ \t\n]|$)", "$1! $2"),
            (r"(^|[ \t\n])সেমিকোলন([ \t\n]|$)", "$1; $2"),
            (r"(^|[ \t\n])কোলন([ \t\n]|$)", "$1: $2"),
            (r"(^|[ \t\n])(?:দাঁড়ি|দাড়ি|ফুল[ \t]*স্টপ)([ \t\n]|$)", "$1। $2"),
            (r"(^|[ \t\n])কমা([ \t\n]|$)", "$1, $2"),
        ]
        .into_iter()
        .filter_map(|(pat, rep)| {
            let norm = normalize_bangla_nfc_core(pat);
            Regex::new(&norm).ok().map(|re| (re, rep))
        })
        .collect()
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomDictionary {
    pub terms: Vec<String>,
    pub replacements: Vec<(String, String)>,
}

/// Parse user custom dictionary text.
/// Supports one entry per line (or comma/semicolon separated standalone terms):
/// - `wrong => right` or `wrong -> right` for explicit replacement + glossary hint
/// - `Term` for glossary spelling bias in Whisper/LLM prompts
pub fn parse_custom_dictionary(raw: &str) -> CustomDictionary {
    let mut terms: Vec<String> = Vec::new();
    let mut seen_terms: HashSet<String> = HashSet::new();
    let mut replacements: Vec<(String, String)> = Vec::new();
    let mut seen_from: HashSet<String> = HashSet::new();

    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let split_pair = line
            .split_once("=>")
            .or_else(|| line.split_once("->"))
            .or_else(|| line.split_once('='));

        if let Some((lhs, rhs)) = split_pair {
            let from = normalize_bangla_nfc_core(lhs.trim());
            let to = normalize_bangla_nfc_core(rhs.trim());
            if !from.is_empty() && !to.is_empty() && from != to {
                let key = from.to_lowercase();
                if seen_from.insert(key) {
                    replacements.push((from, to.clone()));
                }
                let to_key = to.to_lowercase();
                if seen_terms.insert(to_key) {
                    terms.push(to);
                }
            }
        } else {
            for piece in line.split([',', ';']) {
                let term = normalize_bangla_nfc_core(piece.trim());
                if !term.is_empty() {
                    let key = term.to_lowercase();
                    if seen_terms.insert(key) {
                        terms.push(term);
                    }
                }
            }
        }
    }

    // Longer source phrases first so multi-word rules take precedence over single words
    replacements.sort_by(|a, b| b.0.chars().count().cmp(&a.0.chars().count()));
    CustomDictionary {
        terms,
        replacements,
    }
}

/// Format up to `max_terms` glossary terms into a compact prompt hint string.
pub fn format_dictionary_hint(raw: &str, max_terms: usize) -> String {
    let dict = parse_custom_dictionary(raw);
    if dict.terms.is_empty() || max_terms == 0 {
        return String::new();
    }
    dict.terms
        .into_iter()
        .take(max_terms)
        .collect::<Vec<_>>()
        .join(", ")
}

fn is_word_boundary_char(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            ',' | '.' | '।' | '?' | '!' | ';' | ':' | '"' | '\'' | '“' | '”' | '‘' | '’' | '(' | ')' | '[' | ']' | '{' | '}' | '/' | '-' | '–' | '—'
        )
}

fn replace_whole_phrase(text: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() || text.is_empty() {
        return text.to_string();
    }
    let ascii_ci = needle.is_ascii();
    let haystack_cmp = if ascii_ci {
        text.to_ascii_lowercase()
    } else {
        text.to_string()
    };
    let needle_cmp = if ascii_ci {
        needle.to_ascii_lowercase()
    } else {
        needle.to_string()
    };

    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;

    while cursor < text.len() {
        if let Some(rel) = haystack_cmp[cursor..].find(&needle_cmp) {
            let start = cursor + rel;
            let end = start + needle_cmp.len();

            let left_ok = start == 0
                || text[..start]
                    .chars()
                    .next_back()
                    .map_or(true, is_word_boundary_char);
            let right_ok = end == text.len()
                || text[end..]
                    .chars()
                    .next()
                    .map_or(true, is_word_boundary_char);

            if left_ok && right_ok {
                out.push_str(&text[cursor..start]);
                out.push_str(replacement);
                cursor = end;
            } else {
                // Advance past the start char of this partial match
                let step = text[start..].chars().next().map_or(1, |c| c.len_utf8());
                out.push_str(&text[cursor..start + step]);
                cursor = start + step;
            }
        } else {
            out.push_str(&text[cursor..]);
            break;
        }
    }

    out
}

fn builtin_tech_replacements() -> &'static Vec<(String, String)> {
    static RULES: OnceLock<Vec<(String, String)>> = OnceLock::new();
    RULES.get_or_init(|| {
        let mut pairs: Vec<(String, String)> = [
            ("ভিজ্যুয়াল স্টুডিও কোড", "VS Code"),
            ("অ্যান্টি গ্র্যাভিটি", "Antigravity"),
            ("এন্টি গ্র্যাভিটি", "Antigravity"),
            ("অ্যান্টিগ্র্যাভিটি", "Antigravity"),
            ("এন্টিগ্র্যাভিটি", "Antigravity"),
            ("এ পি আই কি", "API Key"),
            ("এ পি আই কী", "API Key"),
            ("এপিআই কি", "API Key"),
            ("এপিআই কী", "API Key"),
            ("ভি এস কোড", "VS Code"),
            ("ভিএস কোড", "VS Code"),
            ("ভিএসকোড", "VS Code"),
            ("এন জি রক", "ngrok"),
            ("এনজি রক", "ngrok"),
            ("এনজিরক", "ngrok"),
            ("গিট হাব", "GitHub"),
            ("গিটহাব", "GitHub"),
            ("গিট ল্যাব", "GitLab"),
            ("গিটল্যাব", "GitLab"),
            ("লোকাল হোস্ট", "localhost"),
            ("লোকালহোস্ট", "localhost"),
            ("জাভা স্ক্রিপ্ট", "JavaScript"),
            ("জাভাস্ক্রিপ্ট", "JavaScript"),
            ("টাইপ স্ক্রিপ্ট", "TypeScript"),
            ("টাইপস্ক্রিপ্ট", "TypeScript"),
            ("নোড জে এস", "Node.js"),
            ("নোড জেএস", "Node.js"),
            ("নেক্সট জে এস", "Next.js"),
            ("নেক্সট জেএস", "Next.js"),
            ("ওয়েব সকেট", "WebSocket"),
            ("ওয়েবসকেট", "WebSocket"),
            ("ওয়েব স্পিচ", "WebSpeech"),
            ("ওয়েবস্পিচ", "WebSpeech"),
            ("ওয়েব ভিউ", "WebView"),
            ("ওয়েবভিউ", "WebView"),
            ("চ্যাট জিপিটি", "ChatGPT"),
            ("চ্যাটজিপিটি", "ChatGPT"),
            ("এইচ টি এম এল", "HTML"),
            ("এইচটিএমএল", "HTML"),
            ("সি এস এস", "CSS"),
            ("সিএসএস", "CSS"),
            ("ইউ আর এল", "URL"),
            ("ইউআরএল", "URL"),
            ("এ পি আই", "API"),
            ("এপিআই", "API"),
            ("ইউ টিউব", "YouTube"),
            ("ইউটিউব", "YouTube"),
            ("হোয়াটস অ্যাপ", "WhatsApp"),
            ("হোয়াটসঅ্যাপ", "WhatsApp"),
            ("টেলিগ্রাম", "Telegram"),
            ("ডিসকর্ড", "Discord"),
            ("ফায়ারবেস", "Firebase"),
            ("সুপাবেস", "Supabase"),
            ("অ্যান্ড্রয়েড", "Android"),
            ("এন্ড্রয়েড", "Android"),
            ("উইন্ডোজ", "Windows"),
            ("লিনাক্স", "Linux"),
            ("পাইথন", "Python"),
            ("টাউরি", "Tauri"),
            ("তাউরি", "Tauri"),
            ("ডকার", "Docker"),
            ("ক্রোম", "Chrome"),
            ("জেমিনি", "Gemini"),
            ("গ্রক", "Groq"),
            ("ক্লড", "Claude"),
        ]
        .into_iter()
        .map(|(from, to)| (normalize_bangla_nfc_core(from), to.to_string()))
        .collect();

        // Match longest phrases first so e.g. "এপিআই কি" runs before "এপিআই"
        pairs.sort_by(|a, b| b.0.chars().count().cmp(&a.0.chars().count()));
        pairs
    })
}

/// Replace unambiguously spoken Bangla-transliterated tech/brand terms with canonical English spelling.
/// Designed to run before user `custom_dictionary` replacements so user overrides always win.
pub fn normalize_tech_terms(text: &str, enabled: bool) -> String {
    let mut out = normalize_bangla_nfc_core(text);
    if !enabled || out.is_empty() {
        return out;
    }
    for (from, to) in builtin_tech_replacements() {
        if out.contains(from.as_str()) {
            out = replace_whole_phrase(&out, from, to);
        }
    }
    out
}

/// Apply explicit `wrong => right` rules from the user's custom dictionary safely at word boundaries.
pub fn apply_custom_replacements(text: &str, raw_dict: &str) -> String {
    let mut out = normalize_bangla_nfc_core(text);
    if out.is_empty() || raw_dict.trim().is_empty() {
        return out;
    }
    let dict = parse_custom_dictionary(raw_dict);
    for (from, to) in &dict.replacements {
        out = replace_whole_phrase(&out, from, to);
    }
    out
}

/// Parse user-defined voice macros (`trigger => expansion`, supports `\n` for multi-line snippets).
pub fn parse_voice_macros(raw: &str) -> Vec<(String, String)> {
    let mut macros: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let split_pair = line
            .split_once("=>")
            .or_else(|| line.split_once("->"))
            .or_else(|| line.split_once('='));

        if let Some((lhs, rhs)) = split_pair {
            let trigger = normalize_bangla_nfc_core(lhs.trim())
                .trim_matches(|c: char| matches!(c, '।' | '.' | '?' | '!' | ',' | ':' | ';'))
                .trim()
                .to_lowercase();
            let expansion = normalize_bangla_nfc_core(rhs.trim()).replace("\\n", "\n");
            if !trigger.is_empty() && !expansion.is_empty() && seen.insert(trigger.clone()) {
                macros.push((trigger, expansion));
            }
        }
    }

    macros
}

/// Expand a spoken utterance into its saved macro/snippet if it matches a configured trigger.
/// Strips trailing punctuation and optional spoken prefixes (`ম্যাক্রো `, `স্নিপেট `, `macro `, `snippet `).
pub fn expand_voice_macros(text: &str, raw_macros: &str) -> (String, bool) {
    if text.trim().is_empty() || raw_macros.trim().is_empty() {
        return (text.to_string(), false);
    }
    let macros = parse_voice_macros(raw_macros);
    if macros.is_empty() {
        return (text.to_string(), false);
    }

    let normalized = normalize_bangla_nfc_core(text.trim())
        .trim_matches(|c: char| matches!(c, '।' | '.' | '?' | '!' | ',' | ':' | ';'))
        .trim()
        .to_lowercase();

    let mut candidates = vec![normalized.as_str()];
    for prefix in ["ম্যাক্রো ", "স্নিপেট ", "macro ", "snippet "] {
        let norm_prefix = normalize_bangla_nfc_core(prefix);
        if let Some(rest) = normalized.strip_prefix(norm_prefix.as_str()) {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                // Compare stripped candidate inline below
                if let Some((_, exp)) = macros.iter().find(|(t, _)| t == trimmed) {
                    return (exp.clone(), true);
                }
            }
        }
    }

    for cand in candidates.drain(..) {
        if let Some((_, exp)) = macros.iter().find(|(t, _)| t == cand) {
            return (exp.clone(), true);
        }
    }

    (text.to_string(), false)
}

/// Apply light app-context formatting adjustments (e.g., strip stray trailing Bangla dari in code editors).
pub fn postprocess_for_app_tone(text: &str, tone: &str) -> String {
    let trimmed = text.trim();
    if tone != "code" || trimmed.is_empty() {
        return trimmed.to_string();
    }
    if let Some(without_dari) = trimmed.strip_suffix('।') {
        let ascii_chars = without_dari
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/' | '.' | '(' | ')'))
            .count();
        let total_alpha = without_dari.chars().filter(|c| c.is_alphanumeric()).count().max(1);
        if ascii_chars * 2 >= total_alpha {
            return without_dari.trim_end().to_string();
        }
    }
    trimmed.to_string()
}

fn re_space_before_all() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[ \t]+([।,?!;:.])").expect("valid regex"))
}

fn re_space_before_llm() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[ \t]+([।,?!;:])").expect("valid regex"))
}

fn re_newline() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[ \t]*\n[ \t]*").expect("valid regex"))
}

fn re_multi_space() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[ \t]{2,}").expect("valid regex"))
}

fn is_digit_char(c: char) -> bool {
    c.is_ascii_digit() || ('\u{09E6}'..='\u{09EF}').contains(&c)
}

fn fix_space_after_punct(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev: Option<char> = None;
    let mut iter = text.char_indices().peekable();

    while let Some((idx, c)) = iter.next() {
        out.push(c);
        if matches!(c, '।' | ',' | '?' | '!' | ';' | ':') {
            if let Some(&(next_idx, next_c)) = iter.peek() {
                let is_boundary = next_c.is_whitespace()
                    || matches!(
                        next_c,
                        '।' | ',' | '?' | '!' | ';' | ':' | '.' | '"' | '\'' | '”' | '’' | ')' | ']' | '}'
                    );
                let is_numeric_sep = matches!(c, ',' | ':')
                    && prev.map_or(false, is_digit_char)
                    && is_digit_char(next_c);
                let is_url_scheme = c == ':' && text[next_idx..].starts_with("//");
                if !is_boundary && !is_numeric_sep && !is_url_scheme {
                    out.push(' ');
                }
            }
        }
        let _ = idx;
        prev = Some(c);
    }
    out
}

/// Lightweight cleanup for LLM-polished outputs (preserves intentional wording and newlines).
pub fn normalize_whitespace_only(text: &str) -> String {
    let mut cleaned = normalize_bangla_nfc_core(text.trim());
    if cleaned.is_empty() {
        return cleaned;
    }
    cleaned = re_space_before_llm().replace_all(&cleaned, "$1").to_string();
    cleaned = re_newline().replace_all(&cleaned, "\n").to_string();
    cleaned = re_multi_space().replace_all(&cleaned, " ").to_string();
    cleaned.trim().to_string()
}

/// Remove accidental stutters, filler sounds, and duplicate words/phrases locally.
pub fn clean_spoken_text_local(text: &str, enabled: bool) -> String {
    let cleaned = normalize_bangla_nfc_core(text.trim());
    if !enabled || cleaned.is_empty() {
        return cleaned;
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
    let mut cleaned = normalize_bangla_nfc_core(text.trim());
    if !enabled || cleaned.is_empty() {
        return cleaned;
    }

    if language.starts_with("en") {
        for (re, rep) in en_punct_rules() {
            cleaned = re.replace_all(&cleaned, *rep).to_string();
        }
    } else {
        for (re, rep) in bn_punct_rules() {
            // Repeat replacement in case two keywords appear back-to-back
            loop {
                let next = re.replace_all(&cleaned, *rep).to_string();
                if next == cleaned {
                    break;
                }
                cleaned = next;
            }
        }
        if language == "bn-en" {
            for (re, rep) in en_punct_rules() {
                cleaned = re.replace_all(&cleaned, *rep).to_string();
            }
        }
    }

    cleaned = re_space_before_all().replace_all(&cleaned, "$1").to_string();
    cleaned = fix_space_after_punct(&cleaned);
    cleaned = re_newline().replace_all(&cleaned, "\n").to_string();
    cleaned = re_multi_space().replace_all(&cleaned, " ").to_string();

    cleaned.trim().to_string()
}

pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let mut cb = Clipboard::new().map_err(|e| format!("ক্লিপবোর্ড খোলা যায়নি: {e}"))?;
    cb.set_text(text.to_string())
        .map_err(|e| format!("ক্লিপবোর্ডে কপি করা যায়নি: {e}"))?;
    Ok(())
}

/// Decide whether a text payload should use direct Unicode SendInput vs rich-clipboard Ctrl+V.
pub fn should_use_direct_unicode(text: &str, typing_mode: &str) -> bool {
    match typing_mode {
        "unicode" => true,
        "clipboard" => false,
        _ => text.chars().count() <= 160 && !text.contains('\n'),
    }
}

/// Safely type or paste Unicode text into the active window.
/// - `"unicode"` (or short single-line in `"smart"`): uses direct `SendInput(KEYEVENTF_UNICODE)` without touching clipboard.
/// - `"clipboard"` (or long/multi-line in `"smart"`): snapshots ALL rich clipboard formats (images, files, HTML, RTF, text),
///   pastes via `Ctrl+V`, and restores the full snapshot afterwards.
pub fn type_text_system_wide(
    text: &str,
    typing_mode: &str,
    append_space: bool,
    paste_delay_ms: u64,
) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }

    let mut payload = text.to_string();
    if append_space && !payload.ends_with(['\n', ' ']) {
        payload.push(' ');
    }

    if should_use_direct_unicode(&payload, typing_mode) {
        if send_unicode_text(&payload).is_ok() {
            return Ok(());
        }
        // Fall through to rich-clipboard paste if SendInput was rejected (e.g., UIPI)
    }

    let rich_snapshot = snapshot_rich_clipboard();
    let fallback_text = if rich_snapshot.is_none() {
        Clipboard::new().ok().and_then(|mut c| c.get_text().ok())
    } else {
        None
    };

    if let Err(_) = set_clipboard_unicode_text(&payload) {
        let mut cb = Clipboard::new().map_err(|e| format!("ক্লিপবোর্ড অ্যাক্সেস করা যায়নি: {e}"))?;
        cb.set_text(payload)
            .map_err(|e| format!("ক্লিপবোর্ড সেট করা যায়নি: {e}"))?;
    }

    thread::sleep(Duration::from_millis(45));
    send_ctrl_v();

    let restore_wait = paste_delay_ms.clamp(60, 500);
    thread::sleep(Duration::from_millis(restore_wait));

    if let Some(snap) = rich_snapshot {
        restore_rich_clipboard(snap);
    } else if let Some(old) = fallback_text {
        if let Ok(mut cb) = Clipboard::new() {
            let _ = cb.set_text(old);
        }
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
            normalize_bangla_nfc("আমি বাংলায় গান গাই। তুমি কেমন আছো?")
        );
        assert_eq!(
            apply_smart_punctuation("Hello comma world full stop", "en-US", true),
            "Hello, world."
        );
    }

    #[test]
    fn test_bangla_nfc_and_reduplication_variants() {
        assert_eq!(normalize_bangla_nfc("দাঁড়ি"), normalize_bangla_nfc("দাঁড়ি"));
        assert_eq!(normalize_bangla_nfc("বড়"), normalize_bangla_nfc("বড়"));
        assert_eq!(normalize_bangla_nfc("ক\u{09C7}\u{09BE}"), "কো");
        assert_eq!(normalize_bangla_nfc("ক\u{09C7}\u{09D7}"), "কৌ");
        assert_eq!(normalize_bangla_nfc("\u{FEFF}অ\u{09BE}ম"), "আম");
        assert_eq!(
            clean_spoken_text_local("বড় বড় কাজ করতে হবে", true),
            normalize_bangla_nfc("বড় বড় কাজ করতে হবে")
        );
    }

    #[test]
    fn test_punctuation_preserves_numbers_urls_and_llm_newlines() {
        assert_eq!(
            apply_smart_punctuation("সময় ১০:৩০ এবং দাম 1,000 টাকা। https://example.com সত্যি?!", "bn-BD", true),
            "সময় ১০:৩০ এবং দাম 1,000 টাকা। https://example.com সত্যি?!"
        );
        assert_eq!(
            normalize_whitespace_only("প্রথম লাইন   ।\n\nদ্বিতীয়   লাইন"),
            "প্রথম লাইন।\n\nদ্বিতীয় লাইন"
        );
    }

    #[test]
    fn test_custom_dictionary_parse_and_replace() {
        let raw = "সিলেট, চট্টগ্রাম\nচট্টগ্রম => চট্টগ্রাম\nতাউরি -> Tauri\ngroq = Groq\n# comment\n";
        let hint = format_dictionary_hint(raw, 10);
        assert!(hint.contains("সিলেট"));
        assert!(hint.contains("চট্টগ্রাম"));
        assert!(hint.contains("Tauri"));
        assert!(hint.contains("Groq"));

        let fixed = apply_custom_replacements("আমি চট্টগ্রম থেকে তাউরি আর groq দিয়ে কাজ করছি।", raw);
        assert_eq!(fixed, normalize_bangla_nfc("আমি চট্টগ্রাম থেকে Tauri আর Groq দিয়ে কাজ করছি।"));

        // Must not break inside unrelated English words
        let partial = apply_custom_replacements("mygroqtest works", "groq => Groq");
        assert_eq!(partial, "mygroqtest works");
    }

    #[test]
    fn test_bilingual_and_banglish_punctuation() {
        assert_eq!(
            apply_smart_punctuation("আজকে meeting আছে ফুল স্টপ নিউ লাইন ok question mark", "bn-en", true),
            "আজকে meeting আছে।\nok?"
        );
        assert_eq!(
            apply_smart_punctuation("প্রথম বাক্য দাঁড়ি নতুন লাইন দ্বিতীয় বাক্য", "bn-BD", true),
            normalize_bangla_nfc("প্রথম বাক্য।\nদ্বিতীয় বাক্য")
        );
    }

    #[test]
    fn test_typing_mode_routing() {
        assert!(should_use_direct_unicode("আমি ভালো আছি। ", "smart"));
        assert!(!should_use_direct_unicode("প্রথম লাইন\nদ্বিতীয় লাইন", "smart"));
        assert!(!should_use_direct_unicode(&"ক".repeat(200), "smart"));
        assert!(should_use_direct_unicode(&"ক".repeat(300), "unicode"));
        assert!(!should_use_direct_unicode("হ্যালো", "clipboard"));
    }

    #[test]
    fn test_voice_macros_and_code_tone_postprocess() {
        let macros = "আমার ঠিকানা => ধানমন্ডি, ঢাকা, বাংলাদেশ\nধন্যবাদ সিগনেচার -> ধন্যবাদান্তে,\\nকরিম\nmy email = test@example.com";
        let (exp1, hit1) = expand_voice_macros("আমার ঠিকানা।", macros);
        assert!(hit1);
        assert_eq!(exp1, normalize_bangla_nfc("ধানমন্ডি, ঢাকা, বাংলাদেশ"));

        let (exp2, hit2) = expand_voice_macros("ম্যাক্রো ধন্যবাদ সিগনেচার", macros);
        assert!(hit2);
        assert_eq!(exp2, "ধন্যবাদান্তে,\nকরিম");

        let (exp3, hit3) = expand_voice_macros("My Email!", macros);
        assert!(hit3);
        assert_eq!(exp3, "test@example.com");

        let (exp4, hit4) = expand_voice_macros("সাধারণ বাক্য।", macros);
        assert!(!hit4);
        assert_eq!(exp4, "সাধারণ বাক্য।");

        assert_eq!(postprocess_for_app_tone("git status।", "code"), "git status");
        assert_eq!(
            postprocess_for_app_tone("আমি এখন কোড লিখছি।", "code"),
            "আমি এখন কোড লিখছি।"
        );
    }

    #[test]
    fn test_builtin_tech_term_fixes_and_dict_override() {
        let fixed = normalize_tech_terms(
            "আমি এনজি রক আর গিটহাব দিয়ে ভিএস কোড থেকে এপিআই কি টেস্ট করছি।",
            true,
        );
        assert_eq!(
            fixed,
            normalize_bangla_nfc("আমি ngrok আর GitHub দিয়ে VS Code থেকে API Key টেস্ট করছি।")
        );

        let disabled = normalize_tech_terms("এনজি রক আর গিটহাব", false);
        assert_eq!(disabled, normalize_bangla_nfc("এনজি রক আর গিটহাব"));

        // User custom dictionary must override built-in rule when applied afterwards
        let user_override = apply_custom_replacements(
            &normalize_tech_terms("আমি গিটহাব ব্যবহার করি।", true),
            "GitHub => গিটহাব",
        );
        assert_eq!(user_override, normalize_bangla_nfc("আমি গিটহাব ব্যবহার করি।"));
    }
}
