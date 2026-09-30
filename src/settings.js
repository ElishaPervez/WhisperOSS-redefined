const { invoke } = window.__TAURI__.core;
const { getCurrentWindow } = window.__TAURI__.window;
const { listen } = window.__TAURI__.event;

const win = getCurrentWindow();
document.getElementById("min").onclick = () => win.minimize();
document.getElementById("close").onclick = () => {
  stopPhononPolling();
  win.hide();
};

const el = (id) => document.getElementById(id);
let vocabularyWords = [];
let currentProvider = "groq";
let providerModels = { groq: "whisper-large-v3-turbo", gemini: "gemini-3.5-transcribe-live" };
let keyStatus = { groq: false, gemini: false };
let phononTimer = null;
let phononBusy = false;
let phononGen = 0; // bumps on every start so a stale check can't stop a newer poll

const PROVIDERS = {
  groq: {
    keyLabel: "Groq API key",
    modelLabel: "Groq model",
    keyPlaceholder: "gsk_...",
    rejected: "Groq rejected this key, paste a new one",
  },
  gemini: {
    keyLabel: "Google API key",
    modelLabel: "Google transcription model",
    keyPlaceholder: "AIza...",
    rejected: "Google rejected this key, paste a new one",
  },
  // Local model: no key, no model name, no vocabulary, no AI formatting.
  phonon: { local: true },
};

function paintToggle(node, on) {
  node.classList.toggle("on", on);
}

function applyTheme(theme) {
  if (theme === "auto") delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = theme;
  for (const b of el("theme").children) {
    b.classList.toggle("active", b.dataset.theme === theme);
  }
}

function paintProviderSettings() {
  for (const button of el("provider").children) {
    button.classList.toggle("active", button.dataset.provider === currentProvider);
  }
  const meta = PROVIDERS[currentProvider];
  const local = Boolean(meta.local);
  el("key-row").hidden = local;
  el("model-row").hidden = local;
  el("phonon-row").hidden = !local;
  el("formatter-note").textContent = local ? "· off with Phonon, text stays on this PC" : "";
  renderVocabNote();
  if (local) {
    startPhononPolling();
    return;
  }
  stopPhononPolling();
  el("api-key-label").textContent = meta.keyLabel;
  el("model-label").textContent = meta.modelLabel;
  el("provider-model").value = providerModels[currentProvider] ?? "";
  el("api-key").value = "";
  el("api-key").type = "password";
  if (keyStatus[currentProvider]) {
    el("api-key").placeholder = "****************";
    setKeyFeedback("Saved", "ok");
  } else {
    el("api-key").placeholder = meta.keyPlaceholder;
    setKeyFeedback("No key saved", "err");
  }
}

const KEY_LABELS = {
  ctrl: "Ctrl", win: "Win", alt: "Alt", shift: "Shift",
  space: "Space", tab: "Tab", capslock: "Caps Lock",
};
const keyLabel = (n) => KEY_LABELS[n] || n.toUpperCase();

function renderCombo(names) {
  const box = el("combo-keys");
  box.innerHTML = "";
  names.forEach((n, i) => {
    if (i) {
      const p = document.createElement("span");
      p.className = "plus";
      p.textContent = "+";
      box.appendChild(p);
    }
    const k = document.createElement("span");
    k.className = "key";
    k.textContent = keyLabel(n);
    box.appendChild(k);
  });
}

function renderVocabulary() {
  const box = el("vocab");
  const input = el("vocab-input");
  box.replaceChildren();

  vocabularyWords.forEach((word, index) => {
    const chip = document.createElement("span");
    chip.className = "chip";

    const label = document.createElement("span");
    label.textContent = word;
    chip.appendChild(label);

    const remove = document.createElement("button");
    remove.type = "button";
    remove.className = "chip-remove";
    remove.textContent = "x";
    remove.setAttribute("aria-label", `Remove ${word}`);
    remove.onclick = async () => {
      vocabularyWords.splice(index, 1);
      await persistVocabulary();
    };
    chip.appendChild(remove);
    box.appendChild(chip);
  });

  box.appendChild(input);
  renderVocabNote();
}

function renderVocabNote() {
  let note = "";
  if (currentProvider === "phonon") note = "· Phonon ignores this list";
  else if (vocabularyWords.length > 50) note = "Whisper reads only about the last 150 words";
  el("vocab-note").textContent = note;
}

