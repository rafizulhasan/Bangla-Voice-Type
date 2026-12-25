const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const ENGINE_LABELS = {
  webspeech: "Live WebSpeech",
  google: "Google Free",
  groq: "Groq Whisper",
  gemini: "Gemini AI",
};

const LANG_LABELS = {
  "bn-BD": "বাংলা (BD)",
  "bn-en": "বাংলা + EN",
  "bn-IN": "বাংলা (IN)",
  "en-US": "English",
};

const TONE_LABELS = {
  casual: "চ্যাট টোন",
  formal: "ফরমাল টোন",
  code: "কোড মোড",
};

let appConfig = null;
let appVersion = "2.1.0";
let appMeta = {
  developer_name: "MD. RAFIZUL HASAN",
  developer_telegram_url: "https://t.me/mdrafizulhasan",
  github_url: "https://github.com/rafizulhasan/Bangla-Voice-Type",
};
let latestUpdateInfo = null;
let engineState = "idle";
let isRewriteMode = false;
let activeTone = "neutral";
let devices = [];
let hasLastAudio = false;
let webspeechStatus = {
  connected: false,
  supported: true,
  mic_ready: false,
  url: "",
  port: 47892,
  server_running: false,
};
let feedbackTimer = null;
let durationSec = 0;

// Settings transient state
let capKeys = { toggle: "F4", start: "F4", stop: "F9", rewrite: "Control+Shift+F4" };
let activeCaptureTarget = null;

// Build 24 waveform bars
const waveformEl = document.getElementById("waveform");
const waveBars = [];
for (let i = 0; i < 24; i++) {
  const bar = document.createElement("div");
  bar.className = "wave-bar";
  const centerDist = Math.abs(i - 11.5) / 12;
  bar.style.height = `${Math.round(5 + (1 - centerDist) * 4)}px`;
  waveformEl.appendChild(bar);
  waveBars.push(bar);
}

function formatHotkey(raw) {
  if (!raw) return "F4";
  return raw
    .split("+")
    .map((p) => p.trim())
    .filter(Boolean)
    .map((p) => {
      const lo = p.toLowerCase();
      if (lo === "ctrl" || lo === "control") return "Ctrl";
      if (lo === "shift") return "Shift";
      if (lo === "alt") return "Alt";
      if (lo === "space") return "Space";
      if (lo === "enter") return "Enter";
      return p.toUpperCase();
    })
    .join(" + ");
}

function setTheme(theme) {
  document.documentElement.setAttribute("data-theme", theme === "light" ? "light" : "dark");
  const btn = document.getElementById("btnTheme");
  if (theme === "light") {
    btn.title = "ডার্ক মোডে যান";
    btn.innerHTML = `<svg width="16" height="16" viewBox="0 0 24 24" fill="currentColor"><path d="M21 12.79A9 9 0 1 1 11.21 3a7 7 0 0 0 9.79 9.79z"/></svg>`;
  } else {
    btn.title = "লাইট মোডে যান";
    btn.innerHTML = `<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M4.93 19.07l1.41-1.41M17.66 6.34l1.41-1.41"/></svg>`;
  }
}

function updateMicIcon(state) {
  const svg = document.getElementById("micIconSvg");
  if (state === "recording") {
    svg.innerHTML = `<rect x="5" y="5" width="14" height="14" rx="4" fill="#FFFFFF"/>`;
  } else if (state === "processing") {
    svg.innerHTML = `<circle cx="6" cy="12" r="2.2" fill="#FFFFFF"/><circle cx="12" cy="12" r="2.2" fill="#FFFFFF"/><circle cx="18" cy="12" r="2.2" fill="#FFFFFF"/>`;
  } else {
    svg.innerHTML = `<rect x="9" y="2.5" width="6" height="11.5" rx="3" fill="#FFFFFF"/><path d="M5.5 11.5C5.5 15.09 8.41 18 12 18C15.59 18 18.5 15.09 18.5 11.5" stroke="#FFFFFF" stroke-width="2.2" stroke-linecap="round"/><path d="M12 18V21.5M8.5 21.5H15.5" stroke="#FFFFFF" stroke-width="2.2" stroke-linecap="round"/>`;
  }
}

function formatTimer(sec) {
  const m = String(Math.floor(sec / 60)).padStart(2, "0");
  const s = String(Math.floor(sec % 60)).padStart(2, "0");
  return `${m}:${s}`;
}

function renderStatus() {
  if (!appConfig) return;
  const pill = document.getElementById("statusPill");
  const statusText = document.getElementById("statusText");
  const stage = document.getElementById("micStage");
  const cancelBtn = document.getElementById("btnCancelRec");
  const isLive = appConfig.dictation_mode === "continuous";

  pill.classList.remove("recording", "processing");
  stage.classList.remove("recording", "processing");
  waveformEl.classList.remove("recording", "processing");
  cancelBtn.classList.remove("visible");

  if (engineState === "recording") {
    pill.classList.add("recording");
    stage.classList.add("recording");
    waveformEl.classList.add("recording");
    cancelBtn.classList.add("visible");
    const recLabel = isRewriteMode ? "ভয়েস এডিট" : isLive ? "লাইভ" : "শুনছি";
    statusText.textContent = `${recLabel} ${formatTimer(durationSec)}`;
  } else if (engineState === "processing") {
    pill.classList.add("processing");
    stage.classList.add("processing");
    waveformEl.classList.add("processing");
    statusText.textContent = isRewriteMode ? "এডিট হচ্ছে..." : "রূপান্তর হচ্ছে...";
  } else {
    statusText.textContent = appConfig.translate_to_english
      ? "বাংলা → EN প্রস্তুত"
      : isLive
        ? "লাইভ প্রস্তুত"
        : "প্রস্তুত";
  }

  updateMicIcon(engineState);
  const retryBar = document.getElementById("retryBar");
  if (retryBar) {
    retryBar.classList.toggle("visible", hasLastAudio && engineState === "idle");
  }
}

