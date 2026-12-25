use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, Notify};

use crate::audio_engine::{
    shared_runtime, smart_autofix_text, update_context_tail, DoneCallback, StateCallback,
    TranscriptionPayload,
};
use crate::typer::{apply_custom_replacements, normalize_tech_terms};

pub const DEFAULT_WEBSPEECH_PORT: u16 = 47892;
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct WebSpeechStatus {
    pub connected: bool,
    pub supported: bool,
    pub mic_ready: bool,
    pub url: String,
    pub port: u16,
    pub server_running: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WebSpeechInterimEvent {
    pub final_text: String,
    pub interim_text: String,
    pub display_text: String,
    pub is_final: bool,
    pub speed_mode: String,
}

#[derive(Debug, Clone)]
pub struct WebSpeechSessionParams {
    pub language: String,
    pub dictation_mode: String, // "single" | "continuous"
    pub speed_mode: String,     // "fast" | "smart"
    pub tech_term_fix: bool,
    pub groq_key: String,
    pub gemini_key: String,
    pub custom_dictionary: String,
    pub app_tone: String,
    pub translate_to_english: bool,
}

struct ActiveSession {
    session_id: String,
    mode: String,
    lang: String,
    speed_mode: String,
    params: WebSpeechSessionParams,
    final_accumulated: String,
    last_interim: String,
    cancelled: bool,
    stopping: bool,
    flush_notify: Arc<Notify>,
    chunk_tx: Option<mpsc::UnboundedSender<String>>,
    worker_done: Option<Arc<Notify>>,
    on_state: StateCallback,
}

#[derive(Debug, Deserialize)]
struct StatusBody {
    #[serde(default)]
    supported: bool,
    #[serde(default)]
    mic_ready: bool,
}

#[derive(Debug, Deserialize)]
struct ResultBody {
    session_id: String,
    #[serde(default)]
    is_final: bool,
    #[serde(default)]
    final_text: String,
    #[serde(default)]
    interim_text: String,
}

#[derive(Debug, Deserialize)]
struct SessionOnlyBody {
    session_id: String,
}

#[derive(Debug, Deserialize)]
struct ErrorBody {
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

pub struct WebSpeechBridge {
    port: u16,
    token: String,
    server_running: AtomicBool,
    connected_clients: AtomicUsize,
    helper_supported: AtomicBool,
    helper_mic_ready: AtomicBool,
    last_seen_ms: AtomicU64,
    session_counter: AtomicU64,
    cmd_tx: broadcast::Sender<String>,
    active_session: Mutex<Option<ActiveSession>>,
    app: Mutex<Option<AppHandle>>,
}

struct SseClientGuard {
    bridge: Arc<WebSpeechBridge>,
}

impl Drop for SseClientGuard {
    fn drop(&mut self) {
        let prev = self.bridge.connected_clients.fetch_sub(1, Ordering::SeqCst);
        let mut stale_session = None;
        if prev <= 1 {
            self.bridge.helper_mic_ready.store(false, Ordering::SeqCst);
            let mut guard = self.bridge.active_session.lock().unwrap();
            if guard.is_some() {
                stale_session = guard.take();
            }
        }
        if let Some(sess) = stale_session {
            drop(sess.chunk_tx);
            sess.flush_notify.notify_waiters();
            self.bridge.emit_interim(WebSpeechInterimEvent {
                final_text: String::new(),
                interim_text: String::new(),
                display_text: String::new(),
                is_final: true,
                speed_mode: sess.speed_mode,
            });
            self.bridge.emit_fixing(false);
            (sess.on_state)("idle");
            if let Some(app) = self.bridge.app.lock().unwrap().as_ref() {
                let _ = app.emit(
                    "voice-error",
                    "Chrome হেল্পার ট্যাব বন্ধ হয়ে গেছে — আবার খুলুন অথবা অন্য ইঞ্জিনে যান।"
                        .to_string(),
                );
            }
        }
        self.bridge.emit_status();
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn generate_session_token() -> String {
    let mut h1 = RandomState::new().build_hasher();
    h1.write_u32(std::process::id());
    h1.write_u64(now_epoch_ms());
    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(h1.finish().rotate_left(17));
    h2.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(42),
    );
    format!("{:016x}{:016x}", h1.finish(), h2.finish())
}

pub fn webspeech_lang_code(app_lang: &str) -> &'static str {
    match app_lang {
        "bn-IN" => "bn-IN",
        "en-US" => "en-US",
        // Google WebSpeech handles Bangla + common English words nicely under bn-BD
        _ => "bn-BD",
    }
}

/// Join finalized text and trailing interim text without duplicating an overlapping suffix/prefix.
pub fn merge_final_and_interim(final_acc: &str, interim: &str) -> String {
    let f = final_acc.trim();
    let i = interim.trim();
    if f.is_empty() {
        return i.to_string();
    }
    if i.is_empty() {
        return f.to_string();
    }
    if f.ends_with(i) {
        return f.to_string();
    }
    format!("{f} {i}")
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedHttpRequest {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl ParsedHttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn query_param(&self, key: &str) -> Option<&str> {
        for pair in self.query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == key {
                    return Some(v);
                }
            }
        }
        None
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

fn parse_http_headers(raw_head: &str) -> Option<(String, String, String, Vec<(String, String)>, usize)> {
    let mut lines = raw_head.split("\r\n");
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target, String::new()),
    };

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse::<usize>().ok()?;
            }
            headers.push((key, val));
        }
    }

    Some((method, path, query, headers, content_length))
}

