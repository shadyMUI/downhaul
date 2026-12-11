// Downhaul window logic. No framework: one list, one event stream.
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const listEl = document.getElementById("list");
const emptyEl = document.getElementById("empty");
const summaryEl = document.getElementById("summary");
const messageEl = document.getElementById("message");
const formEl = document.getElementById("add-form");
const urlEl = document.getElementById("url");
const addButton = document.getElementById("add-button");
const statusEl = document.getElementById("status");
const dotEl = document.getElementById("dot");
const versionEl = document.getElementById("version");
const statActive = document.getElementById("stat-active");
const statSpeed = document.getElementById("stat-speed");
const statDone = document.getElementById("stat-done");
const statTotal = document.getElementById("stat-total");
const qualityEl = document.getElementById("quality");
const qualitySummary = document.getElementById("quality-summary");
const videoChoice = document.getElementById("video-choice");
const audioChoice = document.getElementById("audio-choice");
const audioOnlyEl = document.getElementById("audio-only");
const audioOptions = document.getElementById("audio-options");
const audioFormatEl = document.getElementById("audio-format");
const audioBitrateEl = document.getElementById("audio-bitrate");
const readFormatsButton = document.getElementById("read-formats");
const formatsStatus = document.getElementById("formats-status");

/** id -> task, as the last known state. */
const tasks = new Map();
/** id -> speed in bytes per second, from the last progress event. */
const speeds = new Map();
/** id -> { eta, percent, total } from the last progress event. */
const live = new Map();

const LABELS = {
  queued: "in coda",
  fetching_metadata: "leggo il link",
  downloading: "in corso",
  paused: "in pausa",
  completed: "fatto",
  failed: "errore",
  cancelled: "annullato",
};

const THEME_KEY = "downhaul.theme";

