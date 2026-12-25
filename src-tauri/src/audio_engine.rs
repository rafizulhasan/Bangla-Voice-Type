use std::cell::RefCell;
use std::collections::HashSet;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use flacenc::component::BitRepr;
use flacenc::error::Verify;
use reqwest::multipart::{Form, Part};
use rustfft::num_complex::Complex;
use rustfft::FftPlanner;
use serde::Serialize;
use tauri::{AppHandle, Emitter};

pub const TARGET_SAMPLE_RATE: u32 = 16_000;
pub const BAR_COUNT: usize = 24;
const SOFT_MAX_CONTINUOUS_PHRASE_SECS: f32 = 20.0;
const HARD_MAX_CONTINUOUS_PHRASE_SECS: f32 = 30.0;

thread_local! {
    static FFT_PLANNER: RefCell<FftPlanner<f32>> = RefCell::new(FftPlanner::new());
}

pub(crate) fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .pool_max_idle_per_host(4)
            .tcp_keepalive(Some(Duration::from_secs(60)))
            .timeout(Duration::from_secs(25))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

pub(crate) fn shared_runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("Failed to create shared async runtime")
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct TranscriptionPayload {
    pub text: String,
    pub language: String,
    pub is_chunk: bool,
    pub llm_cleaned: bool,
    pub engine_used: String,
    pub fallback_from: Option<String>,
    pub is_rewrite: bool,
    pub translated: bool,
    pub app_tone: String,
}

#[derive(Debug, Clone)]
pub struct TranscribeOutput {
    pub text: Option<String>,
    pub llm_cleaned: bool,
    pub engine_used: String,
    pub fallback_from: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TranscribeContext<'a> {
    pub custom_dictionary: &'a str,
    pub prev_context: Option<&'a str>,
    pub app_tone: &'a str,
    pub translate_to_english: bool,
}

fn tone_prompt_guidance(tone: &str, english: bool) -> &'static str {
    if english {
        match tone {
            "casual" => "\nActive app tone: Casual chat/messaging — keep wording relaxed, natural, and concise.",
            "formal" => "\nActive app tone: Formal document/email — use polished, professional wording and clean paragraph structure.",
            "code" => "\nActive app tone: Code editor/terminal — preserve technical terms, symbols, and commands accurately; avoid unnecessary prose filler.",
            _ => "",
        }
    } else {
        match tone {
            "casual" => "\nসক্রিয় অ্যাপের ধরন: চ্যাট/মেসেঞ্জার — স্বাভাবিক, সহজ ও বন্ধুসুলভ কথ্য চলিত বাংলা ব্যবহার করো।",
            "formal" => "\nসক্রিয় অ্যাপের ধরন: অফিসিয়াল ডকুমেন্ট/ইমেইল — মার্জিত, প্রমিত ও পেশাদার বাংলা ব্যবহার করো এবং অনুচ্ছেদ সুন্দরভাবে সাজাও।",
            "code" => "\nসক্রিয় অ্যাপের ধরন: কোড এডিটর/টার্মিনাল — ইংরেজি টেকনিক্যাল শব্দ, কমান্ড ও কোড টার্ম হুবহু ইংরেজিতে রাখো এবং ছোট ইংরেজি কমান্ডের শেষে অপ্রয়োজনীয় দাঁড়ি (।) বসাবে না।",
            _ => "",
        }
    }
}

pub fn engine_display_name(engine: &str) -> &'static str {
    match engine {
        "webspeech" => "Live WebSpeech",
        "groq" => "Groq Whisper",
        "gemini" => "Gemini AI",
        _ => "Google Free",
    }
}

pub fn build_engine_chain(
    primary: &str,
    groq_key: &str,
    gemini_key: &str,
    auto_fallback: bool,
) -> Vec<&'static str> {
    let has_groq = !groq_key.trim().is_empty();
    let has_gemini = !gemini_key.trim().is_empty();

    // WebSpeech is handled via the Chrome helper bridge; when falling back to mic-capture
    // engines, prefer Groq Whisper (if key exists) -> Google Free -> Gemini AI.
    if primary == "webspeech" {
        let mut fb = Vec::new();
        if has_groq {
            fb.push("groq");
        }
        fb.push("google");
        if has_gemini {
            fb.push("gemini");
        }
        return fb;
    }

    let primary_norm = match primary {
        "groq" => "groq",
        "gemini" => "gemini",
        _ => "google",
    };
    let mut chain = vec![primary_norm];
    if !auto_fallback {
        return chain;
    }

    let candidates: &[&str] = match primary_norm {
        "gemini" => &["groq", "google"],
        "groq" => &["gemini", "google"],
        _ => &["gemini", "groq"],
    };

    for &cand in candidates {
        let usable = match cand {
            "groq" => has_groq,
            "gemini" => has_gemini,
            _ => true,
        };
        if usable && !chain.contains(&cand) {
            chain.push(cand);
        }
    }
    chain
}

pub fn update_context_tail(existing: &str, next_chunk: &str, max_chars: usize) -> String {
    let chunk = next_chunk.trim();
    if chunk.is_empty() {
        return existing.trim().to_string();
    }
    let combined = if existing.trim().is_empty() {
        chunk.to_string()
    } else {
        format!("{} {}", existing.trim(), chunk)
    };
    let char_count = combined.chars().count();
    if char_count <= max_chars {
        return combined;
    }
    let skip = char_count - max_chars;
    let tail: String = combined.chars().skip(skip).collect();
    // Trim partial leading word cleanly if a space exists early in the tail
    if let Some(pos) = tail.find(' ') {
        if pos < tail.len() / 2 {
            return tail[pos + 1..].trim().to_string();
        }
    }
    tail.trim().to_string()
}

fn build_whisper_prompt(lang: &str, dict_hint: &str, prev_context: Option<&str>) -> String {
    let mut parts: Vec<String> = Vec::new();
    let base = match lang {
        "bn-en" => "বাংলাদেশের প্রমিত বাংলা ও ইংরেজি মেশানো কথা স্পষ্টভাবে লিখুন। যেমন: আজকের meeting-এর PDF report আর database update পাঠিয়ে দিচ্ছি।",
        "bn-IN" => "প্রমিত বাংলায় স্পষ্টভাবে লিখুন। যেমন: আমি বাংলায় কথা বলছি।",
        l if l.starts_with("en") => "Transcribe clearly in natural English.",
        _ => "বাংলাদেশের প্রমিত বাংলায় স্পষ্টভাবে লিখুন। যেমন: আমি আজকে অফিসে যাচ্ছি, পানি খেয়ে কাজ শুরু করব।",
    };
    parts.push(base.to_string());

    if !dict_hint.is_empty() {
        parts.push(format!("বিশেষ শব্দ: {dict_hint}"));
    }
    if let Some(ctx) = prev_context.map(str::trim).filter(|s| !s.is_empty()) {
        let short_ctx = update_context_tail("", ctx, 90);
        parts.push(short_ctx);
    }
    parts.join(" ")
}

fn build_groq_polish_prompt(
    lang: &str,
    dict_hint: &str,
    prev_context: Option<&str>,
    app_tone: &str,
    translate_to_english: bool,
) -> String {
    let english_out = translate_to_english || lang.starts_with("en");
    let mut prompt = if translate_to_english {
        "You are a Bangla-to-English voice translation assistant. Translate the spoken Bangla (or Bangla-English) \
         input into clean, natural, idiomatic English. Resolve stutters, repetitions, and spoken self-corrections \
         (keep only the speaker's final intended meaning). Add clean punctuation. \
         Output ONLY the final English text with zero quotes or explanation."
            .to_string()
    } else if lang.starts_with("en") {
        "You are a speech-to-text cleanup assistant. Remove stutters, accidental repetitions, \
         filler sounds, and spoken self-corrections while preserving the speaker's exact intent and tone. \
         Add clean punctuation.\n\
         Self-correction example:\n\
         Input: Send the report on Monday, no wait, Tuesday morning\n\
         Output: Send the report on Tuesday morning.\n\
         Output ONLY the final cleaned text with zero quotes or explanation."
            .to_string()
    } else if lang == "bn-en" {
        "তুমি একজন বাংলা ও ইংরেজি (Bilingual) স্পিচ-টু-টেক্সট ক্লিনআপ অ্যাসিস্ট্যান্ট।\n\
         নিয়মাবলি:\n\
         ১) বাংলা অংশ বাংলাদেশের স্বাভাবিক প্রমিত চলিত বাংলায় লেখো (পানি, হলো, ভালো; সাধু-চলিত মিশ্রণ নয়; সঠিক কি/কী)।\n\
         ২) কথার ভেতর ইংরেজি বা টেকনিক্যাল শব্দ (যেমন: meeting, PDF, database, update, project, Tauri) ইংরেজি হরফেই স্বাভাবিকভাবে রাখো।\n\
         ৩) বক্তা কথা বলার মাঝে মত বদলালে বা সংশোধন করলে (সেল্ফ-কারেকশন) বাতিল অংশ বাদ দিয়ে শুধু চূড়ান্ত মনের ভাবটুকু লেখো।\n\
         ৪) অপ্রয়োজনীয় জড়তা ও পুনরাবৃত্তি বাদ দাও, কিন্তু অর্থবহ বাংলা দ্বিরুক্তি (যেমন: ধীরে ধীরে, ভালো ভালো, বারবার) অক্ষত রাখো।\n\
         ৫) সঠিক দাঁড়ি (।), কমা (,) ও প্রশ্নবোধক চিহ্ন (?) দাও।\n\
         উদাহরণ:\n\
         ইনপুট: কালকে সকালে না না বিকেল চারটায় meeting-এর PDF ফাইলটা ইমরানকে সরি করিমকে পাঠাও\n\
         আউটপুট: কালকে বিকেল ৪টায় meeting-এর PDF ফাইলটা করিমকে পাঠাও।\n\
         শুধুমাত্র চূড়ান্ত লেখাটি দাও—কোনো ভূমিকা, কোটেশন বা ব্যাখ্যা লিখবে না।"
            .to_string()
    } else if lang == "bn-IN" {
        "তুমি একজন বাংলা স্পিচ-টু-টেক্সট ক্লিনআপ অ্যাসিস্ট্যান্ট।\n\
         নিয়মাবলি:\n\
         ১) স্বাভাবিক ও শুদ্ধ চলিত বাংলায় গুছিয়ে লেখো এবং প্রয়োজনীয় দাঁড়ি (।), কমা (,) ও প্রশ্নবোধক চিহ্ন (?) দাও।\n\
         ২) বক্তা কথার মাঝে নিজেকে সংশোধন করলে (যেমন: 'সকাল ১০টায়, না না বিকেল ৪টায়') বাতিল অংশ বাদ দিয়ে শুধু চূড়ান্ত অর্থটি লেখো।\n\
         ৩) অপ্রয়োজনীয় পুনরাবৃত্তি ও জড়তা বাদ দাও, তবে অর্থবহ দ্বিরুক্তি (ধীরে ধীরে, ভালো ভালো) অক্ষত রাখো। ইংরেজি শব্দ বললে স্বাভাবিকভাবে রাখো।\n\
         শুধুমাত্র চূড়ান্ত লেখাটি দাও—কোনো ভূমিকা বা কোটেশন লিখবে না।"
            .to_string()
    } else {
        "তুমি একজন বাংলাদেশের বাংলা স্পিচ-টু-টেক্সট ক্লিনআপ অ্যাসিস্ট্যান্ট।\n\
         নিয়মাবলি:\n\
         ১) বাংলাদেশের স্বাভাবিক ও শুদ্ধ প্রমিত চলিত বাংলায় লেখো (যেমন: পানি, গোসল, হলো, ভালো; সাধু-চলিত মিশ্রণ এড়িয়ে; সঠিক 'কি' বনাম 'কী' ব্যবহার করে)।\n\
         ২) বক্তা কথার মাঝে মত বদলালে বা ভুল শুধরে নিলে (সেল্ফ-কারেকশন) বাতিল অংশ বাদ দিয়ে শুধু চূড়ান্ত মনের ভাবটুকু লেখো।\n\
         ৩) অপ্রয়োজনীয় পুনরাবৃত্তি ও জড়তা বাদ দাও, তবে অর্থবহ বাংলা দ্বিরুক্তি (ধীরে ধীরে, ভালো ভালো, রোজ রোজ) অক্ষত রাখো। ইংরেজি শব্দ স্বাভাবিকভাবে রাখো।\n\
         ৪) সঠিক দাঁড়ি (।), কমা (,) ও প্রশ্নবোধক চিহ্ন (?) বসাও।\n\
         উদাহরণ:\n\
         ইনপুট: কালকে সকালে না না বিকেল চারটায় মিটিং হবে\n\
         আউটপুট: কালকে বিকেল ৪টায় মিটিং হবে।\n\
         ইনপুট: ফাইলটা ইমরানকে সরি করিমকে পাঠিয়ে দাও\n\
         আউটপুট: ফাইলটা করিমকে পাঠিয়ে দাও।\n\
         শুধুমাত্র চূড়ান্ত লেখাটি দাও—কোনো ভূমিকা, কোটেশন বা বাড়তি কথা লিখবে না।"
            .to_string()
    };

    prompt.push_str(tone_prompt_guidance(app_tone, english_out));

    if !dict_hint.is_empty() {
        if english_out {
            prompt.push_str(&format!(
                "\nCustom glossary (prefer these exact spellings if mentioned): {dict_hint}"
            ));
        } else {
            prompt.push_str(&format!(
                "\nব্যক্তিগত অভিধান (এই নাম বা শব্দগুলো বলা হলে ঠিক এই বানানেই লেখো): {dict_hint}"
            ));
        }
    }

    if let Some(ctx) = prev_context.map(str::trim).filter(|s| !s.is_empty()) {
        if english_out {
            prompt.push_str(&format!(
                "\nPrevious context (for continuity only—do NOT repeat it in the output): \"{ctx}\""
            ));
        } else {
            prompt.push_str(&format!(
                "\nপূর্ববর্তী বাক্যের প্রসঙ্গ (শুধু ধারাবাহিকতা ও সম্বোধন বোঝার জন্য—আউটপুটে এটি পুনরাবৃত্তি করবে না): \"{ctx}\""
            ));
        }
    }

    prompt
}