function showFeedback(text, kind = "default", persist = false) {
  const el = document.getElementById("feedbackLine");
  el.textContent = text;
  el.className = "feedback-line";
  if (kind === "success") el.classList.add("success");
  else if (kind === "error") el.classList.add("error");
  else if (kind === "active") el.classList.add("active");

  if (feedbackTimer) {
    clearTimeout(feedbackTimer);
    feedbackTimer = null;
  }
  if (!persist) {
    feedbackTimer = setTimeout(resetFeedback, 4000);
  }
}

function resetFeedback() {
  if (!appConfig || engineState !== "idle") return;
  const hk =
    appConfig.hotkey_mode === "dual"
      ? `${formatHotkey(appConfig.start_hotkey)} / ${formatHotkey(appConfig.stop_hotkey)}`
      : formatHotkey(appConfig.toggle_hotkey);
  const el = document.getElementById("feedbackLine");
  el.className = "feedback-line";
  if (appConfig.hotkey_mode === "ptt") {
    el.textContent = `পুশ-টু-টক: ${hk} চেপে ধরে কথা বলুন — ছেড়ে দিলেই টাইপ হয়ে যাবে`;
  } else {
    el.textContent =
      appConfig.dictation_mode === "continuous"
        ? `লাইভ মোড: ${hk} চেপে কথা বলতে থাকুন — প্রতি বাক্যে অটো-টাইপ হবে`
        : `যেকোনো অ্যাপে কার্সর রেখে ${hk} চাপুন এবং কথা বলুন`;
  }
}

function renderConfig() {
  if (!appConfig) return;
  setTheme(appConfig.theme);

  document.getElementById("enginePillLabel").textContent =
    ENGINE_LABELS[appConfig.engine] || "Google Free";
  document.querySelectorAll(".engine-menu-item[data-engine]").forEach((btn) => {
    btn.classList.toggle("active", btn.dataset.engine === appConfig.engine);
  });

  document.getElementById("shortcutPill").textContent =
    appConfig.hotkey_mode === "dual"
      ? `${formatHotkey(appConfig.start_hotkey)} / ${formatHotkey(appConfig.stop_hotkey)}`
      : appConfig.hotkey_mode === "ptt"
        ? `Hold ${formatHotkey(appConfig.toggle_hotkey)}`
        : formatHotkey(appConfig.toggle_hotkey);

  document.querySelectorAll("#langRow .seg-btn").forEach((btn) => {
    btn.classList.toggle("active", btn.dataset.lang === appConfig.language);
  });

  document.querySelectorAll("#modeRow .seg-btn").forEach((btn) => {
    btn.classList.toggle("active", btn.dataset.mode === appConfig.dictation_mode);
  });

  document.getElementById("chipHud").classList.toggle("active", appConfig.hud_mode !== "hidden");
  document.getElementById("chipTranslate").classList.toggle("active", !!appConfig.translate_to_english);
  document.getElementById("chipCleanup").classList.toggle("active", !!appConfig.smart_cleanup);
  document.getElementById("chipPunct").classList.toggle("active", !!appConfig.smart_punctuation);
  document.getElementById("chipSound").classList.toggle("active", !!appConfig.sound_cues);

  const micName = appConfig.input_device_name || "সিস্টেম ডিফল্ট মাইক্রোফোন";
  document.getElementById("footerMic").textContent = `মাইক্রোফোন: ${micName}`;

  renderWebSpeechStrip();
  renderStatus();
  renderHistory();
  if (engineState === "idle") {
    resetFeedback();
  }
}

function renderWebSpeechStrip() {
  const strip = document.getElementById("wsHelperStrip");
  const dot = document.getElementById("wsConnDot");
  const text = document.getElementById("wsConnText");
  const btnFast = document.getElementById("btnWsFast");
  const btnSmart = document.getElementById("btnWsSmart");
  const setStatus = document.getElementById("setWsStatusText");
  if (!strip || !appConfig) return;

  const isWs = appConfig.engine === "webspeech";
  strip.classList.toggle("visible", isWs);

  const isConnected = !!webspeechStatus.connected;
  const micOk = !!webspeechStatus.mic_ready;
  let statusMsg = "Chrome বন্ধ — অটো-ফলব্যাক";
  if (isConnected && micOk) {
    statusMsg = "Chrome সংযুক্ত ✓";
  } else if (isConnected) {
    statusMsg = "Chrome সংযুক্ত (মাইক অনুমতি বাকি)";
  } else if (!webspeechStatus.supported) {
    statusMsg = "WebSpeech অসমর্থিত — Chrome ব্যবহার করুন";
  }

  if (dot) dot.classList.toggle("online", isConnected);
  if (text) text.textContent = statusMsg;
  if (setStatus) setStatus.textContent = statusMsg;

  const speed = appConfig.webspeech_speed_mode === "smart" ? "smart" : "fast";
  if (btnFast) btnFast.classList.toggle("active", speed === "fast");
  if (btnSmart) btnSmart.classList.toggle("active", speed === "smart");
}