async fn read_http_request(stream: &mut TcpStream) -> Option<ParsedHttpRequest> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            return None;
        }
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let raw_head = std::str::from_utf8(&buf[..header_end - 4]).ok()?;
    let (method, path, query, headers, content_length) = parse_http_headers(raw_head)?;
    if content_length > MAX_HTTP_BODY_BYTES {
        return None;
    }

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    if body.len() < content_length {
        return None;
    }
    body.truncate(content_length);

    Some(ParsedHttpRequest {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn is_valid_origin(origin: Option<&str>, port: u16) -> bool {
    match origin {
        None => true,
        Some(o) => {
            o == format!("http://127.0.0.1:{port}") || o == format!("http://localhost:{port}")
        }
    }
}

async fn send_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) {
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    if !body.is_empty() {
        let _ = stream.write_all(body).await;
    }
    let _ = stream.flush().await;
}

impl WebSpeechBridge {
    pub fn new(port: u16) -> Arc<Self> {
        let safe_port = port.max(1024);
        let (cmd_tx, _) = broadcast::channel(32);
        Arc::new(Self {
            port: safe_port,
            token: generate_session_token(),
            server_running: AtomicBool::new(false),
            connected_clients: AtomicUsize::new(0),
            helper_supported: AtomicBool::new(true),
            helper_mic_ready: AtomicBool::new(false),
            last_seen_ms: AtomicU64::new(0),
            session_counter: AtomicU64::new(1),
            cmd_tx,
            active_session: Mutex::new(None),
            app: Mutex::new(None),
        })
    }

    pub fn helper_url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    pub fn status(&self) -> WebSpeechStatus {
        let clients = self.connected_clients.load(Ordering::SeqCst);
        let supported = self.helper_supported.load(Ordering::SeqCst);
        let mic_ready = self.helper_mic_ready.load(Ordering::SeqCst);
        WebSpeechStatus {
            connected: clients > 0 && supported,
            supported,
            mic_ready,
            url: self.helper_url(),
            port: self.port,
            server_running: self.server_running.load(Ordering::SeqCst),
        }
    }

    pub fn is_helper_ready(&self) -> bool {
        self.server_running.load(Ordering::SeqCst)
            && self.connected_clients.load(Ordering::SeqCst) > 0
            && self.helper_supported.load(Ordering::SeqCst)
    }

    pub fn start_server(self: &Arc<Self>, app: AppHandle) {
        *self.app.lock().unwrap() = Some(app);
        let bridge = self.clone();
        let addr = format!("127.0.0.1:{}", self.port);

        shared_runtime().spawn(async move {
            let listener = match TcpListener::bind(&addr).await {
                Ok(l) => l,
                Err(_) => {
                    bridge.server_running.store(false, Ordering::SeqCst);
                    bridge.emit_status();
                    return;
                }
            };
            bridge.server_running.store(true, Ordering::SeqCst);
            bridge.emit_status();

            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let b = bridge.clone();
                tokio::spawn(async move {
                    handle_connection(b, stream).await;
                });
            }
        });
    }

    fn emit_status(&self) {
        if let Some(app) = self.app.lock().unwrap().as_ref() {
            let _ = app.emit("webspeech-status", self.status());
        }
    }

    fn emit_interim(&self, ev: WebSpeechInterimEvent) {
        if let Some(app) = self.app.lock().unwrap().as_ref() {
            let _ = app.emit("webspeech-interim", ev);
        }
    }

    fn emit_fixing(&self, busy: bool) {
        if let Some(app) = self.app.lock().unwrap().as_ref() {
            let _ = app.emit("webspeech-fixing", busy);
        }
    }

    fn broadcast_cmd(&self, payload: serde_json::Value) {
        if let Ok(json) = serde_json::to_string(&payload) {
            let _ = self.cmd_tx.send(json);
        }
    }

    /// Start a live WebSpeech session through the connected Chrome helper tab.
    /// Returns `Err(...)` if the helper isn't connected so the caller can auto-fallback.
    pub fn start_session(
        self: &Arc<Self>,
        params: WebSpeechSessionParams,
        on_state: StateCallback,
        on_done: DoneCallback,
    ) -> Result<(), String> {
        if !self.is_helper_ready() {
            return Err("Chrome হেল্পার ট্যাব খোলা নেই।".to_string());
        }

        let seq = self.session_counter.fetch_add(1, Ordering::Relaxed);
        let session_id = format!("ws_{seq}_{}", now_epoch_ms());
        let ws_lang = webspeech_lang_code(&params.language).to_string();

        let flush_notify = Arc::new(Notify::new());
        let (chunk_tx, chunk_rx) = if params.dictation_mode == "continuous" {
            let (tx, rx) = mpsc::unbounded_channel::<String>();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let worker_done = if chunk_rx.is_some() {
            Some(Arc::new(Notify::new()))
        } else {
            None
        };

        if let Some(mut rx) = chunk_rx {
            let bridge_w = self.clone();
            let params_w = params.clone();
            let done_w = on_done.clone();
            let wdone = worker_done.clone().expect("worker_done present");
            shared_runtime().spawn(async move {
                let mut recent_ctx = String::new();
                while let Some(raw_sentence) = rx.recv().await {
                    let is_cancelled = bridge_w
                        .active_session
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|s| s.cancelled)
                        .unwrap_or(true);
                    if is_cancelled {
                        continue;
                    }
                    let payload = finalize_webspeech_text(
                        &bridge_w,
                        &raw_sentence,
                        &params_w,
                        if recent_ctx.is_empty() {
                            None
                        } else {
                            Some(recent_ctx.as_str())
                        },
                        true,
                    )
                    .await;

                    if let Some(p) = payload {
                        recent_ctx = update_context_tail(&recent_ctx, &p.text, 180);
                        done_w(p);
                    }
                }
                wdone.notify_waiters();
            });
        }

        {
            let mut active = self.active_session.lock().unwrap();
            *active = Some(ActiveSession {
                session_id: session_id.clone(),
                mode: params.dictation_mode.clone(),
                lang: ws_lang.clone(),
                speed_mode: params.speed_mode.clone(),
                params: params.clone(),
                final_accumulated: String::new(),
                last_interim: String::new(),
                cancelled: false,
                stopping: false,
                flush_notify,
                chunk_tx,
                worker_done,
                on_state: on_state.clone(),
            });
        }

        on_state("recording");
        self.emit_interim(WebSpeechInterimEvent {
            final_text: String::new(),
            interim_text: String::new(),
            display_text: String::new(),
            is_final: false,
            speed_mode: params.speed_mode.clone(),
        });

        self.broadcast_cmd(serde_json::json!({
            "type": "start",
            "session_id": session_id,
            "lang": ws_lang,
            "mode": params.dictation_mode,
        }));

        // Keep callback referenced cleanly for stop_session in single mode
        let _ = on_done;
        Ok(())
    }

    pub fn stop_session(self: &Arc<Self>, on_done: DoneCallback) {
        let extracted = {
            let mut guard = self.active_session.lock().unwrap();
            let Some(sess) = guard.as_mut() else {
                return;
            };
            if sess.stopping {
                return;
            }
            sess.stopping = true;
            (
                sess.session_id.clone(),
                sess.mode.clone(),
                sess.flush_notify.clone(),
                sess.on_state.clone(),
            )
        };

        let (session_id, mode, flush_notify, on_state) = extracted;
        self.broadcast_cmd(serde_json::json!({
            "type": "stop",
            "session_id": session_id,
        }));

        let bridge = self.clone();
        shared_runtime().spawn(async move {
            // Wait briefly for Chrome to emit any trailing isFinal result + onend
            let _ = tokio::time::timeout(Duration::from_millis(850), flush_notify.notified()).await;

            let (params, combined_text, chunk_tx, worker_done, cancelled) = {
                let mut guard = bridge.active_session.lock().unwrap();
                let Some(sess) = guard.as_mut() else {
                    return;
                };
                if sess.session_id != session_id {
                    return;
                }
                let combined = merge_final_and_interim(&sess.final_accumulated, &sess.last_interim);
                let tx = sess.chunk_tx.take();
                let wd = sess.worker_done.take();
                let params = sess.params.clone();
                let cancelled = sess.cancelled;
                (params, combined, tx, wd, cancelled)
            };

            bridge.emit_interim(WebSpeechInterimEvent {
                final_text: String::new(),
                interim_text: String::new(),
                display_text: String::new(),
                is_final: true,
                speed_mode: params.speed_mode.clone(),
            });

            if cancelled {
                drop(chunk_tx);
                if let Some(wd) = worker_done {
                    let _ = tokio::time::timeout(Duration::from_secs(2), wd.notified()).await;
                }
                bridge.clear_if_same(&session_id);
                on_state("idle");
                return;
            }

            if mode == "continuous" {
                // Flush any trailing unfinalized interim text cleanly
                if let Some(tx) = chunk_tx {
                    let trailing = {
                        let guard = bridge.active_session.lock().unwrap();
                        guard
                            .as_ref()
                            .filter(|s| s.session_id == session_id)
                            .map(|s| s.last_interim.trim().to_string())
                            .unwrap_or_default()
                    };
                    if !trailing.is_empty() {
                        let _ = tx.send(trailing);
                    }
                    drop(tx);
                }
                if let Some(wd) = worker_done {
                    on_state("processing");
                    let _ = tokio::time::timeout(Duration::from_secs(10), wd.notified()).await;
                }
                bridge.clear_if_same(&session_id);
                on_state("idle");
            } else {
                // Single mode: run Fast or Smart Auto-Fix on the full accumulated sentence once
                if combined_text.trim().is_empty() {
                    bridge.clear_if_same(&session_id);
                    on_state("idle");
                    if let Some(app) = bridge.app.lock().unwrap().as_ref() {
                        let _ = app.emit(
                            "voice-error",
                            "কোনো কথা শোনা যায়নি — Chrome ট্যাবে মাইক্রোফোন অনুমতি ও শব্দ চেক করুন।".to_string(),
                        );
                    }
                    return;
                }
                on_state("processing");
                if let Some(payload) =
                    finalize_webspeech_text(&bridge, &combined_text, &params, None, false).await
                {
                    on_done(payload);
                }
                bridge.clear_if_same(&session_id);
                on_state("idle");
            }
        });
    }

    pub fn cancel_session(self: &Arc<Self>) {
        let info = {
            let mut guard = self.active_session.lock().unwrap();
            let Some(sess) = guard.take() else {
                return;
            };
            drop(sess.chunk_tx);
            (sess.session_id, sess.on_state, sess.speed_mode)
        };
        let (session_id, on_state, speed_mode) = info;
        self.broadcast_cmd(serde_json::json!({
            "type": "cancel",
            "session_id": session_id,
        }));
        self.emit_interim(WebSpeechInterimEvent {
            final_text: String::new(),
            interim_text: String::new(),
            display_text: String::new(),
            is_final: true,
            speed_mode,
        });
        self.emit_fixing(false);
        on_state("idle");
    }

    pub fn is_session_active(&self) -> bool {
        self.active_session.lock().unwrap().is_some()
    }

    fn clear_if_same(&self, session_id: &str) {
        let mut guard = self.active_session.lock().unwrap();
        if guard.as_ref().map(|s| s.session_id.as_str()) == Some(session_id) {
            *guard = None;
        }
    }
}