fn build_gemini_instruction(
    lang: &str,
    smart_cleanup: bool,
    dict_hint: &str,
    prev_context: Option<&str>,
    app_tone: &str,
    translate_to_english: bool,
) -> String {
    let english_out = translate_to_english || lang.starts_with("en");
    let mut instruction = if translate_to_english {
        "Listen to the spoken audio (which may be Bangla or Bangla-English) and translate the speaker's true \
         meaning into clean, natural, idiomatic English. Remove stutters, filler sounds, and spoken self-corrections \
         (keep only the final intended message). Add clean punctuation. \
         Output ONLY the final English translation with no quotes or explanation. If there is no intelligible speech, output nothing."
            .to_string()
    } else if lang.starts_with("en") {
        if smart_cleanup {
            "Listen to the audio and produce clean, natural written English: remove stutters, \
             accidental repetitions, filler sounds, and spoken self-corrections (e.g., 'Monday, no wait, Tuesday' -> 'Tuesday') \
             while preserving the speaker's exact intent and tone. Add clean punctuation. \
             Output ONLY the final text with no quotes or explanation. If there is no intelligible speech, output nothing."
                .to_string()
        } else {
            "Transcribe the spoken audio accurately in natural English with clean punctuation. \
             Output ONLY the transcribed text with no quotes, markdown, or explanation. \
             If there is no intelligible speech, output nothing."
                .to_string()
        }
    } else if lang == "bn-en" {
        if smart_cleanup {
            "অডিওটি শুনে বাংলা ও ইংরেজি মেশানো (Bilingual) কথা নিখুঁতভাবে গুছিয়ে লেখো।\n\
             ১) বাংলা অংশ বাংলাদেশের স্বাভাবিক প্রমিত চলিত বাংলায় লেখো (সঠিক কি/কী, দাঁড়ি, কমা ও প্রশ্নবোধক চিহ্নসহ)।\n\
             ২) ইংরেজি বা টেকনিক্যাল শব্দগুলো (যেমন: meeting, PDF, database, update, Tauri) ইংরেজি হরফেই রাখো।\n\
             ৩) বক্তা কথার মাঝে নিজেকে সংশোধন করলে (যেমন: 'সকালে... না না, বিকেল ৪টায়') বাতিল অংশ বাদ দিয়ে শুধু চূড়ান্ত অর্থটি লেখো।\n\
             ৪) অপ্রয়োজনীয় জড়তা বাদ দাও, তবে অর্থবহ বাংলা দ্বিরুক্তি (ধীরে ধীরে, ভালো ভালো) অক্ষত রাখো।\n\
             শুধুমাত্র চূড়ান্ত লেখাটি দাও—কোনো ভূমিকা, কোটেশন বা বাড়তি কথা লিখবে না। স্পষ্ট কথা না থাকলে ফাঁকা আউটপুট দাও।"
                .to_string()
        } else {
            "অডিওতে বলা বাংলা ও ইংরেজি মেশানো কথা নিখুঁতভাবে ট্রান্সক্রাইব করো। \
             বাংলা অংশ শুদ্ধ বাংলা হরফে এবং ইংরেজি শব্দগুলো ইংরেজি হরফে লেখো (সঠিক দাঁড়ি, কমা, প্রশ্নবোধক চিহ্নসহ)। \
             শুধুমাত্র ট্রান্সক্রাইব করা লেখাটি দাও—কোনো ভূমিকা বা কোটেশন লিখবে না। স্পষ্ট কথা না থাকলে ফাঁকা আউটপুট দাও।"
                .to_string()
        }
    } else if lang == "bn-IN" {
        if smart_cleanup {
            "অডিওটি শুনে স্বাভাবিক ও শুদ্ধ চলিত বাংলা হরফে নিখুঁতভাবে গুছিয়ে লেখো। \
             অপ্রয়োজনীয় পুনরাবৃত্তি, জড়তা এবং কথার মাঝে ভুল করে বলে পরে সংশোধন করা অংশ বাদ দিয়ে বক্তার চূড়ান্ত মূল বার্তাটি \
             (সঠিক দাঁড়ি, কমা, প্রশ্নবোধক চিহ্নসহ) লেখো। অর্থবহ দ্বিরুক্তি (ধীরে ধীরে, ভালো ভালো) ও ইংরেজি শব্দ স্বাভাবিকভাবে রাখো। \
             শুধুমাত্র চূড়ান্ত লেখাটি দাও—কোনো ভূমিকা বা কোটেশন লিখবে না। স্পষ্ট কথা না থাকলে ফাঁকা আউটপুট দাও।"
                .to_string()
        } else {
            "অডিওতে বলা কথাটি স্বাভাবিক ও শুদ্ধ বাংলা হরফে নিখুঁতভাবে ট্রান্সক্রাইব করো \
             (প্রয়োজনীয় দাঁড়ি, কমা, প্রশ্নবোধক চিহ্নসহ)। কেউ ইংরেজি শব্দ বললে সেটি স্বাভাবিকভাবে রাখো। \
             শুধুমাত্র ট্রান্সক্রাইব করা লেখাটি দাও—কোনো ভূমিকা বা কোটেশন লিখবে না। স্পষ্ট কথা না থাকলে ফাঁকা আউটপুট দাও।"
                .to_string()
        }
    } else if smart_cleanup {
        "অডিওটি শুনে বাংলাদেশের স্বাভাবিক ও শুদ্ধ প্রমিত চলিত বাংলা হরফে নিখুঁতভাবে গুছিয়ে লেখো।\n\
         ১) বাংলাদেশের স্বাভাবিক শব্দরীতি (যেমন: পানি, গোসল, হলো, ভালো), সঠিক 'কি' বনাম 'কী', এবং সাধু-চলিত মিশ্রণমুক্ত ভাষা রাখো।\n\
         ২) বক্তা কথার মাঝে মত বদলালে বা ভুল শুধরে নিলে (যেমন: 'কালকে সকালে... না না, বিকেল ৪টায় মিটিং' → 'কালকে বিকেল ৪টায় মিটিং।'; \
         'ইমরানকে— সরি, করিমকে পাঠাও' → 'করিমকে পাঠাও।') বাতিল অংশ বাদ দিয়ে শুধু চূড়ান্ত মনের ভাবটুকু লেখো।\n\
         ৩) অপ্রয়োজনীয় পুনরাবৃত্তি ও মুখের জড়তা বাদ দাও, কিন্তু অর্থবহ দ্বিরুক্তি (ধীরে ধীরে, ভালো ভালো) এবং ইংরেজি শব্দ স্বাভাবিকভাবে রাখো।\n\
         ৪) সঠিক দাঁড়ি (।), কমা (,) ও প্রশ্নবোধক চিহ্ন (?) দাও।\n\
         শুধুমাত্র চূড়ান্ত লেখাটি দাও—কোনো ভূমিকা, কোটেশন বা বাড়তি কথা লিখবে না। কোনো স্পষ্ট কথা না থাকলে ফাঁকা আউটপুট দাও।"
            .to_string()
    } else {
        "অডিওতে বলা কথাটি বাংলাদেশের স্বাভাবিক ও শুদ্ধ বাংলা হরফে নিখুঁতভাবে ট্রান্সক্রাইব করো \
         (প্রয়োজনীয় দাঁড়ি, কমা, প্রশ্নবোধক চিহ্নসহ)। কেউ ইংরেজি শব্দ বললে সেটি স্বাভাবিকভাবে রাখো। \
         শুধুমাত্র ট্রান্সক্রাইব করা লেখাটি দাও—কোনো ভূমিকা, কোটেশন বা বাড়তি কথা লিখবে না। \
         কোনো স্পষ্ট কথা না থাকলে ফাঁকা আউটপুট দাও।"
            .to_string()
    };

    instruction.push_str(tone_prompt_guidance(app_tone, english_out));

    if !dict_hint.is_empty() {
        if english_out {
            instruction.push_str(&format!(
                "\nCustom glossary (prefer these exact spellings if spoken): {dict_hint}"
            ));
        } else {
            instruction.push_str(&format!(
                "\nব্যক্তিগত অভিধান (এই শব্দ বা নামগুলো বললে ঠিক এই বানানেই লেখো): {dict_hint}"
            ));
        }
    }

    if let Some(ctx) = prev_context.map(str::trim).filter(|s| !s.is_empty()) {
        if english_out {
            instruction.push_str(&format!(
                "\nPrevious context (for continuity only—do NOT repeat it): \"{ctx}\""
            ));
        } else {
            instruction.push_str(&format!(
                "\nপূর্ববর্তী বাক্যের প্রসঙ্গ (শুধু ধারাবাহিকতা বোঝার জন্য—আউটপুটে এটি পুনরাবৃত্তি করবে না): \"{ctx}\""
            ));
        }
    }

    instruction
}

fn build_rewrite_prompt(dict_hint: &str, app_tone: &str) -> String {
    let mut prompt = "তুমি একজন স্মার্ট বাংলা ও ইংরেজি টেক্সট এডিটর অ্যাসিস্ট্যান্ট। \
         ব্যবহারকারী একটি সিলেক্টেড টেক্সট এবং ভয়েস নির্দেশনা (যেমন: ফরমাল করো, বানান ঠিক করো, সংক্ষেপ করো, বুলেট পয়েন্ট করো, বা ইংরেজিতে অনুবাদ করো) দেবে।\n\
         নির্দেশনা অনুযায়ী টেক্সটটি নিখুঁতভাবে পরিবর্তন করে শুধুমাত্র চূড়ান্ত পরিবর্তিত টেক্সটটি আউটপুট দাও—কোনো ভূমিকা, ব্যাখ্যা, কোটেশন বা মার্কডাউন কোড ফেন্স ছাড়াই।"
        .to_string();
    prompt.push_str(tone_prompt_guidance(app_tone, false));
    if !dict_hint.is_empty() {
        prompt.push_str(&format!("\nব্যক্তিগত অভিধান: {dict_hint}"));
    }
    prompt
}

#[derive(Debug, Clone, Serialize)]
pub struct InputDeviceOption {
    pub id: Option<String>,
    pub name: String,
}