function renderHistory() {
  const list = document.getElementById("historyList");
  const countEl = document.getElementById("historyCount");
  const clearBtn = document.getElementById("btnClearHistory");
  const entries = (appConfig && appConfig.history) || [];

  countEl.textContent = entries.length ? `(${entries.length})` : "";
  clearBtn.style.display = entries.length ? "inline-block" : "none";
  list.innerHTML = "";

  if (!entries.length) {
    const hk = formatHotkey(appConfig?.toggle_hotkey || "F4");
    list.innerHTML = `
      <div class="empty-history">
        <h4>এখনো কোনো ভয়েস টাইপিং হয়নি</h4>
        <p>Word, Chrome, Messenger বা Notepad-এ কার্সর রেখে ${hk} চাপুন,<br>বাংলায় কথা বলুন—সাথে সাথেই টাইপ হয়ে যাবে।</p>
      </div>`;
    return;
  }

  entries.forEach((entry, idx) => {
    const card = document.createElement("div");
    card.className = "history-item";

    const txt = document.createElement("div");
    txt.className = "history-text";
    txt.textContent = entry.text;

    const meta = document.createElement("div");
    meta.className = "history-meta";

    const info = document.createElement("span");
    info.className = "muted-text";
    info.textContent = `${LANG_LABELS[entry.language] || entry.language} • ${entry.timestamp}`;

    const actions = document.createElement("div");
    actions.className = "history-actions";

    const copyBtn = document.createElement("button");
    copyBtn.className = "small-btn";
    copyBtn.textContent = "কপি";
    copyBtn.addEventListener("click", async () => {
      await invoke("copy_text", { text: entry.text });
      copyBtn.textContent = "কপি ✓";
      showFeedback("লেখাটি ক্লিপবোর্ডে কপি হয়েছে ✓", "success");
      setTimeout(() => {
        copyBtn.textContent = "কপি";
      }, 1400);
    });

    const delBtn = document.createElement("button");
    delBtn.className = "small-del-btn";
    delBtn.title = "মুছে ফেলুন";
    delBtn.textContent = "✕";
    delBtn.addEventListener("click", () => {
      invoke("delete_history_item", { index: idx });
    });

    actions.append(copyBtn, delBtn);
    meta.append(info, actions);
    card.append(txt, meta);
    list.appendChild(card);
  });
}

// Settings Modal
function populateMicSelect(selectedName) {
  const sel = document.getElementById("setMic");
  sel.innerHTML = "";
  devices.forEach((d) => {
    const opt = document.createElement("option");
    opt.value = d.id || "";
    opt.textContent = d.name;
    if ((d.id || "") === (selectedName || "")) {
      opt.selected = true;
    }
    sel.appendChild(opt);
  });
}

function updateSettingsEngineUI() {
  const eng = document.getElementById("setEngine").value;
  const desc = document.getElementById("setEngineDesc");
  const wsBox = document.getElementById("setWebSpeechBox");
  const keyBox = document.getElementById("setKeyBox");
  const keyLabel = document.getElementById("setKeyLabel");
  const groqIn = document.getElementById("setGroqKey");
  const gemIn = document.getElementById("setGeminiKey");
  const keyStatus = document.getElementById("setKeyStatus");

  keyStatus.className = "key-status";
  keyStatus.textContent = "";
  if (wsBox) wsBox.classList.toggle("visible", eng === "webspeech");

  if (eng === "webspeech") {
    desc.textContent = "Google Chrome হেল্পার ট্যাবের মাধ্যমে প্রতি ~0.1 সেকেন্ডে HUD-এ লাইভ বাংলা উঠবে (API Key ছাড়াই)। ট্যাব বন্ধ থাকলে অটো-ফলব্যাক কাজ করবে।";
    keyBox.classList.remove("visible");
  } else if (eng === "google") {
    desc.textContent = "কোনো অ্যাকাউন্ট বা API Key ছাড়াই সরাসরি চলে—দৈনন্দিন বাংলা টাইপিংয়ের জন্য সহজ ও ফ্রি।";
    keyBox.classList.remove("visible");
  } else if (eng === "groq") {
    desc.textContent = "Whisper Large-v3-Turbo — ১ সেকেন্ডের কম সময়ে উচ্চ অ্যাকিউরেসি। কোনো ক্রেডিট কার্ড ছাড়াই শুধু Gmail দিয়ে ফ্রি Key পাওয়া যায়।";
    keyLabel.textContent = "Groq ফ্রি API Key:";
    groqIn.style.display = "block";
    gemIn.style.display = "none";
    keyBox.classList.add("visible");
  } else {
    desc.textContent = "Google Gemini AI — বাংলাদেশের বাংলা, বাংলা-ইংরেজি মেশানো কথা ও স্বয়ংক্রিয় দাঁড়ি-কমায় সেরা। Google AI Studio থেকে সম্পূর্ণ ফ্রি Key পাওয়া যায়।";
    keyLabel.textContent = "Gemini ফ্রি API Key:";
    groqIn.style.display = "none";
    gemIn.style.display = "block";
    keyBox.classList.add("visible");
  }
}

function updateHotkeyRowsUI() {
  const isDual = document.getElementById("rbHotkeyDual").checked;
  const isPtt = document.getElementById("rbHotkeyPtt").checked;
  document.getElementById("rowToggleHotkey").style.display = isDual ? "none" : "flex";
  document.getElementById("rowDualHotkeys").style.display = isDual ? "flex" : "none";
  const lbl = document.getElementById("lblToggleHotkey");
  if (lbl) {
    lbl.textContent = isPtt ? "চেপে ধরে কথা বলার কী (Push-to-Talk):" : "শুরু ও বন্ধ করার কী:";
  }
}

