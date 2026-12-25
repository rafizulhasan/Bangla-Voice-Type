const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const { getCurrentWindow } = window.__TAURI__.window;

const pill = document.getElementById("hudPill");
const bubble = document.getElementById("hudBubble");
const micBtn = document.getElementById("hudMicBtn");
const micSvg = document.getElementById("hudMicSvg");
const cancelBtn = document.getElementById("hudCancelBtn");
const btnLive = document.getElementById("hudBtnLive");
const btnSingle = document.getElementById("hudBtnSingle");

let curState = "idle";
let curMode = "single";
let previewEnabled = true;
let translateMode = false;
let isRewrite = false;
let bubbleVisible = false;
let bubbleMode = "none";
let bubbleHideTimer = null;

function syncHudSize() {
  const baseW = curState === "recording" ? 170 : 140;
  if (bubbleVisible) {
    const text = bubble.textContent || "";
    const len = text.length;
    const isMulti = bubbleMode === "live" && len > 42;
    const targetW = bubbleMode === "live"
      ? Math.max(baseW, len > 28 ? 396 : 310)
      : Math.max(baseW, len > 40 ? 340 : 300);
    // Estimate lines at ~46 Bangla/ASCII chars per line so resizing from compact width never wraps awkwardly
    const estLines = isMulti ? Math.min(3, Math.ceil(len / 46)) : 1;
    const targetH = estLines === 1 ? 88 : estLines === 2 ? 106 : 124;
    invoke("resize_hud", { width: targetW, height: targetH });
  } else {
    invoke("resize_hud", { width: baseW, height: 50 });
  }
}

function showBubble(
  text,
  { persist = false, rewrite = false, live = false, fixing = false, mode = "" } = {}
) {
  if (!previewEnabled || !text) return;
  if (bubbleHideTimer) {
    clearTimeout(bubbleHideTimer);
    bubbleHideTimer = null;
  }
  bubble.textContent = text;
  bubble.classList.add("visible");
  bubble.classList.toggle("rewrite", !!rewrite);
  bubble.classList.toggle("live", !!live);
  bubble.classList.toggle("fixing", !!fixing);
  bubbleVisible = true;
  bubbleMode = mode || (live ? "live" : fixing ? "fixing" : rewrite ? "rewrite" : persist ? "info" : "done");
  syncHudSize();
  if (!persist) {
    bubbleHideTimer = setTimeout(() => {
      hideBubble();
    }, 3600);
  }
}

function hideBubble() {
  if (bubbleHideTimer) {
    clearTimeout(bubbleHideTimer);
    bubbleHideTimer = null;
  }
  if (!bubbleVisible) return;
  bubble.classList.remove("visible", "rewrite", "live", "fixing");
  bubbleVisible = false;
  bubbleMode = "none";
  syncHudSize();
}

function renderHudIcon(state) {
  if (state === "recording") {
    micSvg.innerHTML = `<rect x="6" y="6" width="12" height="12" rx="3" fill="#FFFFFF"/>`;
  } else if (state === "processing") {
    micSvg.innerHTML = `<circle cx="6.5" cy="12" r="2" fill="#FFFFFF"/><circle cx="12" cy="12" r="2" fill="#FFFFFF"/><circle cx="17.5" cy="12" r="2" fill="#FFFFFF"/>`;
  } else {
    micSvg.innerHTML = `<rect x="9" y="2.5" width="6" height="11" rx="3" fill="#FFFFFF"/><path d="M5.5 11.5C5.5 15.09 8.41 18 12 18C15.59 18 18.5 15.09 18.5 11.5" stroke="#FFFFFF" stroke-width="2.2" stroke-linecap="round"/><path d="M12 18V21.5M8.5 21.5H15.5" stroke="#FFFFFF" stroke-width="2.2" stroke-linecap="round"/>`;
  }
}

function applyHudState(state) {
  curState = state;
  pill.classList.remove("recording", "processing", "silent-warn", "rewrite");
  if (state === "recording") {
    pill.classList.add("recording");
    if (isRewrite) {
      pill.classList.add("rewrite");
      showBubble("ভয়েস এডিট — নির্দেশনা বলুন...", { persist: true, rewrite: true });
    } else if (translateMode) {
      showBubble("বাংলা → EN শুনছি...", { persist: true });
    } else {
      syncHudSize();
    }
  } else if (state === "processing") {
    pill.classList.add("processing");
    if (isRewrite) {
      pill.classList.add("rewrite");
      showBubble("সিলেক্টেড টেক্সট এডিট হচ্ছে...", { persist: true, rewrite: true });
    } else {
      syncHudSize();
    }
  } else {
    micBtn.style.boxShadow = "none";
    if (bubbleVisible && !bubbleHideTimer) {
      hideBubble();
    } else {
      syncHudSize();
    }
  }
  renderHudIcon(state);
}

