const { invoke } = window.__TAURI__.core;
const { getCurrentWindow } = window.__TAURI__.window;
const { listen } = window.__TAURI__.event;
const { getVersion } = window.__TAURI__.app;

const win = getCurrentWindow();
document.getElementById("min").onclick = () => win.minimize();
document.getElementById("close").onclick = () => win.hide();

const el = (id) => document.getElementById(id);
let vocabularyWords = [];
let currentProvider = "groq";
let providerModels = { groq: "whisper-large-v3-turbo", gemini: "gemini-3.5-transcribe-live" };
let keyStatus = { groq: false, gemini: false };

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

// Same rule as gemini::is_live_model: the model name decides the mode, so a
// model typed by hand below also shows the right button as selected.
const isLiveModel = (model) => model.toLowerCase().includes("-live");

function paintGeminiMode() {
  const live = isLiveModel(providerModels.gemini);
  el("gemini-mode-row").hidden = currentProvider !== "gemini";
  for (const button of el("gemini-mode").children) {
    button.classList.toggle("active", isLiveModel(button.dataset.model) === live);
  }
  el("gemini-mode-desc").textContent = live
    ? "Streams your voice while you speak"
    : "Sends the whole recording once you let go";
}

// One saved setting, two meanings: Gemini gets mode "smart" in the same
// request, Groq gets a separate cleanup pass.
function paintFormatterText() {
  const gemini = currentProvider === "gemini";
  el("formatter-label").textContent = gemini ? "Smart mode" : "AI formatting";
  el("formatter-desc").textContent = gemini
    ? "Applies spoken corrections, removes filler words and formats text. Needs Casual mode off"
    : "Cleans punctuation and paragraph breaks";
}

function paintProviderSettings() {
  paintGeminiMode();
  paintFormatterText();
  for (const button of el("provider").children) {
    button.classList.toggle("active", button.dataset.provider === currentProvider);
  }
  const meta = PROVIDERS[currentProvider];
  el("api-key-label").textContent = meta.keyLabel;
  el("model-label").textContent = meta.modelLabel;
  el("provider-model").value = providerModels[currentProvider];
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
  el("vocab-note").textContent = vocabularyWords.length > 50
    ? "Whisper reads only about the last 150 words"
    : "";
}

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

  await refreshDictations();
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
  };
}