pub fn list_input_devices() -> Vec<InputDeviceOption> {
    let mut out = vec![InputDeviceOption {
        id: None,
        name: "সিস্টেম ডিফল্ট মাইক্রোফোন".to_string(),
    }];

    let host = cpal::default_host();
    if let Ok(devs) = host.input_devices() {
        let mut seen = HashSet::new();
        for dev in devs {
            if let Ok(name) = dev.name() {
                let trimmed = name.trim().to_string();
                let norm = trimmed.to_lowercase();
                if !trimmed.is_empty() && seen.insert(norm) {
                    out.push(InputDeviceOption {
                        id: Some(trimmed.clone()),
                        name: trimmed,
                    });
                }
            }
        }
    }
    out
}

fn find_input_device(preferred_name: Option<&str>) -> Result<cpal::Device, String> {
    let host = cpal::default_host();
    if let Some(target) = preferred_name {
        if let Ok(devs) = host.input_devices() {
            for dev in devs {
                if let Ok(name) = dev.name() {
                    if name.trim() == target.trim() {
                        return Ok(dev);
                    }
                }
            }
        }
    }
    host.default_input_device()
        .ok_or_else(|| "কোনো সক্রিয় মাইক্রোফোন পাওয়া যায়নি।".to_string())
}

/// 2nd-order Direct Form II Transposed Biquad IIR filter (Butterworth high-pass / low-pass).
#[derive(Debug, Clone)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn highpass(sample_rate: f32, cutoff_hz: f32) -> Self {
        let sr = sample_rate.max(1000.0);
        let fc = cutoff_hz.clamp(20.0, sr * 0.45);
        let w0 = 2.0 * std::f32::consts::PI * fc / sr;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / std::f32::consts::SQRT_2; // Butterworth Q = 1/sqrt(2)
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w0) * 0.5) / a0,
            b1: (-(1.0 + cos_w0)) / a0,
            b2: ((1.0 + cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn lowpass(sample_rate: f32, cutoff_hz: f32) -> Self {
        let sr = sample_rate.max(1000.0);
        let fc = cutoff_hz.clamp(200.0, sr * 0.45);
        let w0 = 2.0 * std::f32::consts::PI * fc / sr;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / std::f32::consts::SQRT_2;
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 - cos_w0) * 0.5) / a0,
            b1: (1.0 - cos_w0) / a0,
            b2: ((1.0 - cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Stateful capture preprocessor:
/// 1) 80 Hz Butterworth high-pass filter (removes fan/AC hum & DC offset)
/// 2) 7.2 kHz anti-aliasing low-pass filter before downsampling when `src_rate > 16 kHz`
/// 3) Phase-continuous linear resampler to 16 kHz + soft peak limiter
struct AudioPreprocessor {
    src_rate: u32,
    ratio: f64,
    hp: Biquad,
    lp: Option<Biquad>,
    phase: f64,
    prev_sample: f32,
    has_prev: bool,
}

impl AudioPreprocessor {
    fn new(src_rate: u32) -> Self {
        let sr = src_rate.max(8_000);
        let lp = if sr > TARGET_SAMPLE_RATE {
            Some(Biquad::lowpass(sr as f32, 7200.0))
        } else {
            None
        };
        Self {
            src_rate: sr,
            ratio: sr as f64 / TARGET_SAMPLE_RATE as f64,
            hp: Biquad::highpass(sr as f32, 80.0),
            lp,
            phase: 0.0,
            prev_sample: 0.0,
            has_prev: false,
        }
    }

    #[inline]
    fn soft_limit(s: f32) -> i16 {
        let limited = if s.abs() > 0.92 {
            s.signum() * (0.92 + 0.08 * ((s.abs() - 0.92) / 0.08).tanh())
        } else {
            s
        };
        (limited.clamp(-1.0, 1.0) * 32767.0) as i16
    }

    fn process_mono(&mut self, mono: &[f32]) -> Vec<i16> {
        if mono.is_empty() {
            return Vec::new();
        }
        let mut filtered = Vec::with_capacity(mono.len());
        for &raw in mono {
            let mut y = self.hp.process(raw);
            if let Some(lp) = self.lp.as_mut() {
                y = lp.process(y);
            }
            filtered.push(y);
        }

        if self.src_rate == TARGET_SAMPLE_RATE {
            return filtered.into_iter().map(Self::soft_limit).collect();
        }

        let est = ((filtered.len() as f64) / self.ratio).ceil() as usize + 2;
        let mut out = Vec::with_capacity(est);

        if !self.has_prev {
            self.prev_sample = filtered[0];
            self.has_prev = true;
        }

        let len = filtered.len() as f64;
        while self.phase < len {
            let idx = self.phase.floor() as isize;
            let frac = (self.phase - idx as f64) as f32;
            let s0 = if idx < 0 {
                self.prev_sample
            } else {
                filtered[idx as usize]
            };
            let s1 = if idx + 1 < 0 {
                self.prev_sample
            } else if ((idx + 1) as usize) < filtered.len() {
                filtered[(idx + 1) as usize]
            } else {
                s0
            };
            let interp = s0 + (s1 - s0) * frac;
            out.push(Self::soft_limit(interp));
            self.phase += self.ratio;
        }

        self.phase -= len;
        self.prev_sample = *filtered.last().unwrap_or(&0.0);
        out
    }
}

/// Adaptive rolling ambient noise floor estimator with hysteresis for VAD.
#[derive(Debug, Clone)]
struct RollingNoiseFloor {
    init_samples: Vec<f32>,
    floor: f32,
    initialized: bool,
}

impl RollingNoiseFloor {
    fn new() -> Self {
        Self {
            init_samples: Vec::with_capacity(8),
            floor: 0.004,
            initialized: false,
        }
    }

    /// Feed a frame's RMS (and whether we are currently inside speech) and return
    /// `(enter_threshold, release_threshold)`.
    fn observe(&mut self, rms: f32, in_speech: bool) -> (f32, f32) {
        if !self.initialized {
            self.init_samples.push(rms);
            if self.init_samples.len() >= 6 {
                let mut sorted = self.init_samples.clone();
                sorted.sort_by(|a, b| a.total_cmp(b));
                self.floor = sorted[sorted.len() / 3].clamp(0.001, 0.03);
                self.initialized = true;
            } else {
                let min_seen = self
                    .init_samples
                    .iter()
                    .copied()
                    .fold(f32::MAX, f32::min);
                self.floor = min_seen.clamp(0.001, 0.03);
            }
        } else if !in_speech {
            // Drop rapidly when room gets quieter; adapt gently upward if ambient fan/AC rises
            let alpha = if rms < self.floor { 0.12 } else { 0.025 };
            let capped = rms.min(self.floor * 2.2 + 0.005);
            self.floor = (self.floor * (1.0 - alpha) + capped * alpha).clamp(0.001, 0.03);
        }

        let enter = (self.floor * 2.4 + 0.006).clamp(0.012, 0.048);
        let release = (enter * 0.78).max(0.009);
        (enter, release)
    }
}

const MIC_SILENT_RMS_THRESHOLD: f32 = 0.0022;
const MIC_SILENT_WARN_AFTER_SECS: f32 = 2.6;

/// Resample mono f32 [-1.0, 1.0] from `src_rate` to `16000 Hz` with high-pass & anti-aliasing filters.
#[cfg(test)]
fn resample_to_16k_i16(mono: &[f32], src_rate: u32) -> Vec<i16> {
    let mut pre = AudioPreprocessor::new(src_rate);
    pre.process_mono(mono)
}

fn compute_bars_and_rms(samples: &[i16]) -> (Vec<f32>, f32) {
    if samples.is_empty() {
        return (vec![0.05; BAR_COUNT], 0.0);
    }

    let floats: Vec<f32> = samples.iter().map(|&s| s as f32 / 32768.0).collect();
    let n = floats.len();
    let sum_sq: f32 = floats.iter().map(|&s| s * s).sum();
    let rms = (sum_sq / n as f32).sqrt();
    let energy = (rms * 7.5).powf(0.72).min(1.0);

    // Hann window + FFT (thread-local cached planner)
    let fft = FFT_PLANNER.with(|planner| planner.borrow_mut().plan_fft_forward(n));
    let mut buffer: Vec<Complex<f32>> = floats
        .iter()
        .enumerate()
        .map(|(i, &x)| {
            let hann = if n > 1 {
                0.5 * (1.0 - (2.0 * std::f32::consts::PI * i as f32 / (n - 1) as f32).cos())
            } else {
                1.0
            };
            Complex::new(x * hann, 0.0)
        })
        .collect();
    fft.process(&mut buffer);

    let rfft_len = n / 2 + 1;
    let half = BAR_COUNT / 2;
    let usable_end = (rfft_len as f32 * 0.55) as usize;
    let usable_end = usable_end.max(half + 2).min(rfft_len);
    let mags: Vec<f32> = buffer[1..usable_end]
        .iter()
        .map(|c| c.norm())
        .collect();

    let mut right = Vec::with_capacity(half);
    if mags.len() < half {
        right.resize(half, energy.clamp(0.06, 1.0));
    } else {
        let mut raw_half = Vec::with_capacity(half);
        for b in 0..half {
            let start = (b * mags.len()) / half;
            let end = (((b + 1) * mags.len()) / half).max(start + 1);
            let avg = mags[start..end].iter().sum::<f32>() / (end - start) as f32;
            raw_half.push(avg);
        }
        let peak = raw_half.iter().copied().fold(0.0_f32, f32::max) + 1e-6;
        for v in raw_half {
            right.push(((v / peak) * energy).clamp(0.06, 1.0));
        }
    }

    let mut bars: Vec<f32> = right.iter().rev().copied().collect();
    bars.extend(right);
    (bars, rms)
}

pub fn encode_wav_bytes(samples: &[i16], sample_rate: u32) -> Result<Vec<u8>, String> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = hound::WavWriter::new(&mut cursor, spec)
            .map_err(|e| format!("WAV হেডার ত্রুটি: {e}"))?;
        for &s in samples {
            writer
                .write_sample(s)
                .map_err(|e| format!("WAV রাইট ত্রুটি: {e}"))?;
        }
        writer
            .finalize()
            .map_err(|e| format!("WAV ফাইনাল ত্রুটি: {e}"))?;
    }
    Ok(cursor.into_inner())
}

pub fn encode_flac_bytes(samples: &[i16], sample_rate: u32) -> Result<Vec<u8>, String> {
    let samples_i32: Vec<i32> = samples.iter().map(|&s| s as i32).collect();
    let config = flacenc::config::Encoder::default()
        .into_verified()
        .map_err(|(_, e)| format!("FLAC কনফিগ ত্রুটি: {e:?}"))?;
    let source = flacenc::source::MemSource::from_samples(
        &samples_i32,
        1,
        16,
        sample_rate as usize,
    );
    let stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size)
        .map_err(|e| format!("FLAC এনকোডিং ত্রুটি: {e:?}"))?;
    let mut sink = flacenc::bitsink::ByteSink::new();
    stream
        .write(&mut sink)
        .map_err(|e| format!("FLAC স্ট্রিম ত্রুটি: {e:?}"))?;
    Ok(sink.as_slice().to_vec())
}