function applyHudConfig(cfg) {
  if (!cfg) return;
  document.documentElement.setAttribute("data-theme", cfg.theme === "light" ? "light" : "dark");
  curMode = cfg.dictation_mode === "continuous" ? "continuous" : "single";
  previewEnabled = cfg.hud_preview_bubble !== false;
  translateMode = !!cfg.translate_to_english;
  btnLive.classList.toggle("active", curMode === "continuous");
  btnSingle.classList.toggle("active", curMode !== "continuous");
  if (!previewEnabled) {
    hideBubble();
  }
}

micBtn.addEventListener("click", (e) => {
  e.stopPropagation();
  invoke("toggle_recording");
});

cancelBtn.addEventListener("click", (e) => {
  e.stopPropagation();
  invoke("cancel_recording");
});

btnLive.addEventListener("click", (e) => {
  e.stopPropagation();
  invoke("set_dictation_mode", { mode: "continuous" }).catch(() => {});
});

btnSingle.addEventListener("click", (e) => {
  e.stopPropagation();
  invoke("set_dictation_mode", { mode: "single" }).catch(() => {});
});

// Drag anywhere on background pill, double-click opens main window
pill.addEventListener("mousedown", async (e) => {
  if (e.button !== 0) return;
  if (e.target.closest("button")) return;
  if (e.detail === 2) {
    invoke("show_main_window");
    return;
  }
  try {
    await getCurrentWindow().startDragging();
    await invoke("save_hud_position");
  } catch (_) {}
});

async function initHud() {
  const boot = await invoke("get_bootstrap_state");
  applyHudConfig(boot.config);
  applyHudState(boot.engine_state);

  await listen("config-updated", (e) => applyHudConfig(e.payload));
  await listen("rewrite-mode", (e) => {
    isRewrite = !!e.payload;
    if (curState === "recording") {
      applyHudState("recording");
    }
  });
  await listen("engine-state", (e) => applyHudState(e.payload));
  await listen("webspeech-interim", (e) => {
    const payload = e.payload || {};
    const liveText = String(payload.display_text || "").replace(/\s+/g, " ").trim();
    if (liveText && curState === "recording") {
      showBubble(liveText, { persist: true, live: true, mode: "live" });
    } else if (!liveText && bubbleMode === "live") {
      hideBubble();
    }
  });
  await listen("webspeech-fixing", (e) => {
    if (e.payload) {
      showBubble("✦ অটো-ফিক্স হচ্ছে...", { persist: true, fixing: true, mode: "fixing" });
    } else if (bubbleMode === "fixing") {
      hideBubble();
    }
  });
  await listen("transcription-done", (e) => {
    const payload = e.payload || {};
    const raw = String(payload.text || "").replace(/\s+/g, " ").trim();
    if (!raw) return;
    const prefix = payload.is_rewrite
      ? "✦ "
      : payload.translated
        ? "EN: "
        : payload.macro_expanded
          ? "⚡ "
          : "✓ ";
    const snippet = raw.length > 72 ? `${raw.slice(0, 71)}…` : raw;
    showBubble(`${prefix}${snippet}`, { persist: false, rewrite: !!payload.is_rewrite, mode: "done" });
  });
  await listen("mic-silent-warning", (e) => {
    const warn = !!e.payload && curState === "recording";
    pill.classList.toggle("silent-warn", warn);
    micBtn.title = warn
      ? "মাইক্রোফোন থেকে কোনো শব্দ আসছে না — মিউট চেক করুন!"
      : "রেকর্ডিং শুরু / বন্ধ";
    if (warn) {
      showBubble("মাইক্রোফোনে শব্দ আসছে না — মিউট চেক করুন!", { persist: true });
    } else if (curState === "recording" && !isRewrite && !translateMode) {
      hideBubble();
    }
  });
  await listen("audio-levels", (e) => {
    if (curState !== "recording" || !Array.isArray(e.payload) || !e.payload.length) return;
    const avg = e.payload.reduce((a, b) => a + b, 0) / e.payload.length;
    const spread = 2 + avg * 6;
    micBtn.style.boxShadow = `0 0 0 ${spread.toFixed(1)}px rgba(244, 63, 94, ${(0.22 + avg * 0.38).toFixed(2)})`;
  });
}

initHud();