async function openSettingsModal(initialEngine = null) {
  if (!appConfig) return;
  await invoke("pause_hotkeys");
  devices = await invoke("list_devices");

  document.getElementById("setEngine").value = initialEngine || appConfig.engine;
  document.getElementById("setWsSpeedMode").value =
    appConfig.webspeech_speed_mode === "smart" ? "smart" : "fast";
  document.getElementById("setGroqKey").value = appConfig.groq_api_key || "";
  document.getElementById("setGeminiKey").value = appConfig.gemini_api_key || "";
  document.getElementById("setGroqKey").type = "password";
  document.getElementById("setGeminiKey").type = "password";
  document.getElementById("btnToggleKeyVis").textContent = "দেখুন";

  populateMicSelect(appConfig.input_device_name);
  document.getElementById("setLivePause").value = String(appConfig.continuous_pause_sec.toFixed(1));
  document.getElementById("setAutoStop").value = String(appConfig.auto_stop_silence_sec.toFixed(1));
  document.getElementById("setSoundCues").checked = !!appConfig.sound_cues;

  if (appConfig.hotkey_mode === "dual") {
    document.getElementById("rbHotkeyDual").checked = true;
  } else if (appConfig.hotkey_mode === "ptt") {
    document.getElementById("rbHotkeyPtt").checked = true;
  } else {
    document.getElementById("rbHotkeyToggle").checked = true;
  }
  capKeys = {
    toggle: appConfig.toggle_hotkey || "F4",
    start: appConfig.start_hotkey || "F4",
    stop: appConfig.stop_hotkey || "F9",
    rewrite: appConfig.rewrite_hotkey || "Control+Shift+F4",
  };
  document.getElementById("btnCapToggle").textContent = formatHotkey(capKeys.toggle);
  document.getElementById("btnCapStart").textContent = formatHotkey(capKeys.start);
  document.getElementById("btnCapStop").textContent = formatHotkey(capKeys.stop);
  document.getElementById("btnCapRewrite").textContent = formatHotkey(capKeys.rewrite);

  document.getElementById("setSmartCleanup").checked = !!appConfig.smart_cleanup;
  document.getElementById("setSmartPunct").checked = !!appConfig.smart_punctuation;
  document.getElementById("setTechTermFix").checked = appConfig.tech_term_fix !== false;
  document.getElementById("setAppAwareTone").checked = appConfig.app_aware_tone !== false;
  document.getElementById("setAutoFallback").checked = appConfig.auto_fallback !== false;
  document.getElementById("setCustomDict").value = appConfig.custom_dictionary || "";
  document.getElementById("setVoiceMacros").value = appConfig.voice_macros || "";
  document.getElementById("setTypingMode").value = appConfig.typing_mode || "smart";
  document.getElementById("setAppendSpace").checked = !!appConfig.append_space;
  document.getElementById("setPasteDelay").value = String(appConfig.paste_delay_ms || 120);
  document.getElementById("setHudMode").value = appConfig.hud_mode || "always";
  document.getElementById("setHudPreview").checked = appConfig.hud_preview_bubble !== false;
  document.getElementById("setMinimizeTray").checked = !!appConfig.minimize_to_tray;
  document.getElementById("setAutoStart").checked = !!appConfig.start_with_windows;

  updateSettingsEngineUI();
  updateHotkeyRowsUI();
  document.getElementById("settingsModal").classList.add("open");
}

async function closeSettingsModal() {
  activeCaptureTarget = null;
  document.querySelectorAll(".hotkey-btn").forEach((b) => b.classList.remove("capturing"));
  document.getElementById("settingsModal").classList.remove("open");
  await invoke("resume_hotkeys").catch((err) => showFeedback(String(err), "error"));
}

function beginHotkeyCapture(which, btnEl) {
  activeCaptureTarget = which;
  document.querySelectorAll(".hotkey-btn").forEach((b) => b.classList.remove("capturing"));
  btnEl.classList.add("capturing");
  btnEl.textContent = "যেকোনো কী চাপুন... (Esc বাতিল)";
}

window.addEventListener("keydown", (e) => {
  if (!activeCaptureTarget) return;
  e.preventDefault();
  e.stopPropagation();

  const btnMap = {
    toggle: document.getElementById("btnCapToggle"),
    start: document.getElementById("btnCapStart"),
    stop: document.getElementById("btnCapStop"),
    rewrite: document.getElementById("btnCapRewrite"),
  };
  const btn = btnMap[activeCaptureTarget];

  if (e.key === "Escape") {
    btn.classList.remove("capturing");
    btn.textContent = formatHotkey(capKeys[activeCaptureTarget]);
    activeCaptureTarget = null;
    return;
  }

  if (["Control", "Shift", "Alt", "Meta"].includes(e.key)) return;

  const parts = [];
  if (e.ctrlKey) parts.push("Control");
  if (e.altKey) parts.push("Alt");
  if (e.shiftKey) parts.push("Shift");

  let keyPart = "";
  if (/^F([1-9]|1[0-2])$/i.test(e.key)) {
    keyPart = e.key.toUpperCase();
  } else if (e.key === " ") {
    keyPart = "Space";
  } else if (e.key === "Enter") {
    keyPart = "Enter";
  } else if (/^[a-zA-Z0-9]$/.test(e.key)) {
    keyPart = e.key.toUpperCase();
  }
  if (!keyPart) return;

  parts.push(keyPart);
  const combo = parts.join("+");
  capKeys[activeCaptureTarget] = combo;
  btn.classList.remove("capturing");
  btn.textContent = formatHotkey(combo);
  activeCaptureTarget = null;
});

async function triggerServiceRestart() {
  const hdrBtn = document.getElementById("btnRestartHeader");
  const ftrBtn = document.getElementById("btnRestartFooter");
  if (hdrBtn) hdrBtn.disabled = true;
  if (ftrBtn) ftrBtn.disabled = true;
  showFeedback("সার্ভিস রিস্টার্ট হচ্ছে — অনুগ্রহ করে অপেক্ষা করুন...", "active", true);
  try {
    await invoke("restart_service");
  } catch (err) {
    if (hdrBtn) hdrBtn.disabled = false;
    if (ftrBtn) ftrBtn.disabled = false;
    showFeedback(String(err), "error");
  }
}

// Wire DOM events
document.getElementById("btnRestartHeader").addEventListener("click", triggerServiceRestart);
document.getElementById("btnRestartFooter").addEventListener("click", triggerServiceRestart);
document.getElementById("btnTheme").addEventListener("click", () => invoke("toggle_theme"));
document.getElementById("btnSettings").addEventListener("click", () => openSettingsModal());
document.getElementById("btnMinimize").addEventListener("click", () => invoke("minimize_main_window"));
document.getElementById("btnClose").addEventListener("click", () => invoke("close_or_hide_main_window"));