pub fn play_cue(kind: &str, enabled: bool) {
    if !enabled {
        return;
    }
    let notes: Vec<(f32, f32)> = match kind {
        "start" => vec![(587.33, 0.065), (880.0, 0.085)],
        "stop" => vec![(659.25, 0.06), (440.0, 0.08)],
        "success" => vec![(783.99, 0.06), (1046.50, 0.095)],
        "error" => vec![(320.0, 0.08), (240.0, 0.11)],
        _ => return,
    };

    thread::spawn(move || {
        let host = cpal::default_host();
        let Some(dev) = host.default_output_device() else {
            return;
        };
        let Ok(default_cfg) = dev.default_output_config() else {
            return;
        };
        let sr = default_cfg.sample_rate().0 as f32;
        let channels = default_cfg.channels() as usize;
        let volume = 0.14_f32;

        let mut mono_wave = Vec::<f32>::new();
        for (freq, dur) in notes {
            let n = (sr * dur) as usize;
            if n == 0 {
                continue;
            }
            let fade = ((n as f32) * 0.18).max(1.0) as usize;
            for i in 0..n {
                let t = i as f32 / sr;
                let base = (2.0 * std::f32::consts::PI * freq * t).sin();
                let harm = (2.0 * std::f32::consts::PI * (freq * 2.0) * t).sin();
                let wave = 0.8 * base + 0.2 * harm;
                let env = if i < fade {
                    i as f32 / fade as f32
                } else if i >= n - fade {
                    (n - 1 - i) as f32 / fade as f32
                } else {
                    1.0
                };
                mono_wave.push(wave * env * volume);
            }
        }

        let total_dur_ms = ((mono_wave.len() as f32 / sr) * 1000.0) as u64 + 60;
        let pos = Arc::new(Mutex::new(0usize));
        let pos_cb = pos.clone();
        let cfg: StreamConfig = default_cfg.clone().into();

        let build_result = match default_cfg.sample_format() {
            SampleFormat::F32 => dev.build_output_stream(
                &cfg,
                move |data: &mut [f32], _| {
                    let mut p = pos_cb.lock().unwrap();
                    for frame in data.chunks_mut(channels) {
                        let s = mono_wave.get(*p).copied().unwrap_or(0.0);
                        for ch in frame {
                            *ch = s;
                        }
                        *p += 1;
                    }
                },
                |_| {},
                None,
            ),
            SampleFormat::I16 => dev.build_output_stream(
                &cfg,
                move |data: &mut [i16], _| {
                    let mut p = pos_cb.lock().unwrap();
                    for frame in data.chunks_mut(channels) {
                        let s = (mono_wave.get(*p).copied().unwrap_or(0.0) * 32767.0) as i16;
                        for ch in frame {
                            *ch = s;
                        }
                        *p += 1;
                    }
                },
                |_| {},
                None,
            ),
            _ => return,
        };

        if let Ok(stream) = build_result {
            if stream.play().is_ok() {
                thread::sleep(Duration::from_millis(total_dur_ms));
            }
        }
    });
}

fn strip_wrapping_quotes(raw: &str) -> &str {
    let mut s = raw.trim();
    loop {
        if let Some(inner) = s.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
            s = inner.trim();
        } else if let Some(inner) = s.strip_prefix('“').and_then(|v| v.strip_suffix('”')) {
            s = inner.trim();
        } else if let Some(inner) = s.strip_prefix('‘').and_then(|v| v.strip_suffix('’')) {
            s = inner.trim();
        } else {
            break;
        }
    }
    s
}

fn calc_rms_i16(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let f = s as f64 / 32768.0;
            f * f
        })
        .sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

fn is_whisper_hallucination(text: &str, samples: &[i16], sample_rate: u32) -> bool {
    let normalized = crate::typer::normalize_bangla_nfc(text.trim())
        .to_lowercase()
        .trim_matches(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '.' | ',' | '।' | '?' | '!' | '-' | '–' | '—' | '"' | '\'' | '“' | '”' | '’' | '(' | ')' | '[' | ']' | '…'
                )
        })
        .to_string();

    if normalized.is_empty() {
        return true;
    }

    // Degenerate single-token repetition loop (e.g., "ধন্যবাদ ধন্যবাদ ধন্যবাদ ধন্যবাদ ধন্যবাদ")
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    if tokens.len() >= 5 && tokens.iter().all(|&t| t == tokens[0]) {
        return true;
    }

    // Known YouTube/subtitle watermark hallucinations regardless of clip length
    const ALWAYS_HALLUCINATIONS: &[&str] = &[
        "সাবস্ক্রাইব করুন",
        "চ্যানেলটি সাবস্ক্রাইব করুন",
        "আমাদের চ্যানেলটি সাবস্ক্রাইব করুন",
        "লাইক কমেন্ট শেয়ার করুন",
        "লাইক কমেন্ট ও শেয়ার করুন",
        "ভিডিওটি দেখার জন্য ধন্যবাদ",
        "দেখার জন্য ধন্যবাদ",
        "সাথে থাকার জন্য ধন্যবাদ",
        "পরবর্তী ভিডিওতে দেখা হবে",
        "সাবটাইটেল",
        "অনুবাদ",
        "thanks for watching",
        "thank you for watching",
        "please subscribe",
        "subscribe to my channel",
        "like and subscribe",
        "thank you for listening",
        "subtitles by",
        "transcribed by",
        "amara.org",
    ];
    if ALWAYS_HALLUCINATIONS
        .iter()
        .any(|p| normalized == crate::typer::normalize_bangla_nfc(p))
    {
        return true;
    }
    if normalized.contains("amara.org")
        || normalized.contains("subtitles by ")
        || normalized.contains("transcribed by ")
    {
        return true;
    }

    // Short or near-silent clips commonly hallucinate polite closings or filler words
    let dur_sec = samples.len() as f32 / sample_rate.max(1) as f32;
    let rms = calc_rms_i16(samples);
    if dur_sec < 0.85 || rms < 0.012 {
        const QUIET_HALLUCINATIONS: &[&str] = &[
            "ধন্যবাদ",
            "ধন্যবাদ সবাইকে",
            "সবাইকে ধন্যবাদ",
            "আল্লাহ হাফেজ",
            "ভালো থাকবেন",
            "আসসালামু আলাইকুম",
            "thank you",
            "thanks",
            "bye",
            "bye bye",
            "you",
            "hmm",
            "uh",
            "um",
        ];
        if QUIET_HALLUCINATIONS
            .iter()
            .any(|p| normalized == crate::typer::normalize_bangla_nfc(p))
        {
            return true;
        }
    }

    false
}

fn find_valley_split_index(samples: &[i16], search_tail_samples: usize) -> usize {
    let win = 640usize; // 40ms at 16kHz
    let hop = 320usize; // 20ms hop
    if samples.len() <= win * 2 {
        return samples.len();
    }
    let start = samples.len().saturating_sub(search_tail_samples.max(win * 2));
    let mut best_idx = samples.len();
    let mut best_rms = f32::MAX;
    let mut i = start;
    while i + win <= samples.len() {
        let rms = calc_rms_i16(&samples[i..i + win]);
        if rms < best_rms {
            best_rms = rms;
            best_idx = i + win / 2;
        }
        i += hop;
    }
    best_idx
}

pub async fn test_engine_api_key(engine: &str, api_key: &str) -> Result<String, String> {
    let key = api_key.trim();
    if key.is_empty() {
        return Err("অনুগ্রহ করে প্রথমে API Key লিখুন।".to_string());
    }
    let client = http_client();

    match engine {
        "groq" => {
            let resp = client
                .get("https://api.groq.com/openai/v1/models")
                .bearer_auth(key)
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .map_err(|_| "ইন্টারনেট সংযোগ পাওয়া যায়নি।".to_string())?;
            let code = resp.status().as_u16();
            if code == 200 {
                Ok("Groq API Key সঠিক আছে ✓".to_string())
            } else if code == 401 || code == 403 {
                Err("Groq API Key সঠিক নয় — আবার চেক করুন।".to_string())
            } else {
                Err(format!("Groq সার্ভার ত্রুটি (HTTP {code})"))
            }
        }
        "gemini" => {
            let resp = client
                .get("https://generativelanguage.googleapis.com/v1beta/models")
                .query(&[("key", key)])
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .map_err(|_| "ইন্টারনেট সংযোগ পাওয়া যায়নি।".to_string())?;
            let code = resp.status().as_u16();
            if code == 200 {
                Ok("Gemini API Key সঠিক আছে ✓".to_string())
            } else if matches!(code, 400 | 401 | 403) {
                Err("Gemini API Key সঠিক নয় — আবার চেক করুন।".to_string())
            } else {
                Err(format!("Gemini সার্ভার ত্রুটি (HTTP {code})"))
            }
        }
        _ => Ok("Google Free ইঞ্জিনে কোনো API Key লাগে না ✓".to_string()),
    }
}

pub async fn transcribe_audio(
    samples: &[i16],
    engine: &str,
    lang: &str,
    groq_key: &str,
    gemini_key: &str,
    smart_cleanup: bool,
    silent_unknown: bool,
    ctx: &TranscribeContext<'_>,
) -> Result<TranscribeOutput, String> {
    match engine {
        "groq" => {
            transcribe_groq(samples, lang, groq_key, smart_cleanup, silent_unknown, ctx).await
        }
        "gemini" => {
            transcribe_gemini(samples, lang, gemini_key, smart_cleanup, silent_unknown, ctx).await
        }
        _ => {
            let mut out = transcribe_google(samples, lang, silent_unknown).await?;
            if ctx.translate_to_english {
                if let Some(raw_bn) = out.text.take() {
                    let translated = translate_text_to_english_free_or_llm(
                        &raw_bn,
                        groq_key,
                        gemini_key,
                        ctx,
                    )
                    .await;
                    out.text = Some(translated);
                    out.llm_cleaned = true;
                }
            }
            Ok(out)
        }
    }
}

async fn translate_text_to_english_free_or_llm(
    raw_text: &str,
    groq_key: &str,
    gemini_key: &str,
    ctx: &TranscribeContext<'_>,
) -> String {
    let client = http_client();
    let dict_hint = crate::typer::format_dictionary_hint(ctx.custom_dictionary, 24);
    if !gemini_key.trim().is_empty() {
        let sys = build_groq_polish_prompt("bn-BD", &dict_hint, ctx.prev_context, ctx.app_tone, true);
        if let Ok(t) = call_gemini_text(client, gemini_key.trim(), &sys, raw_text).await {
            if !t.is_empty() {
                return t;
            }
        }
    }
    if !groq_key.trim().is_empty() {
        let (t, ok) = polish_with_groq_llm(
            client,
            raw_text,
            "bn-BD",
            groq_key.trim(),
            &dict_hint,
            ctx.prev_context,
            ctx.app_tone,
            true,
        )
        .await;
        if ok && !t.is_empty() {
            return t;
        }
    }

    // Keyless fallback: public Google Translate endpoint
    if let Ok(resp) = client
        .get("https://translate.googleapis.com/translate_a/single")
        .query(&[
            ("client", "gtx"),
            ("sl", "auto"),
            ("tl", "en"),
            ("dt", "t"),
            ("q", raw_text),
        ])
        .timeout(Duration::from_secs(12))
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(val) = resp.json::<serde_json::Value>().await {
                if let Some(arr) = val.get(0).and_then(|v| v.as_array()) {
                    let mut out = String::new();
                    for seg in arr {
                        if let Some(piece) = seg.get(0).and_then(|v| v.as_str()) {
                            out.push_str(piece);
                        }
                    }
                    let clean = out.trim();
                    if !clean.is_empty() {
                        return clean.to_string();
                    }
                }
            }
        }
    }

    raw_text.to_string()
}

async fn call_gemini_text(
    client: &reqwest::Client,
    api_key: &str,
    system_prompt: &str,
    user_text: &str,
) -> Result<String, String> {
    let payload = serde_json::json!({
        "contents": [{
            "parts": [{"text": format!("{system_prompt}\n\n{user_text}")}]
        }],
        "generationConfig": {"temperature": 0.15}
    });

    for model_name in ["gemini-2.5-flash", "gemini-2.0-flash"] {
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{model_name}:generateContent"
        );
        let resp = client
            .post(url)
            .query(&[("key", api_key)])
            .timeout(Duration::from_secs(20))
            .json(&payload)
            .send()
            .await
            .map_err(|_| "ইন্টারনেট সংযোগ পাওয়া যায়নি।".to_string())?;
        let code = resp.status().as_u16();
        if code == 200 {
            let val = resp
                .json::<serde_json::Value>()
                .await
                .map_err(|e| format!("Gemini JSON ত্রুটি: {e}"))?;
            if let Some(parts) = val["candidates"][0]["content"]["parts"].as_array() {
                let mut out = String::new();
                for p in parts {
                    if let Some(t) = p["text"].as_str() {
                        out.push_str(t);
                    }
                }
                let cleaned = strip_wrapping_quotes(&out);
                if !cleaned.is_empty() {
                    return Ok(cleaned.to_string());
                }
            }
            return Err("Gemini থেকে ফাঁকা উত্তর এসেছে।".to_string());
        }
        if code == 404 {
            continue;
        }
        return Err(format!("Gemini ত্রুটি (HTTP {code})"));
    }
    Err("Gemini মডেল পাওয়া যায়নি।".to_string())
}

