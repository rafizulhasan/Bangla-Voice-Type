const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const { getCurrentWindow } = window.__TAURI__.window;

const pill = document.getElementById("hudPill");
const micBtn = document.getElementById("hudMicBtn");
const micSvg = document.getElementById("hudMicSvg");
const cancelBtn = document.getElementById("hudCancelBtn");
const btnLive = document.getElementById("hudBtnLive");
const btnSingle = document.getElementById("hudBtnSingle");

let curState = "idle";
let curMode = "single";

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
  pill.classList.remove("recording", "processing");
  if (state === "recording") {
    pill.classList.add("recording");
    invoke("resize_hud", { width: 170, height: 50 });
  } else if (state === "processing") {
    pill.classList.add("processing");
    invoke("resize_hud", { width: 140, height: 50 });
  } else {
    micBtn.style.boxShadow = "none";
    invoke("resize_hud", { width: 140, height: 50 });
  }
  renderHudIcon(state);
}

function applyHudConfig(cfg) {
  if (!cfg) return;
  document.documentElement.setAttribute("data-theme", cfg.theme === "light" ? "light" : "dark");
  curMode = cfg.dictation_mode === "continuous" ? "continuous" : "single";
  btnLive.classList.toggle("active", curMode === "continuous");
  btnSingle.classList.toggle("active", curMode !== "continuous");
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
  await listen("engine-state", (e) => applyHudState(e.payload));
  await listen("audio-levels", (e) => {
    if (curState !== "recording" || !Array.isArray(e.payload) || !e.payload.length) return;
    const avg = e.payload.reduce((a, b) => a + b, 0) / e.payload.length;
    const spread = 2 + avg * 6;
    micBtn.style.boxShadow = `0 0 0 ${spread.toFixed(1)}px rgba(244, 63, 94, ${(0.22 + avg * 0.38).toFixed(2)})`;
  });
}

initHud();