async function saveProviderModel() {
  const input = el("provider-model");
  await invoke("set_provider_model", {
    provider: currentProvider,
    value: input.value.trim(),
  });
  const cfg = await invoke("get_settings");
  providerModels = { groq: cfg.groq_model, gemini: cfg.gemini_model };
  input.value = providerModels[currentProvider];
  paintGeminiMode();
  el("status-text").textContent = "Transcription model updated";
}
for (const button of el("gemini-mode").children) {
  button.onclick = async () => {
    if (button.classList.contains("active")) return;
    el("provider-model").value = button.dataset.model;
    await saveProviderModel();
  };
}
el("provider-model").onchange = saveProviderModel;
el("provider-model").onkeydown = (event) => {
  if (event.key === "Enter") el("provider-model").blur();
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

// --- recent dictations ---
// Rows above this total are highlighted (approved design).
const SLOW_TOTAL_MS = 1500;
const OUTCOMES = {
  pasted: "Pasted",
  error: "Error",
  nothing_heard: "Nothing heard",
  empty_result: "Empty result",
  paste_failed: "Paste failed",
};
const PROVIDER_NAMES = { gemini: "Google Gemini", groq: "Groq Whisper" };
const MODE_NAMES = { raw: "Raw", casual: "Casual", ai: "AI formatting" };
let dictations = [];
// null = follow the newest dictation as new ones arrive.
let selectedDictationId = null;

const secs = (ms) => `${(ms / 1000).toFixed(2)} s`;
const clock = (unixMs) => new Date(unixMs).toLocaleTimeString([], {
  hour: "2-digit", minute: "2-digit", second: "2-digit",
});
const isSlow = (d) => d.steps.total_ms > SLOW_TOTAL_MS;

function node(tag, className, text) {
  const n = document.createElement(tag);
  if (className) n.className = className;
  if (text !== undefined) n.textContent = text;
  return n;
}

function stepRow(box, label, ms, scaleMs, barClass, aside) {
  const name = node("div", "step-label", label);
  if (aside) {
    name.appendChild(document.createTextNode(" "));
    name.appendChild(node("span", "aside", aside));
  }
  const bar = node("div", `bar ${barClass || ""}`);
  const fill = node("div", "fill");
  const share = ms == null || scaleMs <= 0 ? 0 : Math.min(1, ms / scaleMs);
  fill.style.width = `${(share * 100).toFixed(1)}%`;
  bar.appendChild(fill);
  const val = node("div", ms == null ? "step-val none" : "step-val", ms == null ? "—" : secs(ms));
  if (barClass && barClass.includes("total")) box.appendChild(node("div", "step-rule"));
  box.append(name, bar, val);
}

function stepNote(box, text, warn) {
  box.appendChild(node("div", warn ? "step-note warn" : "step-note", text));
}

function geminiNotes(box, gemini) {
  stepNote(box, gemini.connect_ms == null
    ? "Connection: already open"
    : `Connection: opened at release: ${secs(gemini.connect_ms)}`, gemini.connect_ms != null);
  const retry = gemini.retry;
  if (!retry) {
    stepNote(box, "Retry: none");
    return;
  }
  const took = retry.retry_ms == null ? "" : ` · the retry took ${secs(retry.retry_ms)}`;
  stepNote(box, retry.reason === "stalled"
    ? `Retry: Google went quiet — retried after ${secs(retry.silence_ms)}${took}`
    : `Retry: connection dropped — retried${took}`, true);
}

function renderDictationDetail(d, isNewest) {
  el("dict-title").textContent = isNewest ? "Last dictation" : "Earlier dictation";

  const meta = el("dict-meta");
  meta.replaceChildren();
  const bad = d.outcome !== "pasted";
  const outcome = node("span", bad ? "outcome bad" : "outcome", OUTCOMES[d.outcome] || d.outcome);
  meta.appendChild(document.createTextNode(`${clock(d.at_unix_ms)} · `));
  meta.appendChild(outcome);
  if (d.error) meta.appendChild(document.createTextNode(` (${d.error})`));
  const smart = d.provider === "gemini" && d.mode === "ai";
  const parts = [
    PROVIDER_NAMES[d.provider] || d.provider,
    smart ? "Smart mode" : MODE_NAMES[d.mode] || d.mode,
  ];
  if (d.words) parts.push(`${d.words} word${d.words === 1 ? "" : "s"}`);
  meta.appendChild(document.createTextNode(` · ${parts.join(" · ")}`));

  const text = el("dict-text");
  text.textContent = d.text;
  text.hidden = !d.text;
  text.classList.remove("expanded");

  const box = el("dict-steps");
  box.replaceChildren();
  const s = d.steps;
  const scale = s.total_ms;
  stepRow(box, "Speaking", d.speak_ms, scale, "speaking", "not in total");
  stepRow(box, "Post-roll", s.postroll_ms, scale);
  stepRow(box, "Transcription", s.transcribe_ms, scale);
  if (d.gemini) geminiNotes(box, d.gemini);
  stepRow(box, "Formatting", s.format_ms, scale);
  stepRow(box, "Paste", s.paste_ms, scale);
  stepRow(box, "Total", s.total_ms, scale, isSlow(d) ? "total slow" : "total");
}

function renderDictationList() {
  const list = el("dict-list");
  list.replaceChildren();
  const header = node("div", "dict-row header");
  header.append(
    node("div", "", "Time"),
    node("div", "num", "Speaking"),
    node("div", "num", "Total"),
    node("div", "", "Outcome"),
    node("div", "", ""),
  );
  list.appendChild(header);
  for (const d of dictations) {
    const row = node("div", "dict-row");
    row.classList.toggle("slow", isSlow(d));
    row.classList.toggle("selected", d.id === shownDictation().id);
    row.append(
      node("div", "", clock(d.at_unix_ms)),
      node("div", "num", secs(d.speak_ms)),
      node("div", "num total", secs(d.steps.total_ms)),
      node("div", "", OUTCOMES[d.outcome] || d.outcome),
      node("div", "retry", d.gemini && d.gemini.retry ? "retried" : ""),
    );
    row.onclick = () => {
      selectedDictationId = d.id === dictations[0].id ? null : d.id;
      renderDictations();
    };
    list.appendChild(row);
  }
}

function shownDictation() {
  return dictations.find((d) => d.id === selectedDictationId) || dictations[0];
}

function renderDictations() {
  const empty = dictations.length === 0;
  el("dict-empty").hidden = !empty;
  el("dict-card").hidden = empty;
  el("dict-list").hidden = empty;
  if (empty) return;
  const shown = shownDictation();
  if (shown.id !== selectedDictationId) selectedDictationId = null;
  renderDictationDetail(shown, shown.id === dictations[0].id);
  renderDictationList();
}

async function refreshDictations() {
  dictations = await invoke("get_dictation_history");
  renderDictations();
}

el("dict-text").onclick = () => el("dict-text").classList.toggle("expanded");

// The window is hidden rather than destroyed when closed, so the webview is
// only ever loaded once. Re-read on every open.
listen("settings-shown", async ({ payload }) => {
  await load();
  if (payload) {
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

// A dictation finished: refresh the panel while the window is open.
listen("dictation-recorded", () => refreshDictations());

// The footer shows the version of the build that is actually running.
getVersion().then((version) => {
  el("app-version").textContent = `v${version}`;
});

load();
