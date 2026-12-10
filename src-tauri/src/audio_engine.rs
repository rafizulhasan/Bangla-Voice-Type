use std::collections::HashSet;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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
const MAX_CONTINUOUS_PHRASE_SECS: f32 = 24.0;

#[derive(Debug, Clone, Serialize)]
pub struct TranscriptionPayload {
    pub text: String,
    pub language: String,
    pub is_chunk: bool,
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

/// Resample mono f32 [-1.0, 1.0] from `src_rate` to `16000 Hz` and convert to `i16`.
fn resample_to_16k_i16(mono: &[f32], src_rate: u32) -> Vec<i16> {
    if mono.is_empty() {
        return Vec::new();
    }
    if src_rate == TARGET_SAMPLE_RATE {
        return mono
            .iter()
            .map(|&s| (s.clamp(-1.0, 1.0) * 32767.0) as i16)
            .collect();
    }

    let ratio = src_rate as f64 / TARGET_SAMPLE_RATE as f64;
    let out_len = ((mono.len() as f64) / ratio).floor() as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_pos = i as f64 * ratio;
        let idx = src_pos.floor() as usize;
        let frac = (src_pos - idx as f64) as f32;
        let s0 = mono[idx];
        let s1 = mono.get(idx + 1).copied().unwrap_or(s0);
        let interp = s0 + (s1 - s0) * frac;
        out.push((interp.clamp(-1.0, 1.0) * 32767.0) as i16);
    }
    out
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

    // Hann window + FFT
    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(n);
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

pub async fn test_engine_api_key(engine: &str, api_key: &str) -> Result<String, String> {
    let key = api_key.trim();
    if key.is_empty() {
        return Err("অনুগ্রহ করে প্রথমে API Key লিখুন।".to_string());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("HTTP ক্লায়েন্ট ত্রুটি: {e}"))?;

    match engine {
        "groq" => {
            let resp = client
                .get("https://api.groq.com/openai/v1/models")
                .bearer_auth(key)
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
) -> Result<Option<String>, String> {
    match engine {
        "groq" => transcribe_groq(samples, lang, groq_key, smart_cleanup, silent_unknown).await,
        "gemini" => transcribe_gemini(samples, lang, gemini_key, smart_cleanup, silent_unknown).await,
        _ => transcribe_google(samples, lang, silent_unknown).await,
    }
}

async fn transcribe_google(
    samples: &[i16],
    lang: &str,
    silent_unknown: bool,
) -> Result<Option<String>, String> {
    let flac_bytes = encode_flac_bytes(samples, TARGET_SAMPLE_RATE)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| format!("HTTP ত্রুটি: {e}"))?;

    // Public Chromium speech endpoint identical to SpeechRecognition's recognize_google()
    let resp = client
        .post("https://www.google.com/speech-api/v2/recognize")
        .query(&[
            ("client", "chromium"),
            ("lang", lang),
            ("key", "AIzaSyBOti4mM-6x9WDnZIjIeyEU21OpBXqWBgw"),
            ("pFilter", "0"),
        ])
        .header("Content-Type", format!("audio/x-flac; rate={TARGET_SAMPLE_RATE}"))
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
                                    return Ok(Some(clean.to_string()));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if silent_unknown {
        Ok(None)
    } else {
        Err("কথা স্পষ্ট বোঝা যায়নি — আরেকবার বলুন।".to_string())
    }
}

async fn polish_with_groq_llm(
    client: &reqwest::Client,
    raw_text: &str,
    lang: &str,
    api_key: &str,
) -> String {
    if raw_text.split_whitespace().count() < 3 {
        return raw_text.to_string();
    }
    let sys_prompt = if lang.starts_with("en") {
        "You are a speech-to-text cleanup assistant. Fix stutters, accidental repeated words, \
         filler sounds, and spoken self-corrections while preserving the speaker's exact meaning and tone. \
         Add clean punctuation. Output ONLY the cleaned text with zero explanation."
    } else {
        "তুমি একজন বাংলা স্পিচ-টু-টেক্সট ক্লিনআপ অ্যাসিস্ট্যান্ট। বক্তার কথার মধ্যে অপ্রয়োজনীয় পুনরাবৃত্তি, \
         থেমে যাওয়া অসম্পূর্ণ শব্দ ও মুখের জড়তা বাদ দিয়ে মূল অর্থ অক্ষুণ্ণ রেখে পরিষ্কার ও স্বাভাবিক প্রমিত বাংলায় গুছিয়ে লেখো \
         (প্রয়োজনীয় দাঁড়ি, কমা, প্রশ্নবোধক চিহ্নসহ)। ইংরেজি শব্দ বললে স্বাভাবিকভাবে রাখো। \
         শুধুমাত্র পরিষ্কার লেখাটি দাও—কোনো ভূমিকা বা বাড়তি কথা লিখবে না।"
    };

    let body = serde_json::json!({
        "model": "llama-3.1-8b-instant",
        "temperature": 0.1,
        "max_tokens": 512,
        "messages": [
            {"role": "system", "content": sys_prompt},
            {"role": "user", "content": raw_text},
        ]
    });

    if let Ok(resp) = client
        .post("https://api.groq.com/openai/v1/chat/completions")
        .bearer_auth(api_key)
        .json(&body)
        .timeout(Duration::from_secs(8))
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(val) = resp.json::<serde_json::Value>().await {
                if let Some(txt) = val["choices"][0]["message"]["content"].as_str() {
                    let cleaned = txt.trim().trim_matches(|c| matches!(c, '"' | '“' | '”'));
                    if !cleaned.is_empty() {
                        return cleaned.to_string();
                    }
                }
            }
        }
    }