async fn call_groq_chat(
    client: &reqwest::Client,
    api_key: &str,
    system_prompt: &str,
    user_text: &str,
) -> Result<String, String> {
    let body = serde_json::json!({
        "model": "llama-3.1-8b-instant",
        "temperature": 0.15,
        "max_tokens": 2048,
        "messages": [
            {"role": "system", "content": system_prompt},
            {"role": "user", "content": user_text},
        ]
    });
    let resp = client
        .post("https://api.groq.com/openai/v1/chat/completions")
        .bearer_auth(api_key)
        .json(&body)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| "ইন্টারনেট সংযোগ পাওয়া যায়নি।".to_string())?;
    let code = resp.status().as_u16();
    if code == 200 {
        let val = resp
            .json::<serde_json::Value>()
            .await
            .map_err(|e| format!("Groq JSON ত্রুটি: {e}"))?;
        if let Some(txt) = val["choices"][0]["message"]["content"].as_str() {
            let cleaned = strip_wrapping_quotes(txt);
            if !cleaned.is_empty() {
                return Ok(cleaned.to_string());
            }
        }
        return Err("Groq থেকে ফাঁকা উত্তর এসেছে।".to_string());
    }
    Err(format!("Groq ত্রুটি (HTTP {code})"))
}

/// Fast text-only Smart Auto-Fix cleaner for finalized WebSpeech utterances (~0.3–0.6s).
/// Prefers Groq `llama-3.1-8b-instant` for ultra-low latency when a Groq key is configured,
/// falling back to Gemini Flash, or returning `(raw_text, false, "webspeech")` if no keys exist.
#[allow(clippy::too_many_arguments)]
pub async fn smart_autofix_text(
    raw_text: &str,
    lang: &str,
    groq_key: &str,
    gemini_key: &str,
    custom_dictionary: &str,
    prev_context: Option<&str>,
    app_tone: &str,
    translate_to_english: bool,
) -> (String, bool, String) {
    let trimmed = raw_text.trim();
    if trimmed.is_empty() {
        return (String::new(), false, "webspeech".to_string());
    }

    let has_groq = !groq_key.trim().is_empty();
    let has_gemini = !gemini_key.trim().is_empty();
    if !has_groq && !has_gemini {
        if translate_to_english {
            let ctx = TranscribeContext {
                custom_dictionary,
                prev_context,
                app_tone,
                translate_to_english: true,
            };
            let tr = translate_text_to_english_free_or_llm(trimmed, "", "", &ctx).await;
            return (tr, true, "webspeech".to_string());
        }
        return (trimmed.to_string(), false, "webspeech".to_string());
    }

    // For short 1-2 word phrases (unless translating), skip the LLM round-trip for instant response
    if !translate_to_english && trimmed.split_whitespace().count() < 2 {
        return (trimmed.to_string(), false, "webspeech".to_string());
    }

    let client = http_client();
    let dict_hint = crate::typer::format_dictionary_hint(custom_dictionary, 30);

    // 1. Prefer Groq LPU (~250–450ms) for snappy live Smart Auto-Fix
    if has_groq {
        let sys_prompt =
            build_groq_polish_prompt(lang, &dict_hint, prev_context, app_tone, translate_to_english);
        let body = serde_json::json!({
            "model": "llama-3.1-8b-instant",
            "temperature": 0.1,
            "max_tokens": 1024,
            "messages": [
                {"role": "system", "content": sys_prompt},
                {"role": "user", "content": trimmed},
            ]
        });
        if let Ok(resp) = client
            .post("https://api.groq.com/openai/v1/chat/completions")
            .bearer_auth(groq_key.trim())
            .json(&body)
            .timeout(Duration::from_secs(6))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<serde_json::Value>().await {
                    if let Some(txt) = val["choices"][0]["message"]["content"].as_str() {
                        let cleaned = strip_wrapping_quotes(txt);
                        if !cleaned.is_empty() {
                            return (cleaned.to_string(), true, "groq".to_string());
                        }
                    }
                }
            }
        }
    }

    // 2. Fallback to Gemini Flash text API
    if has_gemini {
        let sys_prompt =
            build_groq_polish_prompt(lang, &dict_hint, prev_context, app_tone, translate_to_english);
        if let Ok(cleaned) = call_gemini_text(client, gemini_key.trim(), &sys_prompt, trimmed).await {
            if !cleaned.is_empty() {
                return (cleaned, true, "gemini".to_string());
            }
        }
    }

    (trimmed.to_string(), false, "webspeech".to_string())
}

/// Rewrite user-selected text according to a spoken voice instruction via Gemini or Groq LLM.
pub async fn rewrite_text_with_llm(
    selected_text: &str,
    instruction: &str,
    preferred_engine: &str,
    groq_key: &str,
    gemini_key: &str,
    custom_dictionary: &str,
    app_tone: &str,
) -> Result<(String, String), String> {
    let has_gemini = !gemini_key.trim().is_empty();
    let has_groq = !groq_key.trim().is_empty();
    if !has_gemini && !has_groq {
        return Err(
            "ভয়েস এডিট ব্যবহার করতে সেটিংস থেকে ফ্রি Groq অথবা Gemini API Key দিন।".to_string(),
        );
    }

    let dict_hint = crate::typer::format_dictionary_hint(custom_dictionary, 30);
    let sys_prompt = build_rewrite_prompt(&dict_hint, app_tone);
    let user_msg = format!(
        "নির্দেশনা: {instruction}\n\nমূল লেখা:\n{selected_text}"
    );
    let client = http_client();

    let order: &[&str] = if preferred_engine == "groq" {
        &["groq", "gemini"]
    } else {
        &["gemini", "groq"]
    };

    let mut last_err = "টেক্সট এডিট করা যায়নি।".to_string();
    for &eng in order {
        match eng {
            "gemini" if has_gemini => {
                match call_gemini_text(client, gemini_key.trim(), &sys_prompt, &user_msg).await {
                    Ok(txt) => return Ok((txt, "gemini".to_string())),
                    Err(e) => last_err = e,
                }
            }
            "groq" if has_groq => {
                match call_groq_chat(client, groq_key.trim(), &sys_prompt, &user_msg).await {
                    Ok(txt) => return Ok((txt, "groq".to_string())),
                    Err(e) => last_err = e,
                }
            }
            _ => {}
        }
    }

    Err(last_err)
}

pub async fn transcribe_with_fallback(
    samples: &[i16],
    primary_engine: &str,
    lang: &str,
    groq_key: &str,
    gemini_key: &str,
    smart_cleanup: bool,
    silent_unknown: bool,
    auto_fallback: bool,
    ctx: &TranscribeContext<'_>,
) -> Result<TranscribeOutput, String> {
    let chain = build_engine_chain(primary_engine, groq_key, gemini_key, auto_fallback);
    let primary_used = chain[0];
    let mut last_err = "কথা রূপান্তর করা যায়নি।".to_string();

    for (idx, &eng) in chain.iter().enumerate() {
        match transcribe_audio(
            samples,
            eng,
            lang,
            groq_key,
            gemini_key,
            smart_cleanup,
            silent_unknown,
            ctx,
        )
        .await
        {
            Ok(mut out) => {
                out.engine_used = eng.to_string();
                if idx > 0 {
                    out.fallback_from = Some(primary_used.to_string());
                }
                return Ok(out);
            }
            Err(err) => {
                let is_unintelligible = err.contains("স্পষ্ট বোঝা যায়নি");
                last_err = err;
                if is_unintelligible || idx + 1 >= chain.len() {
                    break;
                }
            }
        }
    }

    Err(last_err)
}