document.getElementById("btnMic").addEventListener("click", () => invoke("toggle_recording"));
document.getElementById("btnCancelRec").addEventListener("click", () => invoke("cancel_recording"));
document.getElementById("btnRetryLast").addEventListener("click", async () => {
  const sel = document.getElementById("retryEngineSelect");
  const picked = sel && sel.value ? sel.value : null;
  try {
    const info = await invoke("retry_last_audio", { engine: picked });
    showFeedback(String(info), "active", true);
  } catch (err) {
    showFeedback(String(err), "error");
  }
});

// Engine Switcher Popup
const engineMenu = document.getElementById("engineMenu");
document.getElementById("btnEnginePill").addEventListener("click", (e) => {
  e.stopPropagation();
  engineMenu.classList.toggle("open");
});

document.addEventListener("click", () => {
  engineMenu.classList.remove("open");
});

document.querySelectorAll(".engine-menu-item[data-engine]").forEach((btn) => {
  btn.addEventListener("click", async () => {
    engineMenu.classList.remove("open");
    const eid = btn.dataset.engine;
    const ok = await invoke("set_engine", { engine: eid });
    if (!ok) {
      openSettingsModal(eid);
    } else if (eid === "webspeech" && !webspeechStatus.connected) {
      showFeedback(
        "Live WebSpeech চালু ✓ — ‘Chrome খুলুন’ বাটনে ক্লিক করে হেল্পার ট্যাব খুলুন",
        "success"
      );
    } else {
      showFeedback(`ভয়েস ইঞ্জিন: ${ENGINE_LABELS[eid]} চালু হয়েছে ✓`, "success");
    }
  });
});

async function openChromeHelper() {
  try {
    const msg = await invoke("open_webspeech_helper");
    showFeedback(String(msg), "success");
  } catch (err) {
    showFeedback(String(err), "error");
  }
}

document.getElementById("btnOpenChromeHelper").addEventListener("click", openChromeHelper);
document.getElementById("btnSetOpenChrome").addEventListener("click", openChromeHelper);
document.getElementById("btnWsFast").addEventListener("click", () => {
  invoke("set_webspeech_speed_mode", { mode: "fast" });
  showFeedback("Fast Mode (~0.1s) চালু — টেক-শব্দ ফিক্স ও কাস্টম ডিকশনারি ✓", "success");
});
document.getElementById("btnWsSmart").addEventListener("click", () => {
  invoke("set_webspeech_speed_mode", { mode: "smart" });
  showFeedback("Smart Auto-Fix (~0.5s) চালু — Groq/Gemini AI ক্লিনারসহ ✓", "success");
});

document.getElementById("btnOpenKeySettings").addEventListener("click", () => {
  engineMenu.classList.remove("open");
  openSettingsModal();
});

// Language & Mode selectors
document.querySelectorAll("#langRow .seg-btn").forEach((btn) => {
  btn.addEventListener("click", () => invoke("set_language", { language: btn.dataset.lang }));
});

document.querySelectorAll("#modeRow .seg-btn").forEach((btn) => {
  btn.addEventListener("click", async () => {
    try {
      await invoke("set_dictation_mode", { mode: btn.dataset.mode });
      showFeedback(
        btn.dataset.mode === "continuous"
          ? "লাইভ কনটিনিউয়াস মোড চালু — প্রতি বাক্য শেষে অটো-টাইপ হবে ✓"
          : "সিঙ্গেল মোড চালু — বলা শেষে স্টপ চাপলে টাইপ হবে ✓",
        "success"
      );
    } catch (err) {
      showFeedback(String(err), "error");
    }
  });
});

document.getElementById("chipHud").addEventListener("click", () => invoke("toggle_hud_quick"));
document.getElementById("chipTranslate").addEventListener("click", () =>
  invoke("set_quick_flag", {
    key: "translate_to_english",
    value: !appConfig.translate_to_english,
  })
);
document.getElementById("chipCleanup").addEventListener("click", () =>
  invoke("set_quick_flag", { key: "smart_cleanup", value: !appConfig.smart_cleanup })
);
document.getElementById("chipPunct").addEventListener("click", () =>
  invoke("set_quick_flag", { key: "smart_punctuation", value: !appConfig.smart_punctuation })
);
document.getElementById("chipSound").addEventListener("click", () =>
  invoke("set_quick_flag", { key: "sound_cues", value: !appConfig.sound_cues })
);

document.getElementById("btnClearHistory").addEventListener("click", () => invoke("clear_history"));

// Settings Modal Events
document.getElementById("btnCloseSettings").addEventListener("click", closeSettingsModal);
document.getElementById("btnCancelSettings").addEventListener("click", closeSettingsModal);
document.getElementById("setEngine").addEventListener("change", updateSettingsEngineUI);
document.getElementById("rbHotkeyToggle").addEventListener("change", updateHotkeyRowsUI);
document.getElementById("rbHotkeyPtt").addEventListener("change", updateHotkeyRowsUI);
document.getElementById("rbHotkeyDual").addEventListener("change", updateHotkeyRowsUI);
document.getElementById("btnCapToggle").addEventListener("click", (e) => beginHotkeyCapture("toggle", e.currentTarget));
document.getElementById("btnCapStart").addEventListener("click", (e) => beginHotkeyCapture("start", e.currentTarget));
document.getElementById("btnCapStop").addEventListener("click", (e) => beginHotkeyCapture("stop", e.currentTarget));
document.getElementById("btnCapRewrite").addEventListener("click", (e) => beginHotkeyCapture("rewrite", e.currentTarget));

document.getElementById("btnToggleKeyVis").addEventListener("click", (e) => {
  const groqIn = document.getElementById("setGroqKey");
  const gemIn = document.getElementById("setGeminiKey");
  const show = groqIn.type === "password";
  groqIn.type = show ? "text" : "password";
  gemIn.type = show ? "text" : "password";
  e.currentTarget.textContent = show ? "লুকান" : "দেখুন";
});