    raw_text.to_string()
}

async fn transcribe_groq(
    samples: &[i16],
    lang: &str,
    api_key: &str,
    smart_cleanup: bool,
    silent_unknown: bool,
) -> Result<Option<String>, String> {
    let key = api_key.trim();
    if key.is_empty() {
        return Err("Groq API Key সেট করা নেই — সেটিংস থেকে ফ্রি Key দিন।".to_string());
    }

    let wav_bytes = encode_wav_bytes(samples, TARGET_SAMPLE_RATE)?;
    let iso_lang = if lang.starts_with("en") { "en" } else { "bn" };
    let prompt = if iso_lang == "en" {
        "Transcribe clearly in natural English."
    } else {
        "বাংলাদেশের প্রমিত বাংলায় স্পষ্টভাবে লিখুন। যেমন: আমি বাংলায় কথা বলছি।"
    };

    let file_part = Part::bytes(wav_bytes)
        .file_name("speech.wav")
        .mime_str("audio/wav")
        .map_err(|e| format!("ফর্ম ত্রুটি: {e}"))?;

    let form = Form::new()
        .part("file", file_part)
        .text("model", "whisper-large-v3-turbo")
        .text("language", iso_lang.to_string())
        .text("response_format", "json")
        .text("temperature", "0")
        .text("prompt", prompt.to_string());

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(25))
        .build()
        .map_err(|e| format!("HTTP ত্রুটি: {e}"))?;

    let resp = client
        .post("https://api.groq.com/openai/v1/audio/transcriptions")
        .bearer_auth(key)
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
        if text.is_empty()
            || (matches!(text.as_str(), "..." | "." | "।" | "ধন্যবাদ।" | "Thank you.")
                && samples.len() < (TARGET_SAMPLE_RATE as usize * 7) / 10)
        {
            return if silent_unknown {
                Ok(None)
            } else {
                Err("কথা স্পষ্ট বোঝা যায়নি — আরেকবার বলুন।".to_string())
            };
        }
        let final_text = if smart_cleanup {
            polish_with_groq_llm(&client, &text, lang, key).await
        } else {
            text
        };
        return Ok(Some(final_text));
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
) -> Result<Option<String>, String> {
    let key = api_key.trim();
    if key.is_empty() {
        return Err("Gemini API Key সেট করা নেই — সেটিংস থেকে ফ্রি Key দিন।".to_string());
    }

    let wav_bytes = encode_wav_bytes(samples, TARGET_SAMPLE_RATE)?;
    let wav_b64 = base64::engine::general_purpose::STANDARD.encode(wav_bytes);

    let instruction = if lang.starts_with("en") {
        if smart_cleanup {
            "Listen to the audio and produce clean, natural written English: remove stutters, \
             accidental repetitions, filler sounds, and false starts while keeping the exact meaning. \
             Add clean punctuation. Output ONLY the final text with no quotes or explanation. \
             If there is no intelligible speech, output nothing."
        } else {
            "Transcribe the spoken audio accurately in natural English with clean punctuation. \
             Output ONLY the transcribed text with no quotes, markdown, or explanation. \
             If there is no intelligible speech, output nothing."
        }
    } else if smart_cleanup {
        "অডিওটি শুনে বাংলাদেশের স্বাভাবিক ও শুদ্ধ বাংলা হরফে নিখুঁতভাবে গুছিয়ে লেখো। \
         কথার মধ্যে অপ্রয়োজনীয় পুনরাবৃত্তি, কেটে যাওয়া অসম্পূর্ণ শব্দ, থতমত বা ভুল করে বলে পরে সংশোধন করা অংশ বাদ দিয়ে \
         বক্তার মূল বার্তাটি পরিষ্কার ও সাবলীলভাবে (সঠিক দাঁড়ি, কমা, প্রশ্নবোধক চিহ্নসহ) লেখো। \
         কেউ ইংরেজি শব্দ বললে সেটি স্বাভাবিকভাবে রাখো। \
         শুধুমাত্র চূড়ান্ত লেখাটি দাও—কোনো ভূমিকা, কোটেশন বা বাড়তি কথা লিখবে না। \
         কোনো স্পষ্ট কথা না থাকলে ফাঁকা আউটপুট দাও।"
    } else {
        "অডিওতে বলা কথাটি বাংলাদেশের স্বাভাবিক ও শুদ্ধ বাংলা হরফে নিখুঁতভাবে ট্রান্সক্রাইব করো \
         (প্রয়োজনীয় দাঁড়ি, কমা, প্রশ্নবোধক চিহ্নসহ)। কেউ ইংরেজি শব্দ বললে সেটি স্বাভাবিকভাবে রাখো। \
         শুধুমাত্র ট্রান্সক্রাইব করা লেখাটি দাও—কোনো ভূমিকা, কোটেশন বা বাড়তি কথা লিখবে না। \
         কোনো স্পষ্ট কথা না থাকলে ফাঁকা আউটপুট দাও।"
    };

    let payload = serde_json::json!({
        "contents": [{
            "parts": [
                {"text": instruction},
                {"inline_data": {"mime_type": "audio/wav", "data": wav_b64}}
            ]
        }],
        "generationConfig": {"temperature": 0.1}
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(25))
        .build()
        .map_err(|e| format!("HTTP ত্রুটি: {e}"))?;

    let mut last_err = "Gemini সার্ভার থেকে উত্তর পাওয়া যায়নি।".to_string();
    for model_name in ["gemini-2.5-flash", "gemini-2.0-flash"] {
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{model_name}:generateContent"
        );
        let resp = client
            .post(url)
            .query(&[("key", key)])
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
                    Ok(None)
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
            let cleaned = out.trim();
            if cleaned.is_empty() {
                return if silent_unknown {
                    Ok(None)
                } else {
                    Err("কথা স্পষ্ট বোঝা যায়নি — আরেকবার বলুন।".to_string())
                };
            }
            return Ok(Some(cleaned.to_string()));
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
    pub input_device_name: Option<String>,
}

pub struct VoiceSessionHandle {
    pub stop_flag: Arc<AtomicBool>,
    pub cancel_flag: Arc<AtomicBool>,
}

pub type StateCallback = Arc<dyn Fn(&str) + Send + Sync + 'static>;
pub type DoneCallback = Arc<dyn Fn(TranscriptionPayload) + Send + Sync + 'static>;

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
        SampleFormat::F32 => device.build_input_stream(
            &stream_cfg,
            move |data: &[f32], _| {
                let mut mono = Vec::with_capacity(data.len() / channels.max(1));
                for frame in data.chunks(channels.max(1)) {
                    let sum: f32 = frame.iter().sum();
                    mono.push(sum / channels.max(1) as f32);
                }
                let resampled = resample_to_16k_i16(&mono, src_rate);
                if !resampled.is_empty() {
                    let _ = tx.send(resampled);
                }
            },
            |_| {},
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            &stream_cfg,
            move |data: &[i16], _| {
                let mut mono = Vec::with_capacity(data.len() / channels.max(1));
                for frame in data.chunks(channels.max(1)) {
                    let sum: f32 = frame.iter().map(|&s| s as f32 / 32768.0).sum();
                    mono.push(sum / channels.max(1) as f32);
                }
                let resampled = resample_to_16k_i16(&mono, src_rate);
                if !resampled.is_empty() {
                    let _ = tx.send(resampled);
                }
            },
            |_| {},
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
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
                let resampled = resample_to_16k_i16(&mono, src_rate);
                if !resampled.is_empty() {
                    let _ = tx.send(resampled);
                }
            },
            |_| {},
            None,
        ),
        _ => return Err("অসমর্থিত মাইক্রোফোন অডিও ফরম্যাট।".to_string()),
    }
    .map_err(|_| "মাইক্রোফোন চালু করা যায়নি — সেটিংস থেকে সঠিক মাইক্রোফোন সিলেক্ট করুন।".to_string())?;

    stream
        .play()
        .map_err(|_| "মাইক্রোফোন রেকর্ডিং শুরু করা যায়নি।".to_string())?;

    Ok((stream, rx))
}