async fn transcribe_google(
    samples: &[i16],
    lang: &str,
    silent_unknown: bool,
) -> Result<TranscribeOutput, String> {
    let flac_bytes = encode_flac_bytes(samples, TARGET_SAMPLE_RATE)?;
    let client = http_client();
    let google_lang = if lang == "bn-en" { "bn-BD" } else { lang };

    // Public Chromium speech endpoint identical to SpeechRecognition's recognize_google()
    let resp = client
        .post("https://www.google.com/speech-api/v2/recognize")
        .query(&[
            ("client", "chromium"),
            ("lang", google_lang),
            ("key", "AIzaSyBOti4mM-6x9WDnZIjIeyEU21OpBXqWBgw"),
            ("pFilter", "0"),
        ])
        .header("Content-Type", format!("audio/x-flac; rate={TARGET_SAMPLE_RATE}"))
        .timeout(Duration::from_secs(20))
        .body(flac_bytes)
        .send()
        .await
        .map_err(|_| "ইন্টারনেট সংযোগ পাওয়া যায়নি — নেটওয়ার্ক চেক করুন।".to_string())?;

    if !resp.status().is_success() {
        return Err("ইন্টারনেট বা Google স্পিচ সার্ভার সংযোগ চেক করুন।".to_string());
    }

    let body = resp
        .text()
        .await
        .map_err(|e| format!("রেসপন্স রিড ত্রুটি: {e}"))?;

    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Some(arr) = val.get("result").and_then(|r| r.as_array()) {
                if let Some(first) = arr.first() {
                    if let Some(alts) = first.get("alternative").and_then(|a| a.as_array()) {
                        if let Some(best) = alts.first() {
                            if let Some(txt) = best.get("transcript").and_then(|t| t.as_str()) {
                                let clean = txt.trim();
                                if !clean.is_empty() {
                                    return Ok(TranscribeOutput {
                                        text: Some(clean.to_string()),
                                        llm_cleaned: false,
                                        engine_used: "google".to_string(),
                                        fallback_from: None,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if silent_unknown {
        Ok(TranscribeOutput {
            text: None,
            llm_cleaned: false,
            engine_used: "google".to_string(),
            fallback_from: None,
        })
    } else {
        Err("কথা স্পষ্ট বোঝা যায়নি — আরেকবার বলুন।".to_string())
    }
}

async fn polish_with_groq_llm(
    client: &reqwest::Client,
    raw_text: &str,
    lang: &str,
    api_key: &str,
    dict_hint: &str,
    prev_context: Option<&str>,
    app_tone: &str,
    translate_to_english: bool,
) -> (String, bool) {
    if !translate_to_english && raw_text.split_whitespace().count() < 3 {
        return (raw_text.to_string(), false);
    }
    let sys_prompt =
        build_groq_polish_prompt(lang, dict_hint, prev_context, app_tone, translate_to_english);

    let body = serde_json::json!({
        "model": "llama-3.1-8b-instant",
        "temperature": 0.1,
        "max_tokens": 2048,
        "messages": [
            {"role": "system", "content": sys_prompt},
            {"role": "user", "content": raw_text},
        ]
    });

    if let Ok(resp) = client
        .post("https://api.groq.com/openai/v1/chat/completions")
        .bearer_auth(api_key)
        .json(&body)
        .timeout(Duration::from_secs(12))
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(val) = resp.json::<serde_json::Value>().await {
                if let Some(txt) = val["choices"][0]["message"]["content"].as_str() {
                    let cleaned = strip_wrapping_quotes(txt);
                    if !cleaned.is_empty() {
                        return (cleaned.to_string(), true);
                    }
                }
            }
        }
    }

    (raw_text.to_string(), false)
}

async fn transcribe_groq(
    samples: &[i16],
    lang: &str,
    api_key: &str,
    smart_cleanup: bool,
    silent_unknown: bool,
    ctx: &TranscribeContext<'_>,
) -> Result<TranscribeOutput, String> {
    let key = api_key.trim();
    if key.is_empty() {
        return Err("Groq API Key সেট করা নেই — সেটিংস থেকে ফ্রি Key দিন।".to_string());
    }

    let wav_bytes = encode_wav_bytes(samples, TARGET_SAMPLE_RATE)?;
    let dict_hint = crate::typer::format_dictionary_hint(ctx.custom_dictionary, 24);
    let prompt = build_whisper_prompt(lang, &dict_hint, ctx.prev_context);

    let file_part = Part::bytes(wav_bytes)
        .file_name("speech.wav")
        .mime_str("audio/wav")
        .map_err(|e| format!("ফর্ম ত্রুটি: {e}"))?;

    let mut form = Form::new()
        .part("file", file_part)
        .text("model", "whisper-large-v3-turbo")
        .text("response_format", "json")
        .text("temperature", "0")
        .text("prompt", prompt);

    // For bilingual Bangla+English mode, omit fixed language so Whisper code-switches naturally
    if lang != "bn-en" {
        let iso_lang = if lang.starts_with("en") { "en" } else { "bn" };
        form = form.text("language", iso_lang.to_string());
    }

    let client = http_client();

    let resp = client
        .post("https://api.groq.com/openai/v1/audio/transcriptions")
        .bearer_auth(key)
        .timeout(Duration::from_secs(25))
        .multipart(form)
        .send()
        .await
        .map_err(|_| "ইন্টারনেট সংযোগ পাওয়া যায়নি — নেটওয়ার্ক চেক করুন।".to_string())?;

    let code = resp.status().as_u16();
    if code == 200 {
        let val = resp
            .json::<serde_json::Value>()
            .await
            .map_err(|e| format!("Groq JSON ত্রুটি: {e}"))?;
        let text = val["text"].as_str().unwrap_or("").trim().to_string();
        if is_whisper_hallucination(&text, samples, TARGET_SAMPLE_RATE) {
            return if silent_unknown {
                Ok(TranscribeOutput {
                    text: None,
                    llm_cleaned: false,
                    engine_used: "groq".to_string(),
                    fallback_from: None,
                })
            } else {
                Err("কথা স্পষ্ট বোঝা যায়নি — আরেকবার বলুন।".to_string())
            };
        }
        let (final_text, llm_cleaned) = if smart_cleanup || ctx.translate_to_english {
            polish_with_groq_llm(
                client,
                &text,
                lang,
                key,
                &dict_hint,
                ctx.prev_context,
                ctx.app_tone,
                ctx.translate_to_english,
            )
            .await
        } else {
            (text, false)
        };
        return Ok(TranscribeOutput {
            text: Some(final_text),
            llm_cleaned,
            engine_used: "groq".to_string(),
            fallback_from: None,
        });
    }

    if code == 401 || code == 403 {
        Err("Groq API Key সঠিক নয় — সেটিংসে চেক করুন।".to_string())
    } else if code == 429 {
        Err("Groq ফ্রি লিমিট সাময়িকভাবে পূর্ণ — একটু পর চেষ্টা করুন বা Google Free ব্যবহার করুন।".to_string())
    } else {
        Err(format!("Groq ত্রুটি (HTTP {code})"))
    }
}

async fn transcribe_gemini(
    samples: &[i16],
    lang: &str,
    api_key: &str,
    smart_cleanup: bool,
    silent_unknown: bool,
    ctx: &TranscribeContext<'_>,
) -> Result<TranscribeOutput, String> {
    let key = api_key.trim();
    if key.is_empty() {
        return Err("Gemini API Key সেট করা নেই — সেটিংস থেকে ফ্রি Key দিন।".to_string());
    }

    let (audio_bytes, mime_type) = match encode_flac_bytes(samples, TARGET_SAMPLE_RATE) {
        Ok(flac) => (flac, "audio/flac"),
        Err(_) => (encode_wav_bytes(samples, TARGET_SAMPLE_RATE)?, "audio/wav"),
    };
    let audio_b64 = base64::engine::general_purpose::STANDARD.encode(audio_bytes);

    let dict_hint = crate::typer::format_dictionary_hint(ctx.custom_dictionary, 40);
    let instruction = build_gemini_instruction(
        lang,
        smart_cleanup,
        &dict_hint,
        ctx.prev_context,
        ctx.app_tone,
        ctx.translate_to_english,
    );

    let payload = serde_json::json!({
        "contents": [{
            "parts": [
                {"text": instruction},
                {"inline_data": {"mime_type": mime_type, "data": audio_b64}}
            ]
        }],
        "generationConfig": {"temperature": 0.1}
    });

    let client = http_client();

    let mut last_err = "Gemini সার্ভার থেকে উত্তর পাওয়া যায়নি।".to_string();
    for model_name in ["gemini-2.5-flash", "gemini-2.0-flash"] {
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{model_name}:generateContent"
        );
        let resp = client
            .post(url)
            .query(&[("key", key)])
            .timeout(Duration::from_secs(25))
            .json(&payload)
            .send()
            .await
            .map_err(|_| "ইন্টারনেট সংযোগ পাওয়া যায়নি — নেটওয়ার্ক চেক করুন।".to_string())?;

        let code = resp.status().as_u16();
        if code == 200 {
            let val = resp
                .json::<serde_json::Value>()
                .await
                .map_err(|e| format!("Gemini JSON ত্রুটি: {e}"))?;
            let Some(parts) = val["candidates"][0]["content"]["parts"].as_array() else {
                return if silent_unknown {
                    Ok(TranscribeOutput {
                        text: None,
                        llm_cleaned: false,
                        engine_used: "gemini".to_string(),
                        fallback_from: None,
                    })
                } else {
                    Err("কথা স্পষ্ট বোঝা যায়নি — আরেকবার বলুন।".to_string())
                };
            };
            let mut out = String::new();
            for p in parts {
                if let Some(t) = p["text"].as_str() {
                    out.push_str(t);
                }
            }
            let cleaned = strip_wrapping_quotes(&out);
            if cleaned.is_empty() {
                return if silent_unknown {
                    Ok(TranscribeOutput {
                        text: None,
                        llm_cleaned: false,
                        engine_used: "gemini".to_string(),
                        fallback_from: None,
                    })
                } else {
                    Err("কথা স্পষ্ট বোঝা যায়নি — আরেকবার বলুন।".to_string())
                };
            }
            return Ok(TranscribeOutput {
                text: Some(cleaned.to_string()),
                llm_cleaned: smart_cleanup || ctx.translate_to_english,
                engine_used: "gemini".to_string(),
                fallback_from: None,
            });
        }
        if code == 404 {
            continue;
        }
        if matches!(code, 400 | 401 | 403) {
            return Err("Gemini API Key সঠিক নয় — সেটিংসে চেক করুন।".to_string());
        }
        if code == 429 {
            return Err("Gemini ফ্রি লিমিট সাময়িকভাবে পূর্ণ — একটু পর চেষ্টা করুন বা Google Free ব্যবহার করুন।".to_string());
        }
        last_err = format!("Gemini ত্রুটি (HTTP {code})");
        break;
    }

    Err(last_err)
}

#[derive(Debug, Clone)]
pub struct SessionParams {
    pub language: String,
    pub engine: String,
    pub groq_key: String,
    pub gemini_key: String,
    pub dictation_mode: String,
    pub continuous_pause_sec: f32,
    pub auto_stop_silence_sec: f32,
    pub smart_cleanup: bool,
    pub auto_fallback: bool,
    pub app_tone: String,
    pub translate_to_english: bool,
    pub rewrite_selected_text: Option<String>,
    pub custom_dictionary: String,
    pub input_device_name: Option<String>,
}

pub struct VoiceSessionHandle {
    pub stop_flag: Arc<AtomicBool>,
    pub cancel_flag: Arc<AtomicBool>,
}

pub type StateCallback = Arc<dyn Fn(&str) + Send + Sync + 'static>;
pub type DoneCallback = Arc<dyn Fn(TranscriptionPayload) + Send + Sync + 'static>;
pub type AudioCallback = Arc<dyn Fn(Vec<i16>) + Send + Sync + 'static>;

fn spawn_capture_stream(
    preferred_device: Option<&str>,
) -> Result<(cpal::Stream, std::sync::mpsc::Receiver<Vec<i16>>), String> {
    let device = find_input_device(preferred_device)?;
    let supported = device
        .default_input_config()
        .map_err(|_| "মাইক্রোফোন কনফিগার করা যায়নি।".to_string())?;
    let src_rate = supported.sample_rate().0;
    let channels = supported.channels() as usize;
    let fmt = supported.sample_format();
    let stream_cfg: StreamConfig = supported.into();

    let (tx, rx) = std::sync::mpsc::channel::<Vec<i16>>();

    let stream = match fmt {
        SampleFormat::F32 => {
            let mut pre = AudioPreprocessor::new(src_rate);
            device.build_input_stream(
                &stream_cfg,
                move |data: &[f32], _| {
                    let mut mono = Vec::with_capacity(data.len() / channels.max(1));
                    for frame in data.chunks(channels.max(1)) {
                        let sum: f32 = frame.iter().sum();
                        mono.push(sum / channels.max(1) as f32);
                    }
                    let resampled = pre.process_mono(&mono);
                    if !resampled.is_empty() {
                        let _ = tx.send(resampled);
                    }
                },
                |_| {},
                None,
            )
        }
        SampleFormat::I16 => {
            let mut pre = AudioPreprocessor::new(src_rate);
            device.build_input_stream(
                &stream_cfg,
                move |data: &[i16], _| {
                    let mut mono = Vec::with_capacity(data.len() / channels.max(1));
                    for frame in data.chunks(channels.max(1)) {
                        let sum: f32 = frame.iter().map(|&s| s as f32 / 32768.0).sum();
                        mono.push(sum / channels.max(1) as f32);
                    }
                    let resampled = pre.process_mono(&mono);
                    if !resampled.is_empty() {
                        let _ = tx.send(resampled);
                    }
                },
                |_| {},
                None,
            )
        }
        SampleFormat::U16 => {
            let mut pre = AudioPreprocessor::new(src_rate);
            device.build_input_stream(
                &stream_cfg,
                move |data: &[u16], _| {
                    let mut mono = Vec::with_capacity(data.len() / channels.max(1));
                    for frame in data.chunks(channels.max(1)) {
                        let sum: f32 = frame
                            .iter()
                            .map(|&s| (s as f32 - 32768.0) / 32768.0)
                            .sum();
                        mono.push(sum / channels.max(1) as f32);
                    }
                    let resampled = pre.process_mono(&mono);
                    if !resampled.is_empty() {
                        let _ = tx.send(resampled);
                    }
                },
                |_| {},
                None,
            )
        }
        _ => return Err("অসমর্থিত মাইক্রোফোন অডিও ফরম্যাট।".to_string()),
    }
    .map_err(|_| "মাইক্রোফোন চালু করা যায়নি — সেটিংস থেকে সঠিক মাইক্রোফোন সিলেক্ট করুন।".to_string())?;

    stream
        .play()
        .map_err(|_| "মাইক্রোফোন রেকর্ডিং শুরু করা যায়নি।".to_string())?;

    Ok((stream, rx))
}

pub fn run_recording_session<FState, FDone, FAudio>(
    app: AppHandle,
    params: SessionParams,
    handle: VoiceSessionHandle,
    on_state_change: FState,
    on_transcription: FDone,
    on_audio_captured: FAudio,
) where
    FState: Fn(&str) + Send + Sync + 'static,
    FDone: Fn(TranscriptionPayload) + Send + Sync + 'static,
    FAudio: Fn(Vec<i16>) + Send + Sync + 'static,
{
    let on_state: StateCallback = Arc::new(on_state_change);
    let on_done: DoneCallback = Arc::new(on_transcription);
    let on_audio: AudioCallback = Arc::new(on_audio_captured);

    thread::spawn(move || {
        let (_stream, rx) = match spawn_capture_stream(params.input_device_name.as_deref()) {
            Ok(pair) => pair,
            Err(err_msg) => {
                let _ = app.emit("audio-levels", vec![0.05_f32; BAR_COUNT]);
                on_state("idle");
                let _ = app.emit("voice-error", err_msg);
                return;
            }
        };

        let rt = shared_runtime();

        if params.dictation_mode == "continuous" && params.rewrite_selected_text.is_none() {
            run_continuous_loop(&app, rt, &rx, &params, &handle, on_state, on_done, on_audio);
        } else {
            run_single_loop(&app, rt, &rx, &params, &handle, on_state, on_done, on_audio);
        }
    });
}

pub fn run_retry_transcription<FState, FDone>(
    app: AppHandle,
    samples: Vec<i16>,
    params: SessionParams,
    on_state_change: FState,
    on_transcription: FDone,
) where
    FState: Fn(&str) + Send + Sync + 'static,
    FDone: Fn(TranscriptionPayload) + Send + Sync + 'static,
{
    let on_state: StateCallback = Arc::new(on_state_change);
    let on_done: DoneCallback = Arc::new(on_transcription);

    thread::spawn(move || {
        on_state("processing");
        let rt = shared_runtime();
        let ctx = TranscribeContext {
            custom_dictionary: &params.custom_dictionary,
            prev_context: None,
            app_tone: &params.app_tone,
            translate_to_english: params.translate_to_english,
        };
        let res = rt.block_on(transcribe_with_fallback(
            &samples,
            &params.engine,
            &params.language,
            &params.groq_key,
            &params.gemini_key,
            params.smart_cleanup,
            false,
            params.auto_fallback,
            &ctx,
        ));
        match res {
            Ok(TranscribeOutput {
                text: Some(text),
                llm_cleaned,
                engine_used,
                fallback_from,
            }) => {
                on_done(TranscriptionPayload {
                    text,
                    language: if params.translate_to_english {
                        "en-US".to_string()
                    } else {
                        params.language.clone()
                    },
                    is_chunk: false,
                    llm_cleaned,
                    engine_used,
                    fallback_from,
                    is_rewrite: false,
                    translated: params.translate_to_english,
                    app_tone: params.app_tone.clone(),
                });
            }
            Ok(TranscribeOutput { text: None, .. }) => {
                let _ = app.emit(
                    "voice-error",
                    "কথা স্পষ্ট বোঝা যায়নি — আরেকবার চেষ্টা করুন।".to_string(),
                );
            }
            Err(err) => {
                let _ = app.emit("voice-error", err);
            }
        }
        on_state("idle");
    });
}

fn run_single_loop(
    app: &AppHandle,
    rt: &tokio::runtime::Runtime,
    rx: &std::sync::mpsc::Receiver<Vec<i16>>,
    params: &SessionParams,
    handle: &VoiceSessionHandle,
    on_state: StateCallback,
    on_done: DoneCallback,
    on_audio: AudioCallback,
) {
    let mut recorded = Vec::<i16>::new();
    let mut level_buf = Vec::<i16>::with_capacity(640);
    let start_time = Instant::now();
    let mut speech_detected = false;
    let mut last_voice_time = Instant::now();
    let mut last_ui_emit = Instant::now();
    let mut noise_floor = RollingNoiseFloor::new();
    let mut heard_any_signal = false;
    let mut silent_warn_sent = false;
    let _ = app.emit("mic-silent-warning", false);

    while !handle.stop_flag.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(35)) {
            Ok(chunk) => {
                recorded.extend_from_slice(&chunk);
                level_buf.extend_from_slice(&chunk);

                if level_buf.len() >= 640 && last_ui_emit.elapsed() >= Duration::from_millis(38) {
                    let (bars, rms) = compute_bars_and_rms(&level_buf);
                    let _ = app.emit("audio-levels", bars);
                    let elapsed = start_time.elapsed().as_secs_f32();
                    let _ = app.emit("recording-duration", elapsed);
                    last_ui_emit = Instant::now();
                    level_buf.clear();

                    if rms >= MIC_SILENT_RMS_THRESHOLD {
                        heard_any_signal = true;
                        if silent_warn_sent {
                            silent_warn_sent = false;
                            let _ = app.emit("mic-silent-warning", false);
                        }
                    } else if !heard_any_signal
                        && !silent_warn_sent
                        && elapsed >= MIC_SILENT_WARN_AFTER_SECS
                    {
                        silent_warn_sent = true;
                        let _ = app.emit("mic-silent-warning", true);
                    }

                    let (enter_th, release_th) = noise_floor.observe(rms, speech_detected);
                    if params.auto_stop_silence_sec > 0.0 {
                        let active = if speech_detected {
                            rms >= release_th
                        } else {
                            rms >= enter_th
                        };
                        if active {
                            speech_detected = true;
                            last_voice_time = Instant::now();
                        } else if speech_detected
                            && last_voice_time.elapsed().as_secs_f32() >= params.auto_stop_silence_sec
                        {
                            break;
                        }
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if !heard_any_signal
                    && !silent_warn_sent
                    && start_time.elapsed().as_secs_f32() >= MIC_SILENT_WARN_AFTER_SECS
                {
                    silent_warn_sent = true;
                    let _ = app.emit("mic-silent-warning", true);
                }
            }
            Err(_) => break,
        }
    }

    if silent_warn_sent {
        let _ = app.emit("mic-silent-warning", false);
    }
    let _ = app.emit("audio-levels", vec![0.05_f32; BAR_COUNT]);

    if handle.cancel_flag.load(Ordering::Relaxed) {
        on_state("idle");
        return;
    }

    if recorded.len() < (TARGET_SAMPLE_RATE as usize / 4) {
        on_state("idle");
        let _ = app.emit(
            "voice-error",
            "কোনো অডিও রেকর্ড হয়নি — একটু সময় নিয়ে বলুন।".to_string(),
        );
        return;
    }

    on_audio(recorded.clone());
    on_state("processing");

    let is_rewrite = params.rewrite_selected_text.is_some();
    let ctx = TranscribeContext {
        custom_dictionary: &params.custom_dictionary,
        prev_context: None,
        app_tone: &params.app_tone,
        translate_to_english: if is_rewrite {
            false
        } else {
            params.translate_to_english
        },
    };
    let res = rt.block_on(transcribe_with_fallback(
        &recorded,
        &params.engine,
        &params.language,
        &params.groq_key,
        &params.gemini_key,
        params.smart_cleanup,
        false,
        params.auto_fallback,
        &ctx,
    ));

    if let Some(selected) = params.rewrite_selected_text.as_deref() {
        match res {
            Ok(TranscribeOutput {
                text: Some(instruction),
                ..
            }) => {
                let _ = app.emit("voice-info", format!("এডিট নির্দেশনা: {instruction}"));
                match rt.block_on(rewrite_text_with_llm(
                    selected,
                    &instruction,
                    &params.engine,
                    &params.groq_key,
                    &params.gemini_key,
                    &params.custom_dictionary,
                    &params.app_tone,
                )) {
                    Ok((rewritten, used_engine)) => {
                        on_done(TranscriptionPayload {
                            text: rewritten,
                            language: params.language.clone(),
                            is_chunk: false,
                            llm_cleaned: true,
                            engine_used: used_engine,
                            fallback_from: None,
                            is_rewrite: true,
                            translated: false,
                            app_tone: params.app_tone.clone(),
                        });
                    }
                    Err(err) => {
                        let _ = app.emit("voice-error", err);
                    }
                }
            }
            Ok(TranscribeOutput { text: None, .. }) => {
                let _ = app.emit(
                    "voice-error",
                    "এডিট নির্দেশনা স্পষ্ট বোঝা যায়নি — আরেকবার বলুন।".to_string(),
                );
            }
            Err(err) => {
                let _ = app.emit("voice-error", err);
            }
        }
    } else {
        match res {
            Ok(TranscribeOutput {
                text: Some(text),
                llm_cleaned,
                engine_used,
                fallback_from,
            }) => {
                on_done(TranscriptionPayload {
                    text,
                    language: if params.translate_to_english {
                        "en-US".to_string()
                    } else {
                        params.language.clone()
                    },
                    is_chunk: false,
                    llm_cleaned,
                    engine_used,
                    fallback_from,
                    is_rewrite: false,
                    translated: params.translate_to_english,
                    app_tone: params.app_tone.clone(),
                });
            }
            Ok(TranscribeOutput { text: None, .. }) => {
                let _ = app.emit(
                    "voice-error",
                    "কথা স্পষ্ট বোঝা যায়নি — আরেকবার বলুন।".to_string(),
                );
            }
            Err(err) => {
                let _ = app.emit("voice-error", err);
            }
        }
    }

    on_state("idle");
}

fn run_continuous_loop(
    app: &AppHandle,
    rt: &tokio::runtime::Runtime,
    rx: &std::sync::mpsc::Receiver<Vec<i16>>,
    params: &SessionParams,
    handle: &VoiceSessionHandle,
    on_state: StateCallback,
    on_done: DoneCallback,
    on_audio: AudioCallback,
) {
    let pause_sec = params.continuous_pause_sec.clamp(0.75, 3.5);
    let (q_tx, mut q_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<i16>>();

    let app_c = app.clone();
    let params_c = params.clone();
    let cancel_c = handle.cancel_flag.clone();
    let stop_c = handle.stop_flag.clone();
    let done_flag = Arc::new(AtomicBool::new(false));
    let done_c = done_flag.clone();

    // Ordered background consumer so phrases paste in spoken order while listening continues
    // and trailing context carries over across sentences in the same live session.
    let consumer_handle = rt.spawn(async move {
        let mut recent_context = String::new();
        while let Some(phrase_samples) = q_rx.recv().await {
            if cancel_c.load(Ordering::Relaxed) {
                continue;
            }
            on_audio(phrase_samples.clone());
            let _ = app_c.emit("chunk-processing", true);
            let ctx = TranscribeContext {
                custom_dictionary: &params_c.custom_dictionary,
                prev_context: if recent_context.is_empty() {
                    None
                } else {
                    Some(recent_context.as_str())
                },
                app_tone: &params_c.app_tone,
                translate_to_english: params_c.translate_to_english,
            };
            let res = transcribe_with_fallback(
                &phrase_samples,
                &params_c.engine,
                &params_c.language,
                &params_c.groq_key,
                &params_c.gemini_key,
                params_c.smart_cleanup,
                true,
                params_c.auto_fallback,
                &ctx,
            )
            .await;
            let _ = app_c.emit("chunk-processing", false);

            if cancel_c.load(Ordering::Relaxed) {
                continue;
            }
            match res {
                Ok(TranscribeOutput {
                    text: Some(text),
                    llm_cleaned,
                    engine_used,
                    fallback_from,
                }) => {
                    recent_context = update_context_tail(&recent_context, &text, 180);
                    on_done(TranscriptionPayload {
                        text,
                        language: if params_c.translate_to_english {
                            "en-US".to_string()
                        } else {
                            params_c.language.clone()
                        },
                        is_chunk: true,
                        llm_cleaned,
                        engine_used,
                        fallback_from,
                        is_rewrite: false,
                        translated: params_c.translate_to_english,
                        app_tone: params_c.app_tone.clone(),
                    });
                }
                Ok(TranscribeOutput { text: None, .. }) => {}
                Err(err) => {
                    let is_key_err = err.contains("API Key");
                    let _ = app_c.emit("voice-error", err);
                    if is_key_err {
                        stop_c.store(true, Ordering::Relaxed);
                    }
                }
            }
        }
        done_c.store(true, Ordering::Relaxed);
    });

    let start_time = Instant::now();
    let mut frame_buf = Vec::<i16>::with_capacity(640);
    let mut pre_roll: Vec<Vec<i16>> = Vec::with_capacity(8);
    let mut phrase_samples = Vec::<i16>::new();
    let mut in_speech = false;
    let mut speech_start = Instant::now();
    let mut last_voice = Instant::now();
    let mut noise_floor = RollingNoiseFloor::new();
    let mut heard_any_signal = false;
    let mut silent_warn_sent = false;
    let _ = app.emit("mic-silent-warning", false);

    while !handle.stop_flag.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(35)) {
            Ok(chunk) => {
                frame_buf.extend_from_slice(&chunk);
                while frame_buf.len() >= 640 {
                    let slice: Vec<i16> = frame_buf.drain(..640).collect();
                    let (bars, rms) = compute_bars_and_rms(&slice);
                    let _ = app.emit("audio-levels", bars);
                    let elapsed = start_time.elapsed().as_secs_f32();
                    let _ = app.emit("recording-duration", elapsed);

                    if rms >= MIC_SILENT_RMS_THRESHOLD {
                        heard_any_signal = true;
                        if silent_warn_sent {
                            silent_warn_sent = false;
                            let _ = app.emit("mic-silent-warning", false);
                        }
                    } else if !heard_any_signal
                        && !silent_warn_sent
                        && elapsed >= MIC_SILENT_WARN_AFTER_SECS
                    {
                        silent_warn_sent = true;
                        let _ = app.emit("mic-silent-warning", true);
                    }

                    let (enter_th, release_th) = noise_floor.observe(rms, in_speech);
                    let active_voice = if in_speech {
                        rms >= release_th
                    } else {
                        rms >= enter_th
                    };

                    let now = Instant::now();
                    if active_voice {
                        if !in_speech {
                            in_speech = true;
                            speech_start = now;
                            phrase_samples.clear();
                            for pr in pre_roll.drain(..) {
                                phrase_samples.extend_from_slice(&pr);
                            }
                        }
                        phrase_samples.extend_from_slice(&slice);
                        last_voice = now;

                        let phrase_dur = now.duration_since(speech_start).as_secs_f32();
                        if phrase_dur >= HARD_MAX_CONTINUOUS_PHRASE_SECS {
                            // Split at the quietest energy valley in the last 3 seconds instead of mid-word
                            let split_idx = find_valley_split_index(
                                &phrase_samples,
                                TARGET_SAMPLE_RATE as usize * 3,
                            );
                            if split_idx > 0 && split_idx < phrase_samples.len() {
                                let remainder = phrase_samples.split_off(split_idx);
                                let rem_secs = remainder.len() as f32 / TARGET_SAMPLE_RATE as f32;
                                let _ = q_tx.send(std::mem::take(&mut phrase_samples));
                                phrase_samples = remainder;
                                speech_start = now
                                    .checked_sub(Duration::from_secs_f32(rem_secs))
                                    .unwrap_or(now);
                            } else {
                                let _ = q_tx.send(std::mem::take(&mut phrase_samples));
                                speech_start = now;
                            }
                        }
                    } else if in_speech {
                        phrase_samples.extend_from_slice(&slice);
                        let silence_dur = now.duration_since(last_voice).as_secs_f32();
                        let phrase_dur = now.duration_since(speech_start).as_secs_f32();
                        let soft_dip_cut = phrase_dur >= SOFT_MAX_CONTINUOUS_PHRASE_SECS
                            && (silence_dur >= 0.18 || rms < release_th * 0.9);
                        if silence_dur >= pause_sec || soft_dip_cut {
                            if phrase_dur >= 0.35 && !phrase_samples.is_empty() {
                                let _ = q_tx.send(std::mem::take(&mut phrase_samples));
                            } else {
                                phrase_samples.clear();
                            }
                            in_speech = false;
                            if soft_dip_cut {
                                pre_roll.clear();
                                pre_roll.push(slice);
                            }
                        } else if phrase_dur >= HARD_MAX_CONTINUOUS_PHRASE_SECS {
                            let split_idx = find_valley_split_index(
                                &phrase_samples,
                                TARGET_SAMPLE_RATE as usize * 3,
                            );
                            if split_idx > 0 && split_idx < phrase_samples.len() {
                                let remainder = phrase_samples.split_off(split_idx);
                                let rem_secs = remainder.len() as f32 / TARGET_SAMPLE_RATE as f32;
                                let _ = q_tx.send(std::mem::take(&mut phrase_samples));
                                phrase_samples = remainder;
                                speech_start = now
                                    .checked_sub(Duration::from_secs_f32(rem_secs))
                                    .unwrap_or(now);
                            } else {
                                let _ = q_tx.send(std::mem::take(&mut phrase_samples));
                                in_speech = false;
                            }
                        }
                    } else {
                        pre_roll.push(slice);
                        if pre_roll.len() > 6 {
                            pre_roll.remove(0);
                        }
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if !heard_any_signal
                    && !silent_warn_sent
                    && start_time.elapsed().as_secs_f32() >= MIC_SILENT_WARN_AFTER_SECS
                {
                    silent_warn_sent = true;
                    let _ = app.emit("mic-silent-warning", true);
                }
            }
            Err(_) => break,
        }
    }

    if silent_warn_sent {
        let _ = app.emit("mic-silent-warning", false);
    }
    let _ = app.emit("audio-levels", vec![0.05_f32; BAR_COUNT]);

    if handle.cancel_flag.load(Ordering::Relaxed) {
        drop(q_tx);
        let _ = rt.block_on(consumer_handle);
        on_state("idle");
        return;
    }

    if in_speech && phrase_samples.len() >= (TARGET_SAMPLE_RATE as usize * 3) / 10 {
        let _ = q_tx.send(std::mem::take(&mut phrase_samples));
    }

    drop(q_tx);
    if !done_flag.load(Ordering::Relaxed) {
        on_state("processing");
    }
    let _ = rt.block_on(consumer_handle);
    on_state("idle");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_flac_and_wav_encoding() {
        let samples: Vec<i16> = (0..1600)
            .map(|i| ((i as f32 * 0.1).sin() * 12000.0) as i16)
            .collect();
        let wav = encode_wav_bytes(&samples, TARGET_SAMPLE_RATE).expect("wav encode");
        assert_eq!(&wav[..4], b"RIFF");
        assert!(wav.len() > 3200);

        let flac = encode_flac_bytes(&samples, TARGET_SAMPLE_RATE).expect("flac encode");
        assert_eq!(&flac[..4], b"fLaC");
        assert!(!flac.is_empty());
    }

    #[test]
    fn test_resample_and_bars() {
        // 500 Hz speech-band sine wave at 48 kHz -> 16 kHz
        let mono48k: Vec<f32> = (0..4800)
            .map(|i| (2.0 * std::f32::consts::PI * 500.0 * i as f32 / 48_000.0).sin() * 0.4)
            .collect();
        let out16k = resample_to_16k_i16(&mono48k, 48_000);
        assert_eq!(out16k.len(), 1600);

        let (bars, rms) = compute_bars_and_rms(&out16k);
        assert_eq!(bars.len(), BAR_COUNT);
        assert!(rms > 0.2, "speech-band RMS should pass cleanly, got {rms}");
    }

    #[test]
    fn test_audio_preprocessor_highpass_and_antialiasing() {
        // 1) Low-frequency 30 Hz hum should be heavily attenuated by 80 Hz high-pass
        let hum48k: Vec<f32> = (0..9600)
            .map(|i| (2.0 * std::f32::consts::PI * 30.0 * i as f32 / 48_000.0).sin() * 0.5)
            .collect();
        let hum_out = resample_to_16k_i16(&hum48k, 48_000);
        let hum_rms = calc_rms_i16(&hum_out[hum_out.len() / 2..]);
        assert!(hum_rms < 0.08, "30 Hz hum should be attenuated, got {hum_rms}");

        // 2) Ultrasonic 15 kHz tone should be strongly attenuated before 16 kHz downsample
        let alias48k: Vec<f32> = (0..9600)
            .map(|i| (2.0 * std::f32::consts::PI * 15_000.0 * i as f32 / 48_000.0).sin() * 0.5)
            .collect();
        let alias_out = resample_to_16k_i16(&alias48k, 48_000);
        let alias_rms = calc_rms_i16(&alias_out[alias_out.len() / 2..]);
        assert!(alias_rms < 0.09, "15 kHz tone should be anti-aliased, got {alias_rms}");
    }

    #[test]
    fn test_rolling_noise_floor_adaptation() {
        let mut nf = RollingNoiseFloor::new();
        // Start noisy (e.g., loud cough in initial frames), then settle to quiet room
        for _ in 0..6 {
            nf.observe(0.02, false);
        }
        let (high_th, _) = nf.observe(0.02, false);
        for _ in 0..35 {
            nf.observe(0.002, false);
        }
        let (low_th, low_rel) = nf.observe(0.002, false);
        assert!(low_th < high_th, "floor should adapt downward: {low_th} vs {high_th}");
        assert!(low_rel < low_th, "hysteresis release should be below enter threshold");
    }

    #[test]
    fn test_whisper_hallucination_filter() {
        let short_quiet = vec![100_i16; 6400]; // 0.4s, low RMS
        let loud_long: Vec<i16> = (0..19200)
            .map(|i| ((i as f32 * 0.1).sin() * 8000.0) as i16)
            .collect(); // 1.2s, loud RMS

        assert!(is_whisper_hallucination("...", &loud_long, TARGET_SAMPLE_RATE));
        assert!(is_whisper_hallucination("সাবস্ক্রাইব করুন।", &loud_long, TARGET_SAMPLE_RATE));
        assert!(is_whisper_hallucination("Thanks for watching!", &loud_long, TARGET_SAMPLE_RATE));
        assert!(is_whisper_hallucination("ধন্যবাদ।", &short_quiet, TARGET_SAMPLE_RATE));
        assert!(is_whisper_hallucination("ধন্যবাদ ধন্যবাদ ধন্যবাদ ধন্যবাদ ধন্যবাদ", &loud_long, TARGET_SAMPLE_RATE));
        assert!(!is_whisper_hallucination("ধন্যবাদ।", &loud_long, TARGET_SAMPLE_RATE));
        assert!(!is_whisper_hallucination("আমি এখন বাসায় যাচ্ছি।", &loud_long, TARGET_SAMPLE_RATE));
    }

    #[test]
    fn test_strip_wrapping_quotes_and_valley_split() {
        assert_eq!(strip_wrapping_quotes("“হ্যালো বিশ্ব”"), "হ্যালো বিশ্ব");
        assert_eq!(strip_wrapping_quotes("\"hello\""), "hello");
        assert_eq!(strip_wrapping_quotes("সে বলল \"ঠিক আছে"), "সে বলল \"ঠিক আছে");

        let mut buf = vec![8000_i16; 16000];
        for s in &mut buf[6000..8000] {
            *s = 10; // silent valley
        }
        let split = find_valley_split_index(&buf, 16000);
        assert!(split >= 6000 && split <= 8000, "split was {split}");
    }

    #[test]
    fn test_engine_fallback_chain() {
        assert_eq!(
            build_engine_chain("gemini", "gsk_123", "AIza_123", true),
            vec!["gemini", "groq", "google"]
        );
        assert_eq!(
            build_engine_chain("gemini", "", "AIza_123", true),
            vec!["gemini", "google"]
        );
        assert_eq!(
            build_engine_chain("groq", "gsk_123", "", false),
            vec!["groq"]
        );
        assert_eq!(
            build_engine_chain("google", "gsk_123", "AIza_123", true),
            vec!["google", "gemini", "groq"]
        );
        assert_eq!(
            build_engine_chain("webspeech", "gsk_123", "AIza_123", true),
            vec!["groq", "google", "gemini"]
        );
        assert_eq!(
            build_engine_chain("webspeech", "", "", true),
            vec!["google"]
        );
    }

    #[test]
    fn test_context_tail_and_prompts() {
        let ctx = update_context_tail(
            "আমি আজকে সিলেট থেকে ঢাকা যাচ্ছি।",
            "বিকেলে মিটিং আছে এবং সবাই সময়মতো থাকবে।",
            36,
        );
        assert!(ctx.chars().count() <= 36);
        assert!(ctx.contains("সময়মতো থাকবে।"));

        let groq_p = build_groq_polish_prompt(
            "bn-en",
            "ঢাকা, Tauri",
            Some("আগের বাক্য"),
            "formal",
            false,
        );
        assert!(groq_p.contains("Bilingual"));
        assert!(groq_p.contains("ঢাকা, Tauri"));
        assert!(groq_p.contains("আগের বাক্য"));
        assert!(groq_p.contains("অফিসিয়াল"));

        let gem_p = build_gemini_instruction(
            "bn-BD",
            true,
            "চট্টগ্রাম",
            Some("প্রথম বাক্য"),
            "casual",
            false,
        );
        assert!(gem_p.contains("সেল্ফ-কারেকশন") || gem_p.contains("করিমকে পাঠাও"));
        assert!(gem_p.contains("চট্টগ্রাম"));
        assert!(gem_p.contains("প্রথম বাক্য"));
        assert!(gem_p.contains("মেসেঞ্জার"));

        let tr_p = build_gemini_instruction("bn-BD", true, "Tauri", None, "code", true);
        assert!(tr_p.contains("translate"));
        assert!(tr_p.contains("Code editor"));
    }
}