// --- local model (Phonon) status ---
function paintPhononStatus(status) {
  const node = el("phonon-status");
  let text;
  let kind = "";
  if (!status.runtime_present) {
    text = "Runtime folder not found";
    kind = "err";
  } else if (status.state === "ready") {
    text = "Ready";
    kind = "ok";
  } else if (status.state === "loading") {
    text = "Loading the model… (about 30–50 s)";
  } else if (status.state === "failed") {
    text = status.detail ? `Couldn't start · ${status.detail}` : "Couldn't start";
    kind = "err";
  } else if (status.state === "missing") {
    text = "Runtime folder not found";
    kind = "err";
  } else {
    text = "Not running";
  }
  node.textContent = `· ${text}`;
  node.className = `keyfeedback ${kind}`;
  // Don't overwrite a path the user is in the middle of typing.
  const dir = el("phonon-dir");
  if (document.activeElement !== dir) dir.value = status.runtime_dir || "";
}

async function refreshPhononStatus() {
  if (phononBusy) return;
  phononBusy = true;
  const gen = phononGen;
  try {
    // The Rust side can hide this window on its own; stop polling then.
    if (!(await win.isVisible())) {
      if (gen === phononGen) stopPhononPolling();
      return;
    }
    const status = await invoke("get_phonon_status");
    if (currentProvider === "phonon") paintPhononStatus(status);
  } catch (msg) {
    el("phonon-status").textContent = `· ${String(msg)}`;
    el("phonon-status").className = "keyfeedback err";
  } finally {
    phononBusy = false;
  }
}

function startPhononPolling() {
  if (phononTimer !== null) return;
  if (currentProvider !== "phonon" || document.visibilityState !== "visible") return;
  phononGen += 1;
  refreshPhononStatus();
  phononTimer = setInterval(refreshPhononStatus, 1000);
}

function stopPhononPolling() {
  if (phononTimer !== null) clearInterval(phononTimer);
  phononTimer = null;
}

document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "visible") startPhononPolling();
  else stopPhononPolling();
});

async function persistVocabulary() {
  renderVocabulary();
  await invoke("set_vocabulary", { value: vocabularyWords });
  el("status-text").textContent = "Vocabulary updated";
}

async function commitVocabulary() {
  const input = el("vocab-input");
  const word = input.value.trim();
  input.value = "";
  if (!word) return;
  if (vocabularyWords.some((existing) => existing.toLowerCase() === word.toLowerCase())) return;

  vocabularyWords.push(word);
  await persistVocabulary();
}

async function loadMics(selected) {
  const mics = await invoke("list_microphones");
  const sel = el("mic");
  sel.innerHTML = "";
  const def = document.createElement("option");
  def.value = "";
  def.textContent = "System default";
  sel.appendChild(def);
  for (const name of mics) {
    const o = document.createElement("option");
    o.value = name;
    o.textContent = name;
    sel.appendChild(o);
  }
  // A saved mic that is unplugged right now still shows, so the setting
  // does not silently look like it was reset.
  if (selected && !mics.includes(selected)) {
    const o = document.createElement("option");
    o.value = selected;
    o.textContent = `${selected} (not connected)`;
    sel.appendChild(o);
  }
  sel.value = selected || "";
}

async function refreshMic() {
  const cfg = await invoke("get_settings");
  await loadMics(cfg.input_device);
  const mic = await invoke("microphone_status");
  const note = el("mic-note");
  if (!mic.healthy) {
    note.textContent = "· no microphone available";
  } else if (cfg.input_device && mic.active && mic.active !== cfg.input_device) {
    note.textContent = `· unavailable, using ${mic.active}`;
  } else {
    note.textContent = "";
  }
}

async function load() {
  const cfg = await invoke("get_settings");
  paintToggle(el("live-transcript"), cfg.show_live_transcript);
  paintToggle(el("formatter"), cfg.use_formatter);
  paintToggle(el("casual"), cfg.casual_mode);
  paintToggle(el("autostart"), cfg.run_on_startup);
  applyTheme(cfg.theme);
  vocabularyWords = [...cfg.vocabulary];
  currentProvider = cfg.transcription_provider;
  providerModels = { groq: cfg.groq_model, gemini: cfg.gemini_model };
  keyStatus = await invoke("get_key_status");
  el("phonon-dir").value = cfg.phonon_runtime_dir || "";
  paintProviderSettings();
  renderVocabulary();

  renderCombo(cfg.hotkey);
  await refreshMic();

  const preroll = cfg.preroll_ms ?? 500;
  el("preroll").value = preroll;
  el("preroll-val").textContent = `${preroll} ms`;

  const postroll = cfg.postroll_ms ?? 250;
  el("postroll").value = postroll;
  el("postroll-val").textContent = `${postroll} ms`;
}

function setKeyFeedback(text, kind) {
  const f = el("key-feedback");
  f.textContent = text ? `· ${text}` : "";
  f.className = `keyfeedback ${kind || ""}`;
}

// --- toggles: optimistic paint, then persist ---
function wireToggle(id, command) {
  const node = el(id);
  node.onclick = async () => {
    const next = !node.classList.contains("on");
    paintToggle(node, next);
    await invoke(command, { value: next });
  };
}
wireToggle("live-transcript", "set_show_live_transcript");
wireToggle("formatter", "set_formatter");
wireToggle("casual", "set_casual");
wireToggle("autostart", "set_autostart");