pub fn run_recording_session<FState, FDone>(
    app: AppHandle,
    params: SessionParams,
    handle: VoiceSessionHandle,
    on_state_change: FState,
    on_transcription: FDone,
) where
    FState: Fn(&str) + Send + Sync + 'static,
    FDone: Fn(TranscriptionPayload) + Send + Sync + 'static,
{
    let on_state: StateCallback = Arc::new(on_state_change);
    let on_done: DoneCallback = Arc::new(on_transcription);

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

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("Failed to create async runtime");

        if params.dictation_mode == "continuous" {
            run_continuous_loop(&app, &rt, &rx, &params, &handle, on_state, on_done);
        } else {
            run_single_loop(&app, &rt, &rx, &params, &handle, on_state, on_done);
        }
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
) {
    let mut recorded = Vec::<i16>::new();
    let mut level_buf = Vec::<i16>::with_capacity(640);
    let start_time = Instant::now();
    let mut speech_detected = false;
    let mut last_voice_time = Instant::now();
    let mut last_ui_emit = Instant::now();

    while !handle.stop_flag.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(35)) {
            Ok(chunk) => {
                recorded.extend_from_slice(&chunk);
                level_buf.extend_from_slice(&chunk);

                if level_buf.len() >= 640 && last_ui_emit.elapsed() >= Duration::from_millis(38) {
                    let (bars, rms) = compute_bars_and_rms(&level_buf);
                    let _ = app.emit("audio-levels", bars);
                    let _ = app.emit("recording-duration", start_time.elapsed().as_secs_f32());
                    last_ui_emit = Instant::now();
                    level_buf.clear();

                    if params.auto_stop_silence_sec > 0.0 {
                        if rms > 0.015 {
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
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => break,
        }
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

    on_state("processing");
    let res = rt.block_on(transcribe_audio(
        &recorded,
        &params.engine,
        &params.language,
        &params.groq_key,
        &params.gemini_key,
        params.smart_cleanup,
        false,
    ));

    match res {
        Ok(Some(text)) => {
            on_done(TranscriptionPayload {
                text,
                language: params.language.clone(),
                is_chunk: false,
            });
        }
        Ok(None) => {
            let _ = app.emit(
                "voice-error",
                "কথা স্পষ্ট বোঝা যায়নি — আরেকবার বলুন।".to_string(),
            );
        }
        Err(err) => {
            let _ = app.emit("voice-error", err);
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
    let consumer_handle = rt.spawn(async move {
        while let Some(phrase_samples) = q_rx.recv().await {
            if cancel_c.load(Ordering::Relaxed) {
                continue;
            }
            let _ = app_c.emit("chunk-processing", true);
            let res = transcribe_audio(
                &phrase_samples,
                &params_c.engine,
                &params_c.language,
                &params_c.groq_key,
                &params_c.gemini_key,
                params_c.smart_cleanup,
                true,
            )
            .await;
            let _ = app_c.emit("chunk-processing", false);

            if cancel_c.load(Ordering::Relaxed) {
                continue;
            }
            match res {
                Ok(Some(text)) => {
                    on_done(TranscriptionPayload {
                        text,
                        language: params_c.language.clone(),
                        is_chunk: true,
                    });
                }
                Ok(None) => {}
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
    let mut noise_samples = Vec::<f32>::with_capacity(6);
    let mut speech_threshold = 0.015_f32;

    while !handle.stop_flag.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(35)) {
            Ok(chunk) => {
                frame_buf.extend_from_slice(&chunk);
                while frame_buf.len() >= 640 {
                    let slice: Vec<i16> = frame_buf.drain(..640).collect();
                    let (bars, rms) = compute_bars_and_rms(&slice);
                    let _ = app.emit("audio-levels", bars);
                    let _ = app.emit("recording-duration", start_time.elapsed().as_secs_f32());

                    if noise_samples.len() < 6 {
                        noise_samples.push(rms);
                        if noise_samples.len() == 6 {
                            let mut sorted = noise_samples.clone();
                            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
                            let median = sorted[sorted.len() / 2];
                            speech_threshold = (median * 2.4 + 0.006).clamp(0.012, 0.045);
                        }
                    }

                    let now = Instant::now();
                    if rms >= speech_threshold {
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
                    } else if in_speech {
                        phrase_samples.extend_from_slice(&slice);
                        let silence_dur = now.duration_since(last_voice).as_secs_f32();
                        let phrase_dur = now.duration_since(speech_start).as_secs_f32();
                        if silence_dur >= pause_sec || phrase_dur >= MAX_CONTINUOUS_PHRASE_SECS {
                            if phrase_dur >= 0.35 && !phrase_samples.is_empty() {
                                let _ = q_tx.send(std::mem::take(&mut phrase_samples));
                            } else {
                                phrase_samples.clear();
                            }
                            in_speech = false;
                        }
                    } else {
                        pre_roll.push(slice);
                        if pre_roll.len() > 6 {
                            pre_roll.remove(0);
                        }
                    }

                    if in_speech
                        && Instant::now().duration_since(speech_start).as_secs_f32()
                            >= MAX_CONTINUOUS_PHRASE_SECS
                    {
                        let _ = q_tx.send(std::mem::take(&mut phrase_samples));
                        speech_start = Instant::now();
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => break,
        }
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
        let mono48k = vec![0.25_f32; 4800];
        let out16k = resample_to_16k_i16(&mono48k, 48_000);
        assert_eq!(out16k.len(), 1600);

        let (bars, rms) = compute_bars_and_rms(&out16k);
        assert_eq!(bars.len(), BAR_COUNT);
        assert!(rms > 0.2);
    }
}