document.getElementById("btnGetFreeKey").addEventListener("click", (e) => {
  e.preventDefault();
  const eng = document.getElementById("setEngine").value;
  const url = eng === "groq" ? "https://console.groq.com/keys" : "https://aistudio.google.com/apikey";
  invoke("open_external_url", { url }).catch(() => {});
});

document.getElementById("btnVerifyKey").addEventListener("click", async () => {
  const eng = document.getElementById("setEngine").value;
  const key =
    eng === "groq"
      ? document.getElementById("setGroqKey").value.trim()
      : document.getElementById("setGeminiKey").value.trim();
  const statusEl = document.getElementById("setKeyStatus");
  statusEl.className = "key-status visible";
  statusEl.textContent = "যাচাই করা হচ্ছে...";

  try {
    const msg = await invoke("test_api_key", { engine: eng, apiKey: key });
    statusEl.className = "key-status visible ok";
    statusEl.textContent = msg;
  } catch (err) {
    statusEl.className = "key-status visible err";
    statusEl.textContent = String(err);
  }
});

function updateFooterVersionBadge() {
  const el = document.getElementById("footerVersion");
  const aboutBtn = document.getElementById("btnAbout");
  const hasUpd = !!(latestUpdateInfo && latestUpdateInfo.has_update);
  if (el) {
    el.textContent = hasUpd ? `v${appVersion} • আপডেট` : `v${appVersion}`;
    el.classList.toggle("has-update", hasUpd);
    el.title = hasUpd
      ? `নতুন আপডেট v${latestUpdateInfo.latest_version} পাওয়া গেছে — ক্লিক করে দেখুন`
      : "অ্যাপ সম্পর্কে ও আপডেট চেক করুন";
  }
  if (aboutBtn) {
    aboutBtn.classList.toggle("has-update", hasUpd);
    aboutBtn.title = hasUpd
      ? `সম্পর্কে ও আপডেট (v${latestUpdateInfo.latest_version} উপলব্ধ)`
      : "সম্পর্কে ও আপডেট";
  }
}

function renderUpdateInfo(info, errText = null) {
  const box = document.getElementById("updateStatusBox");
  const notes = document.getElementById("updateNotesBox");
  const installBtn = document.getElementById("btnInstallUpdate");
  const relBtn = document.getElementById("btnOpenReleasePage");
  if (!box || !notes || !installBtn || !relBtn) return;

  box.className = "update-status-box";
  notes.classList.remove("visible");
  notes.textContent = "";
  installBtn.style.display = "none";
  relBtn.style.display = "none";

  if (errText) {
    box.classList.add("err");
    box.textContent = errText;
    relBtn.style.display = "inline-flex";
    return;
  }

  if (!info) {
    box.textContent = "GitHub Releases থেকে সর্বশেষ আপডেট যাচাই করতে নিচের বাটনে ক্লিক করুন।";
    return;
  }

  if (info.has_update) {
    box.classList.add("avail");
    const sizeLabel = info.asset_size_bytes
      ? ` • ${(info.asset_size_bytes / (1024 * 1024)).toFixed(1)} MB`
      : "";
    box.textContent = `নতুন সংস্করণ v${info.latest_version} পাওয়া গেছে! (${info.published_at || "সর্বশেষ রিলিজ"}${sizeLabel})`;
    if (info.release_notes) {
      notes.textContent = info.release_notes;
      notes.classList.add("visible");
    }
    if (info.asset_url) {
      installBtn.style.display = "inline-flex";
      installBtn.disabled = false;
      installBtn.textContent = `v${info.latest_version} আপডেট করুন`;
    }
    relBtn.style.display = "inline-flex";
  } else {
    box.classList.add("ok");
    box.textContent = `আপনি সর্বশেষ সংস্করণে (v${info.current_version}) আছেন ✓`;
    relBtn.style.display = "inline-flex";
  }
}