async fn finalize_webspeech_text(
    bridge: &WebSpeechBridge,
    raw_text: &str,
    params: &WebSpeechSessionParams,
    prev_context: Option<&str>,
    is_chunk: bool,
) -> Option<TranscriptionPayload> {
    let trimmed = raw_text.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Apply fast local tech-word + user custom dictionary fixes before optional LLM cleanup
    let pre_fixed = apply_custom_replacements(
        &normalize_tech_terms(trimmed, params.tech_term_fix),
        &params.custom_dictionary,
    );

    let want_smart = params.speed_mode == "smart" || params.translate_to_english;
    let (final_text, llm_cleaned, engine_used) = if want_smart {
        bridge.emit_fixing(true);
        let res = smart_autofix_text(
            &pre_fixed,
            &params.language,
            &params.groq_key,
            &params.gemini_key,
            &params.custom_dictionary,
            prev_context,
            &params.app_tone,
            params.translate_to_english,
        )
        .await;
        bridge.emit_fixing(false);
        res
    } else {
        (pre_fixed, false, "webspeech".to_string())
    };

    if final_text.trim().is_empty() {
        return None;
    }

    Some(TranscriptionPayload {
        text: final_text,
        language: if params.translate_to_english {
            "en-US".to_string()
        } else {
            params.language.clone()
        },
        is_chunk,
        llm_cleaned,
        engine_used,
        fallback_from: None,
        is_rewrite: false,
        translated: params.translate_to_english,
        app_tone: params.app_tone.clone(),
    })
}