// --- transcription provider and its separately retained model ---
for (const button of el("provider").children) {
  button.onclick = async () => {
    currentProvider = button.dataset.provider;
    paintProviderSettings();
    await invoke("set_transcription_provider", { value: currentProvider });
    el("status-text").textContent = `${button.textContent} selected`;
    // Show "Loading" straight away rather than on the next poll tick.
    if (currentProvider === "phonon") refreshPhononStatus();
  };
}

async function saveProviderModel() {
  const provider = currentProvider;
  if (!(provider in providerModels)) return;
  const input = el("provider-model");
  await invoke("set_provider_model", {
    provider,
    value: input.value.trim(),
  });
  const cfg = await invoke("get_settings");
  providerModels = { groq: cfg.groq_model, gemini: cfg.gemini_model };
  input.value = providerModels[currentProvider] ?? "";
  el("status-text").textContent = "Transcription model updated";
}
el("provider-model").onchange = saveProviderModel;
el("provider-model").onkeydown = (event) => {
  if (event.key === "Enter") el("provider-model").blur();
};

// --- local model runtime folder ---
el("phonon-dir").onchange = async () => {
  const input = el("phonon-dir");
  try {
    const status = await invoke("set_phonon_runtime_dir", { value: input.value.trim() });
    input.blur();
    paintPhononStatus(status);
    el("status-text").textContent = "Runtime folder updated";
  } catch (msg) {
    el("phonon-status").textContent = `· ${String(msg)}`;
    el("phonon-status").className = "keyfeedback err";
  }
};
el("phonon-dir").onkeydown = (event) => {
  if (event.key === "Enter") el("phonon-dir").blur();
};

// --- custom vocabulary ---
el("vocab-input").onkeydown = async (event) => {
  if (event.key !== "Enter" && event.key !== ",") return;
  event.preventDefault();
  await commitVocabulary();
};

// --- theme ---
for (const b of el("theme").children) {
  b.onclick = async () => {
    applyTheme(b.dataset.theme);
    await invoke("set_theme", { value: b.dataset.theme });
  };
}

// --- api key ---
el("toggle-key").onclick = () => {
  const input = el("api-key");
  input.type = input.type === "password" ? "text" : "password";
};
el("save-key").onclick = async () => {
  if (PROVIDERS[currentProvider].local) return;
  const key = el("api-key").value.trim();
  if (!key) { setKeyFeedback("Enter a key", "err"); return; }
  setKeyFeedback("Checking…", "");
  el("save-key").disabled = true;
  try {
    await invoke("save_provider_key", { provider: currentProvider, key });
    keyStatus[currentProvider] = true;
    setKeyFeedback("Saved", "ok");
    el("api-key").value = "";
    el("api-key").placeholder = "••••••••••••••••";
  } catch (msg) {
    setKeyFeedback(String(msg), "err");
  } finally {
    el("save-key").disabled = false;
  }
};

// --- microphone ---
el("mic").onchange = async () => {
  const value = el("mic").value;
  await invoke("set_microphone", { value: value || null });
  el("status-text").textContent = "Microphone updated";
};

// --- pre-roll & post-roll ---
el("preroll").oninput = () => {
  el("preroll-val").textContent = `${el("preroll").value} ms`;
};
el("preroll").onchange = async () => {
  const value = parseInt(el("preroll").value, 10);
  await invoke("set_preroll_ms", { value });
  el("status-text").textContent = "Pre-roll buffer updated";
};

el("postroll").oninput = () => {
  el("postroll-val").textContent = `${el("postroll").value} ms`;
};
el("postroll").onchange = async () => {
  const value = parseInt(el("postroll").value, 10);
  await invoke("set_postroll_ms", { value });
  el("status-text").textContent = "Post-roll buffer updated";
};

// The window is hidden rather than destroyed when closed, so the webview is
// only ever loaded once. Re-read on every open.
listen("settings-shown", async ({ payload }) => {
  stopPhononPolling(); // load() restarts it fresh if Phonon is selected
  await load();
  // Phonon has no key box, so there is nothing to focus or ask for.
  if (payload && !PROVIDERS[currentProvider].local) {
    const input = el("api-key");
    input.value = "";
    input.type = "password";
    input.focus();
    const message = keyStatus[currentProvider]
      ? PROVIDERS[currentProvider].rejected
      : `Add a ${currentProvider === "gemini" ? "Google" : "Groq"} key to start dictating`;
    setKeyFeedback(message, "err");
  }
});

// The engine can change microphone underneath an already-open window.
listen("mic-changed", () => refreshMic());

load();