function openAboutModal() {
  document.getElementById("aboutVersionTag").textContent = `v${appVersion} • Rust + Tauri v2`;
  document.getElementById("updateCurrentVer").textContent = `বর্তমান: v${appVersion}`;
  document.getElementById("aboutDevName").textContent = appMeta.developer_name;
  const repoSlug = String(appMeta.github_url || "").replace(/^https?:\/\/github\.com\//, "");
  document.getElementById("aboutGithubLabel").textContent = `${repoSlug || "rafizulhasan/Bangla-Voice-Type"} ↗`;
  renderUpdateInfo(latestUpdateInfo);
  document.getElementById("settingsModal").classList.remove("open");
  document.getElementById("aboutModal").classList.add("open");
}

function closeAboutModal() {
  document.getElementById("aboutModal").classList.remove("open");
}

async function runUpdateCheck() {
  const btn = document.getElementById("btnCheckUpdate");
  const box = document.getElementById("updateStatusBox");
  btn.disabled = true;
  box.className = "update-status-box";
  box.textContent = "GitHub থেকে সর্বশেষ সংস্করণ যাচাই করা হচ্ছে...";
  try {
    const info = await invoke("check_for_updates");
    latestUpdateInfo = info;
    updateFooterVersionBadge();
    renderUpdateInfo(info);
  } catch (err) {
    renderUpdateInfo(null, String(err));
  } finally {
    btn.disabled = false;
  }
}

async function triggerInstallUpdate() {
  if (!latestUpdateInfo || !latestUpdateInfo.asset_url) return;
  const installBtn = document.getElementById("btnInstallUpdate");
  const checkBtn = document.getElementById("btnCheckUpdate");
  const box = document.getElementById("updateStatusBox");
  installBtn.disabled = true;
  checkBtn.disabled = true;
  box.className = "update-status-box avail";
  box.textContent = "আপডেট ডাউনলোড হচ্ছে — অনুগ্রহ করে অপেক্ষা করুন...";
  try {
    const msg = await invoke("install_app_update", {
      assetUrl: latestUpdateInfo.asset_url,
      expectedSize: latestUpdateInfo.asset_size_bytes ?? null,
    });
    box.className = "update-status-box ok";
    box.textContent = String(msg);
  } catch (err) {
    box.className = "update-status-box err";
    box.textContent = String(err);
    installBtn.disabled = false;
    checkBtn.disabled = false;
  }
}

document.getElementById("btnRefreshMic").addEventListener("click", async () => {
  const cur = document.getElementById("setMic").value;
  devices = await invoke("list_devices");
  populateMicSelect(cur);
});

document.getElementById("btnResetHud").addEventListener("click", () => invoke("reset_hud_position"));
document.getElementById("btnRestartSettings").addEventListener("click", triggerServiceRestart);

// About & Update Events
document.getElementById("btnAbout").addEventListener("click", openAboutModal);
document.getElementById("footerVersion").addEventListener("click", openAboutModal);
document.getElementById("btnCloseAbout").addEventListener("click", closeAboutModal);
document.getElementById("btnCloseAboutFooter").addEventListener("click", closeAboutModal);
document.getElementById("aboutModal").addEventListener("click", (e) => {
  if (e.target.id === "aboutModal") closeAboutModal();
});
document.getElementById("btnCheckUpdate").addEventListener("click", runUpdateCheck);
document.getElementById("btnInstallUpdate").addEventListener("click", triggerInstallUpdate);
document.getElementById("btnOpenReleasePage").addEventListener("click", () => {
  const url = (latestUpdateInfo && latestUpdateInfo.release_url) || `${appMeta.github_url}/releases`;
  invoke("open_external_url", { url }).catch((err) => showFeedback(String(err), "error"));
});
document.getElementById("linkDeveloper").addEventListener("click", () => {
  invoke("open_external_url", { url: appMeta.developer_telegram_url }).catch((err) =>
    showFeedback(String(err), "error")
  );
});
document.getElementById("linkGithub").addEventListener("click", () => {
  invoke("open_external_url", { url: appMeta.github_url }).catch((err) =>
    showFeedback(String(err), "error")
  );
});

document.getElementById("btnSaveSettings").addEventListener("click", async () => {
  const micVal = document.getElementById("setMic").value;
  const updated = {
    ...appConfig,
    engine: document.getElementById("setEngine").value,
    webspeech_speed_mode: document.getElementById("setWsSpeedMode").value === "smart" ? "smart" : "fast",
    groq_api_key: document.getElementById("setGroqKey").value.trim(),
    gemini_api_key: document.getElementById("setGeminiKey").value.trim(),
    input_device_name: micVal ? micVal : null,
    continuous_pause_sec: parseFloat(document.getElementById("setLivePause").value) || 1.3,
    auto_stop_silence_sec: parseFloat(document.getElementById("setAutoStop").value) || 0.0,
    sound_cues: document.getElementById("setSoundCues").checked,
    hotkey_mode: document.getElementById("rbHotkeyDual").checked
      ? "dual"
      : document.getElementById("rbHotkeyPtt").checked
        ? "ptt"
        : "toggle",
    toggle_hotkey: capKeys.toggle,
    start_hotkey: capKeys.start,
    stop_hotkey: capKeys.stop,
    rewrite_hotkey: capKeys.rewrite,
    smart_cleanup: document.getElementById("setSmartCleanup").checked,
    smart_punctuation: document.getElementById("setSmartPunct").checked,
    tech_term_fix: document.getElementById("setTechTermFix").checked,
    app_aware_tone: document.getElementById("setAppAwareTone").checked,
    auto_fallback: document.getElementById("setAutoFallback").checked,
    custom_dictionary: document.getElementById("setCustomDict").value,
    voice_macros: document.getElementById("setVoiceMacros").value,
    typing_mode: document.getElementById("setTypingMode").value,
    append_space: document.getElementById("setAppendSpace").checked,
    paste_delay_ms: parseInt(document.getElementById("setPasteDelay").value, 10) || 120,
    hud_mode: document.getElementById("setHudMode").value,
    hud_preview_bubble: document.getElementById("setHudPreview").checked,
    minimize_to_tray: document.getElementById("setMinimizeTray").checked,
    start_with_windows: document.getElementById("setAutoStart").checked,
  };

  try {
    await invoke("save_settings", { newConfig: updated });
    activeCaptureTarget = null;
    document.getElementById("settingsModal").classList.remove("open");
    showFeedback("সেটিংস সংরক্ষিত হয়েছে ✓", "success");
  } catch (err) {
    showFeedback(String(err), "error");
  }
});

// Tauri Event Listeners
async function init() {
  const boot = await invoke("get_bootstrap_state");
  appConfig = boot.config;
  appVersion = boot.version || "2.1.0";
  if (boot.meta) {
    appMeta = boot.meta;
  }
  engineState = boot.engine_state;
  devices = boot.devices;
  hasLastAudio = !!boot.has_last_audio;
  if (boot.webspeech_status) {
    webspeechStatus = boot.webspeech_status;
  }
  updateFooterVersionBadge();
  renderConfig();

  await listen("webspeech-status", (e) => {
    if (e.payload) {
      webspeechStatus = e.payload;
      renderWebSpeechStrip();
    }
  });

  await listen("webspeech-interim", (e) => {
    const payload = e.payload || {};
    const liveText = String(payload.display_text || "").replace(/\s+/g, " ").trim();
    if (engineState === "recording" && liveText) {
      showFeedback(`● ${liveText}`, "active", true);
    }
  });

  await listen("webspeech-fixing", (e) => {
    if (e.payload) {
      showFeedback("✦ স্মার্ট অটো-ফিক্স হচ্ছে...", "active", true);
    }
  });

  await listen("last-audio-ready", (e) => {
    hasLastAudio = !!e.payload;
    renderStatus();
  });

  await listen("config-updated", (e) => {
    appConfig = e.payload;
    renderConfig();
  });

  await listen("rewrite-mode", (e) => {
    isRewriteMode = !!e.payload;
    renderStatus();
  });

  await listen("active-tone", (e) => {
    activeTone = String(e.payload || "neutral");
  });

  await listen("engine-state", (e) => {
    engineState = e.payload;
    if (engineState === "recording") {
      durationSec = 0;
      renderStatus();
      const toneNote = TONE_LABELS[activeTone] ? ` [${TONE_LABELS[activeTone]}]` : "";
      showFeedback(
        isRewriteMode
          ? "ভয়েস এডিট শুনছি — সিলেক্টেড টেক্সট কী করতে হবে বলুন..."
          : appConfig?.translate_to_english
            ? `বাংলা → English শুনছি${toneNote} — বাংলায় বলুন, ইংরেজিতে টাইপ হবে...`
            : appConfig?.dictation_mode === "continuous"
              ? `লাইভ শুনছি${toneNote} — কথা বলুন, প্রতিটি বাক্য শেষে সাথে সাথে টাইপ হবে...`
              : `বাংলায় পরিষ্কার করে কথা বলুন${toneNote}...`,
        "active",
        true
      );
    } else if (engineState === "processing") {
      renderStatus();
      showFeedback(
        isRewriteMode ? "সিলেক্টেড টেক্সট এডিট হচ্ছে..." : "কথা টেক্সটে রূপান্তর হচ্ছে...",
        "active",
        true
      );
    } else {
      renderStatus();
      resetFeedback();
    }
  });

  await listen("audio-levels", (e) => {
    const levels = e.payload;
    if (!Array.isArray(levels)) return;
    for (let i = 0; i < waveBars.length; i++) {
      const val = levels[i] ?? 0.08;
      const h = engineState === "idle" ? 5 + (1 - Math.abs(i - 11.5) / 12) * 4 : Math.max(5, Math.round(val * 32));
      waveBars[i].style.height = `${h}px`;
    }
  });

  await listen("recording-duration", (e) => {
    if (engineState === "recording") {
      durationSec = Number(e.payload) || 0;
      const prefix = isRewriteMode
        ? "ভয়েস এডিট"
        : appConfig?.dictation_mode === "continuous"
          ? "লাইভ"
          : "শুনছি";
      document.getElementById("statusText").textContent = `${prefix} ${formatTimer(durationSec)}`;
    }
  });

  await listen("chunk-processing", (e) => {
    if (engineState === "recording" && appConfig?.dictation_mode === "continuous") {
      showFeedback(
        e.payload ? "বাক্য রূপান্তর ও টাইপ হচ্ছে..." : "লাইভ শুনছি — পরের বাক্য বলুন...",
        "active",
        true
      );
    }
  });

  await listen("transcription-done", (e) => {
    const { is_chunk, pasted, engine_used, fallback_from, is_rewrite, translated, macro_expanded } =
      e.payload;
    const fbNote = fallback_from
      ? ` (${ENGINE_LABELS[fallback_from] || fallback_from} → ${ENGINE_LABELS[engine_used] || engine_used})`
      : "";
    if (is_rewrite) {
      showFeedback(
        pasted ? `ভয়েস এডিট সম্পন্ন ও রিপ্লেস হয়েছে ✓` : `ভয়েস এডিট ক্লিপবোর্ডে কপি হয়েছে ✓`,
        "success"
      );
    } else if (macro_expanded) {
      showFeedback(pasted ? `ভয়েস ম্যাক্রো পেস্ট হয়েছে ✓` : `ভয়েস ম্যাক্রো কপি হয়েছে ✓`, "success");
    } else if (translated) {
      showFeedback(
        pasted
          ? `বাংলা → English অনুবাদ টাইপ হয়েছে${fbNote} ✓`
          : `বাংলা → English অনুবাদ কপি হয়েছে${fbNote} ✓`,
        "success"
      );
    } else if (!pasted) {
      showFeedback(`ক্লিপবোর্ডে কপি হয়েছে${fbNote} — অন্য অ্যাপে কার্সর রেখে সরাসরি টাইপ করুন ✓`, "success");
    } else {
      showFeedback(
        (is_chunk ? "লাইভ টাইপ হয়েছে" : "সফলভাবে টাইপ হয়েছে") + `${fbNote} ✓`,
        "success"
      );
    }
  });

  await listen("mic-silent-warning", (e) => {
    const isSilent = !!e.payload;
    if (engineState !== "recording") return;
    if (isSilent) {
      showFeedback(
        "কোনো শব্দ পাওয়া যাচ্ছে না — মাইক্রোফোন মিউট আছে কি না বা সঠিক মাইক সিলেক্ট আছে কি না দেখুন!",
        "error",
        true
      );
    } else {
      showFeedback(
        appConfig?.dictation_mode === "continuous"
          ? "লাইভ শুনছি — কথা বলুন, প্রতিটি বাক্য শেষে সাথে সাথে টাইপ হবে..."
          : "বাংলায় পরিষ্কার করে কথা বলুন...",
        "active",
        true
      );
    }
  });

  await listen("voice-error", (e) => {
    showFeedback(String(e.payload), "error");
  });

  await listen("voice-info", (e) => {
    showFeedback(String(e.payload), "default");
  });

  await listen("open-settings-engine", (e) => {
    openSettingsModal(String(e.payload));
  });

  await listen("open-about-modal", () => {
    openAboutModal();
  });

  await listen("update-available", (e) => {
    const info = e.payload;
    if (info && info.has_update) {
      latestUpdateInfo = info;
      updateFooterVersionBadge();
      showFeedback(
        `নতুন আপডেট v${info.latest_version} পাওয়া গেছে — ℹ আইকন বা ভার্সনে ক্লিক করে আপডেট করুন`,
        "success"
      );
    }
  });
}

init();