function bytes(value) {
  if (value === null || value === undefined) return "?";
  if (value < 1024) return `${value} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let amount = value / 1024;
  let unit = 0;
  while (amount >= 1024 && unit < units.length - 1) {
    amount /= 1024;
    unit += 1;
  }
  return `${amount.toFixed(1)} ${units[unit]}`;
}

function clock(seconds) {
  if (seconds === null || seconds === undefined) return "--:--";
  const total = Math.max(0, Math.round(seconds));
  const minutes = Math.floor(total / 60);
  return `${String(minutes).padStart(2, "0")}:${String(total % 60).padStart(2, "0")}`;
}

function percentOf(task) {
  if (task.state === "completed") return 100;
  const sample = live.get(task.id);
  if (sample && sample.total === task.total_bytes) return sample.percent;
  if (!task.total_bytes) return 0;
  return Math.min(100, (task.downloaded_bytes / task.total_bytes) * 100);
}

function say(text, isError = false) {
  messageEl.textContent = text;
  messageEl.classList.toggle("error", isError);
}

/* ---------- theme: follow the system, or force one ---------- */

function applyTheme(choice) {
  if (choice === "auto") {
    delete document.documentElement.dataset.theme;
  } else {
    document.documentElement.dataset.theme = choice;
  }
  for (const button of document.querySelectorAll("[data-theme-choice]")) {
    button.classList.toggle("active", button.dataset.themeChoice === choice);
  }
  try {
    localStorage.setItem(THEME_KEY, choice);
  } catch (error) {
    // A blocked storage must not break the window.
  }
}

function initTheme() {
  let choice = "auto";
  try {
    choice = localStorage.getItem(THEME_KEY) || "auto";
  } catch (error) {
    // ignored
  }
  if (!["auto", "light", "dark"].includes(choice)) choice = "auto";
  applyTheme(choice);
  for (const button of document.querySelectorAll("[data-theme-choice]")) {
    button.addEventListener("click", () => applyTheme(button.dataset.themeChoice));
  }
}

/* ---------- list ---------- */

function button(label, onClick, disabled = false) {
  const element = document.createElement("button");
  element.type = "button";
  element.textContent = label;
  element.disabled = disabled;
  element.addEventListener("click", onClick);
  return element;
}

function actionFor(task) {
  const actions = document.createElement("div");
  actions.className = "actions";

  if (task.state === "downloading" || task.state === "queued" || task.state === "fetching_metadata") {
    actions.append(button("Pausa", () => call(() => invoke("pause_download", { id: task.id }))));
    actions.append(button("Annulla", () => call(() => invoke("cancel_download", { id: task.id }))));
  } else if (task.state === "paused" || task.state === "failed") {
    const resume = button("Riprendi", () => call(() => invoke("resume_download", { id: task.id })));
    resume.className = "accent";
    actions.append(resume);
    actions.append(button("Annulla", () => call(() => invoke("cancel_download", { id: task.id }))));
  } else {
    if (task.state === "completed") actions.append(deleteFileButton(task));
    actions.append(button("Rimuovi", () => call(() => invoke("delete_download", { id: task.id, deleteFile: false }))));
  }
  return actions;
}

/** Rows waiting for the second tap of "Elimina file": the list redraws often. */
const armedDeletes = new Set();

/** Deletes the file too. The first tap asks, the second one deletes. */
function deleteFileButton(task) {
  const armed = armedDeletes.has(task.id);
  const element = button(armed ? "Sicuro?" : "Elimina file", () => {
    if (!armedDeletes.has(task.id)) {
      armedDeletes.add(task.id);
      render();
      window.setTimeout(() => {
        if (armedDeletes.delete(task.id)) render();
      }, 3000);
      return;
    }
    armedDeletes.delete(task.id);
    call(() => invoke("delete_download", { id: task.id, deleteFile: true }));
  });
  element.className = "danger";
  return element;
}

async function call(action) {
  try {
    await action();
    await refresh();
  } catch (error) {
    say(String(error), true);
  }
}

function render() {
  const ordered = [...tasks.values()].sort((a, b) => (b.created_at ?? 0) - (a.created_at ?? 0));
  listEl.replaceChildren();
  emptyEl.style.display = ordered.length === 0 ? "block" : "none";

  let active = 0;
  let finished = 0;
  let speedSum = 0;

  for (const task of ordered) {
    const running =
      task.state === "downloading" || task.state === "queued" || task.state === "fetching_metadata";
    if (task.state === "completed") finished += 1;
    if (running) {
      active += 1;
      speedSum += speeds.get(task.id) || 0;
    }

    const item = document.createElement("li");
    item.className = `item ${task.state}`;
    item.dataset.id = task.id;

    const head = document.createElement("div");
    head.className = "item-head";
    const name = document.createElement("span");
    name.className = "name";
    name.textContent = task.file_name || task.url;
    name.title = task.url;
    const badge = document.createElement("span");
    badge.className = `badge ${task.state}`;
    badge.textContent = LABELS[task.state] || task.state;
    head.append(name, badge);

    const bar = document.createElement("div");
    bar.className = "bar";
    const fill = document.createElement("span");
    const percent = percentOf(task);
    fill.style.width = `${percent.toFixed(1)}%`;
    bar.append(fill);

    const meta = document.createElement("div");
    meta.className = "meta";
    const size = task.total_bytes
      ? `${bytes(task.downloaded_bytes)} / ${bytes(task.total_bytes)}`
      : bytes(task.downloaded_bytes);
    const speed = speeds.get(task.id);
    const sample = live.get(task.id);
    meta.append(
      Object.assign(document.createElement("span"), { textContent: `${percent.toFixed(1)}%` }),
      Object.assign(document.createElement("span"), { textContent: size }),
    );
    if (running && speed) {
      meta.append(Object.assign(document.createElement("span"), { textContent: `${bytes(speed)}/s` }));
      meta.append(Object.assign(document.createElement("span"), { textContent: `restano ${clock(sample?.eta)}` }));
    }
    if (task.state === "completed" && task.sha256_actual) {
      meta.append(
        Object.assign(document.createElement("span"), {
          textContent: `sha256 ${task.sha256_actual.slice(0, 12)}…`,
        }),
      );
    }

    item.append(head, bar);

    if (task.error) {
      const error = document.createElement("div");
      error.className = "error";
      error.textContent = task.error;
      item.append(error);
    }

    // One line at the bottom: numbers on the left, buttons on the right.
    const foot = document.createElement("div");
    foot.className = "item-foot";
    foot.append(meta, actionFor(task));
    item.append(foot);
    listEl.append(item);
  }

  statActive.textContent = String(active);
  statSpeed.textContent = active ? `${bytes(speedSum)}/s` : "0 B/s";
  statDone.textContent = String(finished);
  statTotal.textContent = String(ordered.length);

  summaryEl.textContent = ordered.length === 1 ? "1 download" : `${ordered.length} download`;
  statusEl.textContent = active > 0 ? "scarico" : "in attesa";
  dotEl.classList.toggle("live", active > 0);
}

async function refresh() {
  const items = await invoke("list_downloads");
  tasks.clear();
  for (const task of items) tasks.set(task.id, task);
  render();
}

function upsert(task) {
  const previous = tasks.get(task.id) || {};
  tasks.set(task.id, { ...previous, ...task });
}

// A download can start outside this window: the share sheet on Android, or a
// second window. Fetch it when its events arrive.
const syncing = new Set();

async function syncTask(id) {
  if (syncing.has(id)) return;
  syncing.add(id);
  try {
    const task = await invoke("get_download", { id });
    upsert(task);
    render();
  } catch (error) {
    // The task was removed meanwhile.
  } finally {
    syncing.delete(id);
  }
}

function onEvent(event) {
  if (!event.id) return;
  if (!tasks.has(event.id)) {
    syncTask(event.id);
    return;
  }
  switch (event.type) {
    case "state_changed": {
      const task = tasks.get(event.id);
      if (task) {
        const wasReading = task.state === "fetching_metadata";
        task.state = event.state;
        task.error = event.error || null;
        if (event.state === "completed") speeds.delete(event.id);
        // The link is read: the row gets its real file name.
        if (wasReading && event.state !== "fetching_metadata") syncTask(event.id);
      }
      break;
    }
    case "progress": {
      const task = tasks.get(event.id);
      if (task) {
        if (task.state === "queued" || task.state === "fetching_metadata") task.state = "downloading";
        task.downloaded_bytes = event.downloaded_bytes;
        task.total_bytes = event.total_bytes;
        speeds.set(event.id, event.speed_bps);
        live.set(event.id, { percent: event.progress_percent, eta: event.eta_secs, total: event.total_bytes });
      }
      break;
    }
    case "completed": {
      const task = tasks.get(event.id);
      if (task) {
        task.state = "completed";
        task.downloaded_bytes = event.downloaded_bytes;
        // A video job may have reported an estimate while it ran.
        task.total_bytes = event.downloaded_bytes;
        task.output_path = event.path;
        task.sha256_actual = event.sha256;
      }
      speeds.delete(event.id);
      live.delete(event.id);
      break;
    }
    case "failed": {
      const task = tasks.get(event.id);
      if (task) {
        task.state = "failed";
        task.error = event.error;
      }
      speeds.delete(event.id);
      live.delete(event.id);
      break;
    }
    default:
      return;
  }
  render();
}

formEl.addEventListener("submit", async (event) => {
  event.preventDefault();
  const url = urlEl.value.trim();
  if (!url) {
    say("Incolla un link prima.", true);
    return;
  }
  addButton.disabled = true;
  say("Aggiungo…");
  try {
    const task = await invoke("add_download", { url, quality: qualitySpec() });
    upsert(task);
    urlEl.value = "";
    resetFormats();
    say(`Aggiunto: ${task.title || task.file_name}`);
    render();
  } catch (error) {
    say(String(error), true);
  } finally {
    addButton.disabled = false;
  }
});

/* ---------- quality ---------- */

/** Formats read from the last link, per kind. */
const formats = { video: [], audio: [], url: "" };

function option(value, label) {
  const element = document.createElement("option");
  element.value = value;
  element.textContent = label;
  return element;
}

function pick(list, id) {
  return list.find((choice) => choice.id === id) || null;
}

/** What the backend gets: a yt-dlp selector plus the audio options. */
function qualitySpec() {
  const audioOnly = audioOnlyEl.checked;
  if (audioOnly) {
    return {
      selector: audioChoice.value || "ba/b",
      audioOnly: true,
      audioFormat: audioFormatEl.value,
      audioQuality: audioBitrateEl.value,
    };
  }
  const video = pick(formats.video, videoChoice.value);
  const audio = pick(formats.audio, audioChoice.value);
  let selector = "";
  if (video) {
    selector = video.selector;
    if (audio && video.kind === "video") {
      selector = selector.replace(/\+ba$/, `+${audio.id}`);
    }
  } else if (audio) {
    selector = `bv*+${audio.id}/b`;
  }
  return { selector, audioOnly: false, audioFormat: null, audioQuality: null };
}

function qualityText() {
  const spec = qualitySpec();
  if (spec.audioOnly) {
    const bitrate = audioBitrateEl.value.replace("K", " kbps");
    return `Solo audio ${audioFormatEl.value.toUpperCase()}${
      bitrate ? ` · ${bitrate}` : ""
    }`;
  }
  const video = pick(formats.video, videoChoice.value);
  const audio = pick(formats.audio, audioChoice.value);
  if (!video && !audio) return "Massima";
  const parts = [video ? video.label : "video massimo"];
  if (video && video.kind === "video") parts.push(audio ? audio.label : "audio migliore");
  return parts.join(" · ");
}

function refreshQuality() {
  audioOptions.hidden = !audioOnlyEl.checked;
  videoChoice.disabled = audioOnlyEl.checked;
  qualitySummary.textContent = qualityText();
}

/** The link whose formats are being read; a newer link drops the old reply. */
let formatsAsked = "";
let formatsTimer = null;

function resetFormats() {
  window.clearTimeout(formatsTimer);
  formatsAsked = "";
  formats.video = [];
  formats.audio = [];
  formats.url = "";
  videoChoice.replaceChildren(option("", "Massima (qualità reale del video)"));
  audioChoice.replaceChildren(option("", "Migliore disponibile"));
  formatsStatus.textContent = "";
  readFormatsButton.disabled = false;
  refreshQuality();
}

async function readFormats() {
  const url = urlEl.value.trim();
  if (!url) {
    say("Incolla un link prima.", true);
    return;
  }
  window.clearTimeout(formatsTimer);
  formatsAsked = url;
  readFormatsButton.disabled = true;
  formatsStatus.textContent = "Leggo i formati del link…";
  qualitySummary.textContent = "Massima · leggo i formati…";
  try {
    const reply = await invoke("list_formats", { url });
    if (formatsAsked !== url) return;
    formats.video = reply.video || [];
    formats.audio = reply.audio || [];
    formats.url = url;
    videoChoice.replaceChildren(option("", "Massima (qualità reale del video)"));
    for (const choice of formats.video) {
      videoChoice.append(option(choice.id, choice.label));
    }
    audioChoice.replaceChildren(option("", "Migliore disponibile"));
    for (const choice of formats.audio) {
      audioChoice.append(option(choice.id, choice.label));
    }
    formatsStatus.textContent = formats.video.length
      ? `${formats.video.length} formati video, ${formats.audio.length} audio`
      : "Nessun formato separato: uso la qualità massima";
  } catch (error) {
    if (formatsAsked !== url) return;
    const text = String(error);
    formatsStatus.textContent = /video links only/.test(text)
      ? "Link diretto: scarico il file così com'è"
      : text;
  } finally {
    if (formatsAsked === url) {
      readFormatsButton.disabled = false;
      refreshQuality();
    }
  }
}

for (const element of [videoChoice, audioChoice, audioOnlyEl, audioFormatEl, audioBitrateEl]) {
  element.addEventListener("change", refreshQuality);
}
readFormatsButton.addEventListener("click", readFormats);
refreshQuality();
// Read the formats as soon as a link is pasted or typed.
urlEl.addEventListener("input", () => {
  const url = urlEl.value.trim();
  if (url === formatsAsked) return;
  resetFormats();
  if (/^https?:\/\/\S+\.\S+/i.test(url)) {
    formatsTimer = window.setTimeout(readFormats, 400);
  }
});

/* ---------- Android share sheet ---------- */

// A link shared from another app waits on the native side. Take it when the
// window is visible, including when a share brings a running app forward.
let sharedTimer = null;

async function takeSharedLink() {
  if (document.hidden) return;
  try {
    const url = await invoke("take_shared_url");
    if (!url || url === urlEl.value) return;
    urlEl.value = url;
    say("Link condiviso. Aggiungo…");
    formEl.requestSubmit();
  } catch (error) {
    // A desktop build returns nothing here.
  }
}

function watchSharedLinks() {
  if (!/Android/i.test(navigator.userAgent)) return;
  takeSharedLink();
  sharedTimer = window.setInterval(takeSharedLink, 1500);
  document.addEventListener("visibilitychange", takeSharedLink);
  window.addEventListener("focus", takeSharedLink);
  window.addEventListener("pagehide", () => {
    if (sharedTimer) window.clearInterval(sharedTimer);
  });
}

async function start() {
  initTheme();
  if (window.__TAURI__?.app?.getVersion) {
    versionEl.textContent = `v${await window.__TAURI__.app.getVersion()}`;
  }
  try {
    await listen("download-event", (message) => onEvent(message.payload));
    await refresh();
    say("Pronto.");
    watchSharedLinks();
  } catch (error) {
    say(`Non riesco a parlare con il motore: ${error}`, true);
  }
}

start();