async fn handle_connection(bridge: Arc<WebSpeechBridge>, mut stream: TcpStream) {
    let Some(req) = read_http_request(&mut stream).await else {
        return;
    };

    if !is_valid_origin(req.header("origin"), bridge.port) {
        send_response(&mut stream, "403 Forbidden", "text/plain; charset=utf-8", b"Forbidden").await;
        return;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/favicon.ico") => {
            send_response(&mut stream, "204 No Content", "image/x-icon", &[]).await;
        }
        ("GET", "/api/ping") => {
            send_response(&mut stream, "200 OK", "text/plain; charset=utf-8", b"ok").await;
        }
        ("GET", "/") | ("GET", "/index.html") => {
            let html = build_helper_html(&bridge.token, bridge.port);
            send_response(&mut stream, "200 OK", "text/html; charset=utf-8", html.as_bytes()).await;
        }
        ("GET", "/events") => {
            let provided = req.query_param("token").unwrap_or("");
            if provided != bridge.token {
                send_response(&mut stream, "401 Unauthorized", "text/plain; charset=utf-8", b"stale-token").await;
                return;
            }
            handle_sse_stream(bridge, stream).await;
        }
        ("POST", "/api/status") => {
            if !is_authorized_post(&req, &bridge.token) {
                send_response(&mut stream, "401 Unauthorized", "application/json", b"{\"ok\":false}").await;
                return;
            }
            if let Ok(body) = serde_json::from_slice::<StatusBody>(&req.body) {
                bridge.helper_supported.store(body.supported, Ordering::SeqCst);
                bridge.helper_mic_ready.store(body.mic_ready, Ordering::SeqCst);
                bridge.last_seen_ms.store(now_epoch_ms(), Ordering::SeqCst);
                bridge.emit_status();
            }
            send_response(&mut stream, "200 OK", "application/json", b"{\"ok\":true}").await;
        }
        ("POST", "/api/result") => {
            if !is_authorized_post(&req, &bridge.token) {
                send_response(&mut stream, "401 Unauthorized", "application/json", b"{\"ok\":false}").await;
                return;
            }
            if let Ok(body) = serde_json::from_slice::<ResultBody>(&req.body) {
                bridge.last_seen_ms.store(now_epoch_ms(), Ordering::SeqCst);
                let ev_opt = {
                    let mut guard = bridge.active_session.lock().unwrap();
                    if let Some(sess) = guard.as_mut() {
                        if sess.session_id == body.session_id && !sess.cancelled {
                            let new_final = body.final_text.trim();
                            let new_interim = body.interim_text.trim();
                            if !new_final.is_empty() {
                                if sess.mode == "continuous" {
                                    if let Some(tx) = &sess.chunk_tx {
                                        let _ = tx.send(new_final.to_string());
                                    }
                                    sess.final_accumulated = new_final.to_string();
                                } else {
                                    sess.final_accumulated =
                                        merge_final_and_interim(&sess.final_accumulated, new_final);
                                }
                            }
                            sess.last_interim = new_interim.to_string();

                            let display_text = if sess.mode == "continuous" {
                                if !new_interim.is_empty() {
                                    new_interim.to_string()
                                } else {
                                    new_final.to_string()
                                }
                            } else {
                                merge_final_and_interim(&sess.final_accumulated, &sess.last_interim)
                            };

                            Some(WebSpeechInterimEvent {
                                final_text: sess.final_accumulated.clone(),
                                interim_text: sess.last_interim.clone(),
                                display_text,
                                is_final: body.is_final,
                                speed_mode: sess.speed_mode.clone(),
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some(ev) = ev_opt {
                    bridge.emit_interim(ev);
                }
            }
            send_response(&mut stream, "200 OK", "application/json", b"{\"ok\":true}").await;
        }
        ("POST", "/api/ended") => {
            if !is_authorized_post(&req, &bridge.token) {
                send_response(&mut stream, "401 Unauthorized", "application/json", b"{\"ok\":false}").await;
                return;
            }
            if let Ok(body) = serde_json::from_slice::<SessionOnlyBody>(&req.body) {
                let notify = {
                    let guard = bridge.active_session.lock().unwrap();
                    guard
                        .as_ref()
                        .filter(|s| s.session_id == body.session_id)
                        .map(|s| s.flush_notify.clone())
                };
                if let Some(n) = notify {
                    n.notify_waiters();
                }
            }
            send_response(&mut stream, "200 OK", "application/json", b"{\"ok\":true}").await;
        }
        ("POST", "/api/error") => {
            if !is_authorized_post(&req, &bridge.token) {
                send_response(&mut stream, "401 Unauthorized", "application/json", b"{\"ok\":false}").await;
                return;
            }
            if let Ok(body) = serde_json::from_slice::<ErrorBody>(&req.body) {
                if !matches!(body.code.as_str(), "no-speech" | "aborted") {
                    let bangla_msg = match body.code.as_str() {
                        "not-allowed" | "service-not-allowed" => {
                            bridge.helper_mic_ready.store(false, Ordering::SeqCst);
                            bridge.emit_status();
                            "Chrome হেল্পার ট্যাবে মাইক্রোফোন অনুমতি দেওয়া নেই — ট্যাবটি খুলে Allow করুন।"
                                .to_string()
                        }
                        "audio-capture" => {
                            "Chrome হেল্পার ট্যাবে মাইক্রোফোন পাওয়া যায়নি।".to_string()
                        }
                        "network" => {
                            "Google WebSpeech ইন্টারনেট সংযোগে সমস্যা হয়েছে।".to_string()
                        }
                        _ => {
                            if body.message.trim().is_empty() {
                                format!("WebSpeech ত্রুটি: {}", body.code)
                            } else {
                                format!("WebSpeech ত্রুটি: {}", body.message)
                            }
                        }
                    };

                    // Stop any active session cleanly on fatal error
                    let cleared = {
                        let mut guard = bridge.active_session.lock().unwrap();
                        if guard
                            .as_ref()
                            .map(|s| body.session_id.is_empty() || s.session_id == body.session_id)
                            .unwrap_or(false)
                        {
                            guard.take()
                        } else {
                            None
                        }
                    };
                    if let Some(sess) = cleared {
                        drop(sess.chunk_tx);
                        sess.flush_notify.notify_waiters();
                        (sess.on_state)("idle");
                    }
                    if let Some(app) = bridge.app.lock().unwrap().as_ref() {
                        let _ = app.emit("voice-error", bangla_msg);
                    }
                }
            }
            send_response(&mut stream, "200 OK", "application/json", b"{\"ok\":true}").await;
        }
        _ => {
            send_response(&mut stream, "404 Not Found", "text/plain; charset=utf-8", b"Not Found").await;
        }
    }
}

fn is_authorized_post(req: &ParsedHttpRequest, expected_token: &str) -> bool {
    let token_ok = req
        .header("x-helper-token")
        .map(|t| t == expected_token)
        .unwrap_or(false);
    let ctype_ok = req
        .header("content-type")
        .map(|c| c.to_ascii_lowercase().starts_with("application/json"))
        .unwrap_or(false);
    token_ok && ctype_ok
}

async fn handle_sse_stream(bridge: Arc<WebSpeechBridge>, mut stream: TcpStream) {
    let header = "HTTP/1.1 200 OK\r\n\
                  Content-Type: text/event-stream\r\n\
                  Cache-Control: no-store\r\n\
                  Connection: keep-alive\r\n\
                  X-Accel-Buffering: no\r\n\r\n";
    if stream.write_all(header.as_bytes()).await.is_err() {
        return;
    }

    bridge.connected_clients.fetch_add(1, Ordering::SeqCst);
    bridge.last_seen_ms.store(now_epoch_ms(), Ordering::SeqCst);
    let _guard = SseClientGuard {
        bridge: bridge.clone(),
    };
    bridge.emit_status();

    let mut rx = bridge.cmd_tx.subscribe();
    let welcome = serde_json::json!({ "type": "hello", "port": bridge.port });
    let _ = stream
        .write_all(format!("data: {welcome}\n\n").as_bytes())
        .await;

    // If a session was started right before SSE reconnected, sync it immediately
    let active_sync = {
        bridge.active_session.lock().unwrap().as_ref().map(|s| {
            serde_json::json!({
                "type": "start",
                "session_id": s.session_id,
                "lang": s.lang,
                "mode": s.mode,
            })
        })
    };
    if let Some(msg) = active_sync {
        let _ = stream
            .write_all(format!("data: {msg}\n\n").as_bytes())
            .await;
    }
    let _ = stream.flush().await;

    let mut ping_interval = tokio::time::interval(Duration::from_secs(8));
    ping_interval.tick().await;

    loop {
        tokio::select! {
            cmd = rx.recv() => {
                match cmd {
                    Ok(json) => {
                        if stream.write_all(format!("data: {json}\n\n").as_bytes()).await.is_err() {
                            break;
                        }
                        if stream.flush().await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ping_interval.tick() => {
                if stream.write_all(b": keepalive\n\n").await.is_err() {
                    break;
                }
                if stream.flush().await.is_err() {
                    break;
                }
            }
        }
    }
}

/// Open the local WebSpeech helper URL in Google Chrome (if installed) or the default browser.
pub fn open_helper_in_chrome(url: &str) -> Result<String, String> {
    if !url.starts_with("http://127.0.0.1:") {
        return Err("অননুমোদিত হেল্পার URL।".to_string());
    }

    let mut candidates: Vec<PathBuf> = vec![
        PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
    ];
    if let Some(local_app) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local_app).join(r"Google\Chrome\Application\chrome.exe"));
    }

    for chrome in candidates {
        if chrome.exists() {
            std::process::Command::new(chrome)
                .arg(url)
                .spawn()
                .map_err(|e| format!("Chrome চালু করা যায়নি: {e}"))?;
            return Ok("Google Chrome-এ হেল্পার ট্যাব খোলা হয়েছে ✓".to_string());
        }
    }

    // Fallback to default Chromium browser (e.g., Edge)
    std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .spawn()
        .map_err(|e| format!("ব্রাউজার খোলা যায়নি: {e}"))?;
    Ok("ব্রাউজারে WebSpeech হেল্পার ট্যাব খোলা হয়েছে ✓".to_string())
}

fn build_helper_html(token: &str, port: u16) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="bn">
<head>
<meta charset="UTF-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>বাংলা ভয়েস টাইপ — Chrome লাইভ হেল্পার</title>
<style>
  * {{ box-sizing: border-box; margin: 0; padding: 0; }}
  body {{
    min-height: 100vh;
    background: #0b1120;
    color: #f1f5f9;
    font-family: "Hind Siliguri", "Nirmala UI", "Segoe UI", sans-serif;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 24px;
  }}
  .card {{
    width: 100%;
    max-width: 560px;
    background: #121b2e;
    border: 1px solid #263554;
    border-radius: 20px;
    padding: 24px;
    box-shadow: 0 20px 50px rgba(0, 0, 0, 0.45);
    display: flex;
    flex-direction: column;
    gap: 16px;
  }}
  .head {{ display: flex; align-items: center; justify-content: space-between; gap: 12px; }}
  h1 {{ font-size: 20px; font-weight: 700; }}
  .sub {{ font-size: 12.5px; color: #94a3b8; margin-top: 2px; }}
  .badge {{
    padding: 5px 12px; border-radius: 999px; font-size: 12px; font-weight: 600;
    background: rgba(245, 158, 11, 0.16); color: #fbbf24; border: 1px solid rgba(245, 158, 11, 0.45);
    white-space: nowrap;
  }}
  .badge.ok {{
    background: rgba(16, 185, 129, 0.16); color: #34d399; border-color: rgba(16, 185, 129, 0.45);
  }}
  .badge.rec {{
    background: rgba(244, 63, 94, 0.18); color: #fb7185; border-color: rgba(244, 63, 94, 0.55);
  }}
  .row {{ display: flex; align-items: center; gap: 10px; flex-wrap: wrap; }}
  button {{
    border: none; border-radius: 10px; padding: 9px 16px; font-size: 13px; font-weight: 600;
    cursor: pointer; background: #10b981; color: #fff; font-family: inherit;
  }}
  button:hover {{ background: #34d399; }}
  button:disabled {{ opacity: 0.55; cursor: default; }}
  .status-box {{
    background: #1a2540; border: 1px solid #263554; border-radius: 12px;
    padding: 12px 14px; font-size: 13px; color: #cbd5e1; line-height: 1.5;
  }}
  .live-box {{
    min-height: 96px; background: #0f172a; border: 1px solid #263554; border-radius: 14px;
    padding: 14px; font-size: 15px; line-height: 1.6; color: #f8fafc; word-break: break-word;
  }}
  .live-interim {{ color: #34d399; }}
  .note {{ font-size: 12px; color: #94a3b8; line-height: 1.55; }}
</style>
</head>
<body>
  <div class="card">
    <div class="head">
      <div>
        <h1>বাংলা ভয়েস টাইপ — Chrome লাইভ হেল্পার</h1>
        <div class="sub">রিয়েল-টাইম Google WebSpeech (~0.1s) • পোর্ট {port}</div>
      </div>
      <span class="badge" id="connBadge">সংযোগ হচ্ছে...</span>
    </div>

    <div class="row">
      <button id="btnMicPerm">মাইক্রোফোন অনুমতি দিন</button>
      <span class="sub" id="micState">মাইক্রোফোন যাচাই হচ্ছে...</span>
    </div>

    <div class="live-box">
      <span id="liveFinal"></span>
      <span class="live-interim" id="liveInterim"></span>
    </div>

    <div class="status-box" id="infoBox">
      এই ট্যাবটি ব্যাকগ্রাউন্ডে খোলা রাখুন (মিনিমাইজ করে রাখলেও কাজ করবে)। যেকোনো অ্যাপে কার্সর রেখে <b>F4</b> চাপলেই লাইভ বাংলা HUD-এ উঠবে এবং বাক্য শেষে অটো-ফিক্স হয়ে নির্ভুলভাবে টাইপ হবে।
    </div>

    <div class="note">
      ট্যাবটি বন্ধ করলে বাংলা ভয়েস টাইপ স্বয়ংক্রিয়ভাবে আগের <b>Google Free / Groq Whisper</b> মোডে চলে যাবে।
    </div>
  </div>

<script>
const TOKEN = "{token}";
const SpeechRec = window.SpeechRecognition || window.webkitSpeechRecognition;
const connBadge = document.getElementById("connBadge");
const btnMicPerm = document.getElementById("btnMicPerm");
const micState = document.getElementById("micState");
const liveFinalEl = document.getElementById("liveFinal");
const liveInterimEl = document.getElementById("liveInterim");
const infoBox = document.getElementById("infoBox");

let recognition = null;
let sessionActive = false;
let stopRequested = false;
let activeSessionId = "";
let activeLang = "bn-BD";
let micReady = false;
let restartTimer = null;
let accFinal = "";

async function postJson(path, payload) {{
  const res = await fetch(path, {{
    method: "POST",
    headers: {{
      "Content-Type": "application/json",
      "X-Helper-Token": TOKEN
    }},
    body: JSON.stringify(payload)
  }});
  if (res.status === 401) {{
    location.reload();
  }}
  return res;
}}

async function pushStatus() {{
  try {{
    await postJson("/api/status", {{
      supported: !!SpeechRec,
      mic_ready: micReady
    }});
  }} catch (_) {{}}
}}

async function requestMicPermission() {{
  try {{
    const stream = await navigator.mediaDevices.getUserMedia({{ audio: true }});
    stream.getTracks().forEach((t) => t.stop());
    micReady = true;
    micState.textContent = "মাইক্রোফোন প্রস্তুত ✓";
    btnMicPerm.textContent = "মাইক্রোফোন সক্রিয় ✓";
    btnMicPerm.disabled = true;
    await pushStatus();
  }} catch (err) {{
    micReady = false;
    micState.textContent = "মাইক্রোফোন অনুমতি পাওয়া যায়নি — ব্রাউজারের অ্যাড্রেস বারে Allow করুন";
    await pushStatus();
  }}
}}

btnMicPerm.addEventListener("click", requestMicPermission);

async function checkInitialMic() {{
  if (!SpeechRec) {{
    micState.textContent = "এই ব্রাউজারে WebSpeech সমর্থিত নয় — Google Chrome ব্যবহার করুন।";
    btnMicPerm.disabled = true;
    await pushStatus();
    return;
  }}
  try {{
    if (navigator.permissions && navigator.permissions.query) {{
      const p = await navigator.permissions.query({{ name: "microphone" }});
      if (p.state === "granted") {{
        micReady = true;
        micState.textContent = "মাইক্রোফোন প্রস্তুত ✓";
        btnMicPerm.textContent = "মাইক্রোফোন সক্রিয় ✓";
        btnMicPerm.disabled = true;
      }} else {{
        micState.textContent = "একবার ‘মাইক্রোফোন অনুমতি দিন’ বাটনে ক্লিক করুন";
      }}
      p.onchange = () => {{
        micReady = p.state === "granted";
        pushStatus();
      }};
    }}
  }} catch (_) {{}}
  await pushStatus();
}}

function startRecognition(sessionId, lang) {{
  if (!SpeechRec) {{
    postJson("/api/error", {{ session_id: sessionId, code: "unsupported", message: "WebSpeech সমর্থিত নয়।" }});
    return;
  }}
  if (restartTimer) {{ clearTimeout(restartTimer); restartTimer = null; }}
  if (recognition) {{
    try {{ recognition.onend = null; recognition.abort(); }} catch (_) {{}}
    recognition = null;
  }}

  activeSessionId = sessionId;
  activeLang = lang || "bn-BD";
  sessionActive = true;
  stopRequested = false;
  accFinal = "";
  liveFinalEl.textContent = "";
  liveInterimEl.textContent = "শুনছি...";
  connBadge.className = "badge rec";
  connBadge.textContent = "● লাইভ শুনছি";
  infoBox.textContent = "Google WebSpeech চালু আছে — কথা বলুন...";

  const rec = new SpeechRec();
  rec.lang = activeLang;
  rec.continuous = true;
  rec.interimResults = true;
  rec.maxAlternatives = 1;

  rec.onresult = (event) => {{
    if (activeSessionId !== sessionId) return;
    let newFinal = "";
    let interim = "";
    for (let i = event.resultIndex; i < event.results.length; i++) {{
      const res = event.results[i];
      const txt = (res[0] && res[0].transcript) ? res[0].transcript : "";
      if (res.isFinal) {{
        newFinal += txt + " ";
      }} else {{
        interim += txt;
      }}
    }}
    newFinal = newFinal.trim();
    interim = interim.trim();
    if (newFinal) {{
      accFinal = (accFinal ? accFinal + " " : "") + newFinal;
      liveFinalEl.textContent = accFinal + " ";
    }}
    liveInterimEl.textContent = interim;
    postJson("/api/result", {{
      session_id: sessionId,
      is_final: !!newFinal,
      final_text: newFinal,
      interim_text: interim
    }}).catch(() => {{}});
  }};

  rec.onerror = (event) => {{
    if (activeSessionId !== sessionId) return;
    const code = event.error || "unknown";
    if (code === "no-speech" || code === "aborted") return;
    sessionActive = false;
    stopRequested = true;
    connBadge.className = "badge";
    connBadge.textContent = "ত্রুটি: " + code;
    postJson("/api/error", {{
      session_id: sessionId,
      code,
      message: event.message || ""
    }}).catch(() => {{}});
  }};

  rec.onend = () => {{
    if (activeSessionId !== sessionId) return;
    if (sessionActive && !stopRequested) {{
      // Auto-restart seamlessly when Chrome stops recognition after a pause
      restartTimer = setTimeout(() => {{
        if (sessionActive && !stopRequested && activeSessionId === sessionId) {{
          try {{ rec.start(); }} catch (_) {{}}
        }}
      }}, 70);
      return;
    }}
    sessionActive = false;
    connBadge.className = "badge ok";
    connBadge.textContent = "● সংযুক্ত";
    infoBox.textContent = "প্রস্তুত — আবার F4 চাপলেই লাইভ বাংলা শুরু হবে।";
    postJson("/api/ended", {{ session_id: sessionId }}).catch(() => {{}});
  }};

  recognition = rec;
  try {{
    rec.start();
  }} catch (err) {{
    sessionActive = false;
    postJson("/api/error", {{ session_id: sessionId, code: "start-failed", message: String(err) }}).catch(() => {{}});
  }}
}}

function stopRecognition(sessionId) {{
  if (sessionId && activeSessionId !== sessionId) return;
  stopRequested = true;
  sessionActive = false;
  if (restartTimer) {{ clearTimeout(restartTimer); restartTimer = null; }}
  if (recognition) {{
    try {{ recognition.stop(); }} catch (_) {{
      postJson("/api/ended", {{ session_id: activeSessionId }}).catch(() => {{}});
    }}
  }} else {{
    postJson("/api/ended", {{ session_id: activeSessionId }}).catch(() => {{}});
  }}
}}

function cancelRecognition(sessionId) {{
  if (sessionId && activeSessionId !== sessionId) return;
  stopRequested = true;
  sessionActive = false;
  if (restartTimer) {{ clearTimeout(restartTimer); restartTimer = null; }}
  liveFinalEl.textContent = "";
  liveInterimEl.textContent = "";
  connBadge.className = "badge ok";
  connBadge.textContent = "● সংযুক্ত";
  if (recognition) {{
    try {{ recognition.abort(); }} catch (_) {{}}
  }}
}}

function connectSse() {{
  const es = new EventSource("/events?token=" + encodeURIComponent(TOKEN));
  es.onopen = () => {{
    connBadge.className = "badge ok";
    connBadge.textContent = "● সংযুক্ত";
    pushStatus();
  }};
  es.onmessage = (e) => {{
    try {{
      const msg = JSON.parse(e.data);
      if (msg.type === "start") startRecognition(msg.session_id, msg.lang);
      else if (msg.type === "stop") stopRecognition(msg.session_id);
      else if (msg.type === "cancel") cancelRecognition(msg.session_id);
    }} catch (_) {{}}
  }};
  es.onerror = async () => {{
    connBadge.className = "badge";
    connBadge.textContent = "পুনঃসংযোগ হচ্ছে...";
    // If desktop app restarted with a fresh token, reload cleanly to grab the new token
    try {{
      const ping = await fetch("/api/ping");
      if (ping.ok) {{
        const check = await postJson("/api/status", {{ supported: !!SpeechRec, mic_ready: micReady }});
        if (check.status === 401) location.reload();
      }}
    }} catch (_) {{}}
  }};
}}

checkInitialMic();
connectSse();
setInterval(() => {{
  if (connBadge.classList.contains("ok") || connBadge.classList.contains("rec")) {{
    pushStatus();
  }}
}}, 10000);
</script>
</body>
</html>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merge_final_and_interim() {
        assert_eq!(merge_final_and_interim("", "হ্যালো"), "হ্যালো");
        assert_eq!(merge_final_and_interim("আমি", ""), "আমি");
        assert_eq!(merge_final_and_interim("আমি ভালো", "আছি"), "আমি ভালো আছি");
        assert_eq!(merge_final_and_interim("আমি ভালো আছি", "ভালো আছি"), "আমি ভালো আছি");
    }

    #[test]
    fn test_parse_http_headers_and_origin() {
        let raw = "POST /api/result?foo=bar HTTP/1.1\r\nHost: 127.0.0.1:47892\r\nContent-Type: application/json\r\nX-Helper-Token: abc123\r\nContent-Length: 42";
        let (method, path, query, headers, cl) = parse_http_headers(raw).expect("parse");
        assert_eq!(method, "POST");
        assert_eq!(path, "/api/result");
        assert_eq!(query, "foo=bar");
        assert_eq!(cl, 42);
        let req = ParsedHttpRequest {
            method,
            path,
            query,
            headers,
            body: Vec::new(),
        };
        assert!(is_authorized_post(&req, "abc123"));
        assert!(!is_authorized_post(&req, "wrong"));
        assert!(is_valid_origin(Some("http://127.0.0.1:47892"), 47892));
        assert!(!is_valid_origin(Some("https://evil.example"), 47892));
    }

    #[test]
    fn test_webspeech_lang_mapping() {
        assert_eq!(webspeech_lang_code("bn-BD"), "bn-BD");
        assert_eq!(webspeech_lang_code("bn-en"), "bn-BD");
        assert_eq!(webspeech_lang_code("bn-IN"), "bn-IN");
        assert_eq!(webspeech_lang_code("en-US"), "en-US");
    }
}
