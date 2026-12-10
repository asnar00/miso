// miso's interface: project tabs, the selected project's terminal, its browser tabs.
// misod (the session daemon) owns the projects, tabs and terminals; this page talks to
// it over a WebSocket (design/misod.md) and renders its state. The browser pages are
// separate Chromium webviews owned by the app, which positions them over #browser;
// this page tells the app which tabs exist, which one shows and where #browser is,
// and forwards the pages' events to misod.

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = (id) => document.getElementById(id);

let state = null;
const terms = {}; // project name -> { term, fit, el, ready }
let newTabMode = false;
let pendingProject = null; // name of a project being added from the popup
let popupFor = null; // null: the popup adds a project; a name: it edits that project's command
const lastStatus = {}; // project name -> its status in the previous state
// project name -> { kind: "ask" | "done", from }: an alert Ash hasn't seen yet (the tab
// flashes until Ash goes to the project; `from` keeps the flash in step across renders)
const alerts = {};
// projects whose question Ash has seen (visited while waiting): no ? until the status changes
const seenAsk = new Set();

// ------------------------------------------------------------------ punycode
// URLs are shown with Unicode hostnames (nøøb.org, not xn--nb-lkaa.org); the real
// ASCII URL is what's stored and navigated.
function punyDecode(label) {
  const base = 36, tMin = 1, tMax = 26, skew = 38, damp = 700;
  const out = [];
  let i = 0, n = 128, bias = 72;
  const d = label.lastIndexOf("-");
  for (let j = 0; j < Math.max(d, 0); j++) out.push(label.charCodeAt(j));
  for (let idx = d > 0 ? d + 1 : 0; idx < label.length; ) {
    const oldi = i;
    for (let w = 1, k = base; ; k += base) {
      const c = label.charCodeAt(idx++);
      const digit = c - 48 < 10 ? c - 22 : c - 65 < 26 ? c - 65 : c - 97 < 26 ? c - 97 : base;
      if (digit >= base || idx > label.length) throw new Error("bad punycode");
      i += digit * w;
      const t = k <= bias ? tMin : k >= bias + tMax ? tMax : k - bias;
      if (digit < t) break;
      w *= base - t;
    }
    const len = out.length + 1;
    let delta = oldi === 0 ? Math.floor((i - oldi) / damp) : (i - oldi) >> 1;
    delta += Math.floor(delta / len);
    let k = 0;
    for (; delta > ((base - tMin) * tMax) >> 1; k += base) delta = Math.floor(delta / (base - tMin));
    bias = Math.floor(k + ((base - tMin + 1) * delta) / (delta + skew));
    n += Math.floor(i / len);
    i %= len;
    out.splice(i++, 0, n);
  }
  return String.fromCodePoint(...out);
}
function prettyHost(host) {
  return host.split(".").map((l) => {
    if (!l.toLowerCase().startsWith("xn--")) return l;
    try { return punyDecode(l.slice(4)); } catch { return l; }
  }).join(".");
}
function prettyUrl(url) {
  return url.replace(/^([a-z][a-z0-9+.-]*:\/\/)([^/?#:]+)/i, (_, scheme, host) => scheme + prettyHost(host));
}

const b64 = (s) => Uint8Array.from(atob(s), (c) => c.charCodeAt(0));
const current = () => state && state.projects.find((p) => p.name === state.active);

// ------------------------------------------------------------------ misod

let ws = null;
let retry = 250;
let offlineTimer = null;

function send(msg) {
  if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(msg));
}

async function connect() {
  // asked each time: misod may have been restarted
  const cfg = await invoke("config");
  ws = new WebSocket(`ws://127.0.0.1:${cfg.port}/ws?token=${encodeURIComponent(cfg.token)}`);
  ws.onopen = () => {
    retry = 250;
    clearTimeout(offlineTimer);
    offlineTimer = null;
    $("offline").hidden = true;
    // terminals are attached per connection: reattach (and replay) the ones we have
    for (const [name, t] of Object.entries(terms)) {
      t.ready = false;
      send({ t: "pty_open", project: name, cols: t.term.cols, rows: t.term.rows });
    }
  };
  ws.onmessage = (e) => onMessage(JSON.parse(e.data));
  ws.onclose = () => {
    ws = null;
    // only say so if it lasts
    if (!offlineTimer) offlineTimer = setTimeout(() => ($("offline").hidden = false), 1500);
    setTimeout(connect, retry);
    retry = Math.min(retry * 2, 5000);
  };
}

function onMessage(m) {
  if (m.t === "state") {
    noteStatuses(m.state);
    state = m.state;
    if (pendingProject && state.projects.some((p) => p.name === pendingProject)) {
      pendingProject = null;
      closePopup();
    }
    if (typeof noteOpeners === "function") noteOpeners(state);
    render();
  } else if (m.t === "pty") {
    const t = terms[m.project];
    if (t && t.ready) t.term.write(b64(m.data));
  } else if (m.t === "pty_replay") {
    const t = terms[m.project];
    if (!t) return;
    t.term.reset();
    t.term.write(b64(m.data));
    t.ready = true;
    setTimeout(() => goose(m.project), 1500);
  } else if (m.t === "pty_exit") {
    ptyExit(m.project);
  } else if (m.t === "cmd") {
    invoke("webview_action", { id: m.tab, op: m.op, url: m.url ?? null }).catch(() => {});
  } else if (m.t === "error") {
    if ((m.op === "project_add" && pendingProject) || (m.op === "project_set" && popupFor !== null)) {
      pendingProject = null;
      $("popup-error").textContent = m.message;
    } else if (["tab_new", "tab_action", "tab_resume"].includes(m.op)) notice(m.message);
    else console.warn("misod:", m.message);
  }
}

// page events from the webviews, and the window's frame, go to misod
listen("tab-page", (e) => send({ t: "tab_update", ...e.payload }));
let frameTimer = null;
listen("window-frame", (e) => {
  clearTimeout(frameTimer);
  frameTimer = setTimeout(() => send({ t: "set_window", window: e.payload }), 200);
});

// ------------------------------------------------------------------ terminals

function ensureTerm(name) {
  if (terms[name]) return terms[name];
  const el = document.createElement("div");
  el.className = "term";
  $("left").appendChild(el);
  const term = new Terminal({
    fontFamily: 'Menlo, "SF Mono", Consolas, "DejaVu Sans Mono", monospace',
    fontSize: fontSize(), // termx.js
    scrollback: 10000,
    cursorBlink: true,
    // a solid block even when the terminal doesn't have the keyboard (Ash prefers it to
    // xterm's outline)
    cursorInactiveStyle: "block",
    macOptionIsMeta: true,
    theme: { background: "#000000" },
  });
  const fit = new FitAddon.FitAddon();
  term.loadAddon(fit);
  term.open(el);
  const t = { term, fit, el, ready: false };
  terms[name] = t;
  termExtras(name, t); // termx.js: links, find, copy/paste
  term.onData((data) => {
    if (t.ready) send({ t: "pty_write", project: name, data: replaceText(t, data) }); // termx.js
  });
  term.onResize(({ cols, rows }) => send({ t: "pty_resize", project: name, cols, rows }));
  fit.fit();
  send({ t: "pty_open", project: name, cols: term.cols, rows: term.rows });
  return t;
}

function ptyExit(name) {
  const t = terms[name];
  if (!t) return;
  t.term.write("\r\n\x1b[2m[process ended; press Enter to restart]\x1b[0m\r\n");
  t.ready = false;
  const sub = t.term.onData(() => {
    sub.dispose();
    send({ t: "pty_open", project: name, cols: t.term.cols, rows: t.term.rows });
  });
}

// Make the program in a terminal redraw at the terminal's real size: fit, then a
// resize to one row less and back, which reaches it as SIGWINCH even when the size
// hasn't changed. An agent that started at a stale size (before the layout or the font
// was ready, or while its tab was hidden) draws garbled until then. A hidden terminal
// is goosed when it's next shown.
function goose(name) {
  const t = terms[name];
  if (!t || !t.ready) return;
  if (t.el.style.display === "none") {
    t.goose = true;
    return;
  }
  t.goose = false;
  t.fit.fit();
  const { cols, rows } = t.term;
  if (rows < 3) return;
  send({ t: "pty_resize", project: name, cols, rows: rows - 1 });
  setTimeout(() => send({ t: "pty_resize", project: name, cols: t.term.cols, rows: t.term.rows }), 150);
}
document.fonts.ready.then(() => state && showTerm());

function showTerm() {
  const p = current();
  for (const [name, t] of Object.entries(terms)) {
    if (!state.projects.some((x) => x.name === name)) {
      t.term.dispose();
      t.el.remove();
      delete terms[name];
    } else {
      t.el.style.display = p && name === p.name ? "" : "none";
    }
  }
  // the browser tab set has no terminal: its tabs take the whole width
  document.body.classList.toggle("no-term", !!(p && p.browser));
  if (p && !p.browser) {
    const t = ensureTerm(p.name);
    t.fit.fit();
    if (t.goose) goose(p.name);
    if (document.activeElement === document.body) t.term.focus();
  }
}

// ------------------------------------------------------------------ layout

function applySplit(frac) {
  $("left").style.width = `${frac * 100}%`;
}

function reportBounds() {
  const r = $("browser").getBoundingClientRect();
  invoke("set_browser_bounds", { x: r.left, y: r.top, w: r.width, h: r.height });
  syncChat();
}

// The chat view (src-tauri/src/chat.rs): huddle's page showing the agent's conversation,
// over the terminal, for projects Ash has switched to it (⇧⌘M; kept in localStorage).
// The chat view is the default for every project (Ash, 2026-12-10: "switch all miso tabs to the
// new message view"); ⇧⌘M on a project keeps it on the terminal ("0"). Once, the choices made
// before that are cleared, so every project starts in the chat view.
if (!localStorage.getItem("chat-default")) {
  for (const k of Object.keys(localStorage)) if (k.startsWith("chat:")) localStorage.removeItem(k);
  localStorage.setItem("chat-default", "1");
}
const chatOn = (p) => !!p && !p.browser && localStorage.getItem(`chat:${p.name}`) !== "0";
function syncChat() {
  const p = current();
  const on = $("popup").hidden && chatOn(p);
  const r = $("left").getBoundingClientRect();
  invoke("chat_show", { project: on ? p.name : null, x: r.left, y: r.top, w: r.width, h: r.height }).catch((e) => on && notice(`chat view: ${e}`));
  $("chat-toggle").hidden = !p || p.browser || on;
}
function toggleChat() {
  const p = current();
  if (!p || p.browser) return;
  const on = !chatOn(p);
  localStorage.setItem(`chat:${p.name}`, on ? "1" : "0");
  syncChat();
  if (on) setTimeout(() => invoke("chat_action", { project: p.name, op: "focus" }).catch(() => {}), 100);
  else focusTerm();
}
// Text typed in the chat view goes into the agent's terminal as if typed there; more
// than one line goes as a bracketed paste, so its newlines don't send it early.
listen("chat-say", (e) => {
  const { project, text } = e.payload;
  const data = text.includes("\n") ? `\x1b[200~${text}\x1b[201~` : text;
  send({ t: "pty_write", project, data });
  setTimeout(() => send({ t: "pty_write", project, data: "\r" }), 80);
});
// the chat page's own switch (its bottom-left corner)
listen("chat-toggle", () => toggleChat());
listen("chat-reload", (e) => invoke("chat_action", { project: e.payload.project, op: "reload" }).catch(() => {}));

// One webview per live tab in misod's state; only the selected project's selected tab
// shows, and nothing while the popup is open (the page would cover it). Paused and
// held tabs (the GPU rules, design/misod.md) get no webview: closing it is what
// pauses the page, and resuming makes a new one at the tab's url.
const live = (t) => !t.paused && !t.held;
function syncViews() {
  if (!state) return;
  const tabs = state.projects.flatMap((p) => p.tabs.filter(live).map((t) => ({ id: t.id, url: t.url })));
  const p = current();
  const visible = $("popup").hidden && p && p.tabs.some((t) => t.id === p.active_tab && live(t)) ? p.active_tab : null;
  invoke("webviews_sync", { tabs, visible });
}

// The placeholder over the content pane when the selected tab is paused or held.
function renderHold(t) {
  const el = $("gpu-hold");
  el.hidden = !t || live(t);
  if (el.hidden) return;
  const g = state.gpu || {};
  const text = $("gpu-hold-text");
  const code = (s) => `<code>${s}</code>`;
  const esc = (s) => String(s).replace(/[&<>"]/g, (c) => `&#${c.charCodeAt(0)};`);
  let resumable = true;
  if (g.tainted) {
    resumable = false;
    const why = (g.reasons || []).join("; ") || "a GPU recovery";
    text.innerHTML = `GPU-heavy pages are held: the GPU is tainted (${esc(why)}).<br>` +
      `They stay held until the next boot, or until you run ${code("miso gpu clear")}.`;
  } else if (t.held) {
    text.innerHTML = `held since the restart, in case this page crashed the Mac:<br>${esc(prettyUrl(t.url))}<br>click to load it`;
  } else {
    const why = g.holder ? `${esc(g.holder)} has the GPU` : "another GPU-heavy page had the GPU";
    text.innerHTML = `paused: this tab is GPU-heavy and ${why}<br>click to resume` +
      `<br><span class="quiet">(not heavy? right-click its tab to unmark it)</span>`;
  }
  el.classList.toggle("resumable", resumable);
  el.onclick = resumable ? () => send({ t: "tab_resume", id: t.id }) : null;
}

let noticeTimer = null;
function notice(msg) {
  $("notice").textContent = msg;
  $("notice").title = msg;
  $("notice").hidden = false;
  clearTimeout(noticeTimer);
  noticeTimer = setTimeout(() => ($("notice").hidden = true), 8000);
}

new ResizeObserver(() => {
  reportBounds();
  const p = current();
  if (p && terms[p.name]) terms[p.name].fit.fit();
}).observe($("browser"));

// Dragging the divider resizes the terminal and the content pane live. The divider
// captures the pointer, so the drag keeps coming here even over the page.
const split = $("split");
let dragFrac = null;
split.addEventListener("pointerdown", (e) => {
  if (!state) return;
  e.preventDefault();
  split.setPointerCapture(e.pointerId);
  split.classList.add("active");
  dragFrac = state.split;
});
split.addEventListener("pointermove", (e) => {
  if (dragFrac === null) return;
  dragFrac = Math.min(0.9, Math.max(0.1, e.clientX / window.innerWidth));
  applySplit(dragFrac); // the ResizeObserver moves the page and refits the terminal
});
const endDrag = (e) => {
  if (dragFrac === null) return;
  split.releasePointerCapture(e.pointerId);
  split.classList.remove("active");
  state.split = dragFrac;
  send({ t: "set_split", split: dragFrac });
  dragFrac = null;
};
split.addEventListener("pointerup", endDrag);
split.addEventListener("pointercancel", endDrag);

// ------------------------------------------------------------------ tabs

// Animations restart when an element is rebuilt (every render); starting them at a
// negative delay keeps them in phase across renders.
const phase = (el, period, from = 0) => {
  el.style.animationDelay = `${-((performance.now() - from) % period)}ms`;
};

function tabEl({ label, title, active, dot, paused, onSelect, onClose }) {
  const el = document.createElement("div");
  el.className = "tab" + (active ? " active" : "") + (paused ? " paused" : "");
  el.title = title || label;
  if (dot) {
    const d = document.createElement("span");
    d.className = "dot" + (typeof dot === "string" ? " " + dot : "");
    if (dot === "working") phase(d, 900);
    el.appendChild(d);
  }
  const l = document.createElement("span");
  l.className = "label";
  l.textContent = label;
  el.appendChild(l);
  const x = document.createElement("span");
  x.className = "x";
  x.textContent = "×";
  x.addEventListener("click", (e) => {
    e.stopPropagation();
    onClose();
  });
  el.appendChild(x);
  el.addEventListener("click", onSelect);
  return el;
}

// The agent's status (from its Claude Code hook and its terminal's title, progress and
// bell): a turning orange arc while working, a mauve ? while waiting for Ash, a green
// ring when idle, nothing when unknown (no agent).
//
// Alerts: when an agent asks a question (-> waiting) or finishes (working -> idle), its
// tab flashes, mauve or green, until Ash goes to the project (selects it with the window
// in front). Nothing flashes for the project Ash is looking at. Going back to work, or a
// question withdrawn, ends the alert. Once seen, a question's ? goes too (seenAsk).
const seeing = (name, st) => st.active === name && document.hasFocus();
function noteStatuses(next) {
  for (const p of next.projects) {
    const was = lastStatus[p.name];
    // an agent starting (no status before): have it redraw at the right size
    if (was === "unknown" && p.status !== "unknown") setTimeout(() => goose(p.name), 500);
    if (was !== p.status) seenAsk.delete(p.name);
    if (was !== undefined && was !== p.status) {
      const kind = p.status === "waiting" ? "ask" : p.status === "idle" && was === "working" ? "done" : null;
      if (kind && !seeing(p.name, next)) alerts[p.name] = { kind, from: performance.now() };
      else if (!kind) delete alerts[p.name];
    }
    lastStatus[p.name] = p.status;
  }
  if (seeing(next.active, next)) {
    delete alerts[next.active];
    const a = next.projects.find((p) => p.name === next.active);
    if (a && a.status === "waiting") seenAsk.add(a.name);
  }
  for (const name of Object.keys(alerts)) if (!next.projects.some((p) => p.name === name)) delete alerts[name];
}
// coming back to the window counts as seeing the selected project
window.addEventListener("focus", () => {
  if (!state) return;
  const a = current();
  const asked = a && a.status === "waiting" && !seenAsk.has(a.name);
  if (alerts[state.active] || asked) {
    delete alerts[state.active];
    if (asked) seenAsk.add(a.name);
    renderProjects();
  }
});

function renderProjects() {
  if (tabDragging) return;
  const box = $("projects");
  box.replaceChildren();
  // the browser tab set has its own button (i stays the index in state.projects, which
  // project_move takes)
  const web = state.projects.find((p) => p.browser);
  $("web").classList.toggle("active", !!web && web.name === state.active);
  $("web").hidden = !web;
  if (web) $("web").title = `Browser: tabs for anything, no agent (${web.tabs.length} tab${web.tabs.length === 1 ? "" : "s"})`;
  state.projects.forEach((p, i) => {
    if (p.browser) return;
    const active = p.name === state.active;
    // a question Ash has seen shows as idle
    const shown = p.status === "waiting" && seenAsk.has(p.name) ? "idle" : p.status;
    const dot = ["working", "waiting", "idle"].includes(shown) ? shown : null;
    const el = tabEl({
      label: p.name,
      title: `${p.host ? p.host + ":" : ""}${p.path}\n${p.command ? "runs: " + p.command : "no command"}` +
        `${state.gpu && state.gpu.holder === p.name ? "\nhas the GPU (its GPU-heavy tabs are live)" : ""}` +
        `${dot ? "\nagent: " + p.status : ""}\n(right-click to change the command)`,
      active,
      dot,
      onSelect: () => send({ t: "project_select", name: p.name }),
      onClose: () => {
        if (confirm(`Close ${p.name}? Its terminal will be ended.`)) send({ t: "project_close", name: p.name });
      },
    });
    const alert = alerts[p.name];
    if (alert) {
      el.classList.add("alert-" + alert.kind);
      phase(el, 1200, alert.from);
    }
    el.addEventListener("contextmenu", (e) => {
      e.preventDefault();
      openPopup(el, p.name);
    });
    draggableTab(el, PROJECT_DRAG, p.name, (name) => send({ t: "project_move", name, to: i }));
    box.appendChild(el);
  });
}

// Tabs are reordered by dragging one onto another: it takes that one's place. Project
// and content tabs drag as different kinds, so neither can be dropped on the other.
const PROJECT_DRAG = "application/x-miso-project";
const TAB_DRAG = "application/x-miso-tab";
// While a tab is dragged the tab bars aren't rebuilt (a page's title or an agent's status
// changing would drop the dragged element and end the drag).
let tabDragging = false;
function draggableTab(el, kind, value, onDrop) {
  el.draggable = true;
  el.addEventListener("dragstart", (e) => {
    e.dataTransfer.setData(kind, String(value));
    e.dataTransfer.effectAllowed = "move";
    el.classList.add("dragging");
    tabDragging = true;
  });
  el.addEventListener("dragend", () => {
    el.classList.remove("dragging");
    tabDragging = false;
    if (state) render();
  });
  el.addEventListener("dragover", (e) => {
    if (!e.dataTransfer.types.includes(kind)) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = "move";
  });
  el.addEventListener("drop", (e) => {
    const v = e.dataTransfer.getData(kind);
    if (!v) return;
    e.preventDefault();
    onDrop(v);
  });
}

function renderTabs() {
  if (tabDragging) return;
  const p = current();
  const list = $("tab-list");
  list.replaceChildren();
  const tabs = p ? p.tabs : [];
  tabs.forEach((t, i) => {
    const el = tabEl({
      label: t.title || prettyUrl(t.url).replace(/^https?:\/\//, ""),
      title: prettyUrl(t.url) + (t.heavy ? "\nGPU-heavy (right-click: not heavy)" : "\n(right-click: mark GPU-heavy)"),
      active: t.id === p.active_tab,
      dot: t.loading,
      paused: !live(t),
      onSelect: () => send({ t: "tab_select", project: p.name, id: t.id }),
      onClose: () => send({ t: "tab_close", project: p.name, id: t.id }),
    });
    draggableTab(el, TAB_DRAG, t.id, (id) => send({ t: "tab_move", project: p.name, id: Number(id), to: i }));
    // GPU-heavy tabs (the GPU rules, design/misod.md) carry a mark; right-click toggles it
    if (t.heavy) el.classList.add("heavy");
    el.addEventListener("contextmenu", (e) => {
      e.preventDefault();
      send({ t: "tab_set", id: t.id, heavy: !t.heavy });
    });
    list.appendChild(el);
  });
  $("empty").style.display = tabs.length ? "none" : "";
  for (const b of ["back", "forward", "reload"]) $(b).classList.toggle("nav-btn-hidden", !tabs.length);
  const active = p && tabs.find((t) => t.id === p.active_tab);
  renderHold(active);
  if (document.activeElement !== $("url")) $("url").value = active ? prettyUrl(active.url) : "";
}

function render() {
  if (dragFrac === null) applySplit(state.split);
  renderProjects();
  renderTabs();
  showTerm();
  syncViews();
  reportBounds();
  afterRender(); // termx.js: font size, find bar, focus
}

// ------------------------------------------------------------------ controls

const activeTab = () => {
  const p = current();
  return p && p.tabs.find((t) => t.id === p.active_tab);
};
const tabAction = (op) => {
  const t = activeTab();
  if (t) send({ t: "tab_action", id: t.id, op });
};

$("url").addEventListener("keydown", (e) => {
  if (e.key === "Escape") {
    newTabMode = false;
    renderTabs();
    focusTerm();
  }
  if (e.key !== "Enter" || !$("url").value.trim()) return;
  const p = current();
  if (!p) return;
  const t = activeTab();
  const url = $("url").value;
  if (t && !newTabMode) send({ t: "tab_action", id: t.id, op: "navigate", url });
  else send({ t: "tab_new", project: p.name, url });
  newTabMode = false;
  focusTerm();
});
$("url").addEventListener("focus", () => $("url").select());

function newTab() {
  newTabMode = true;
  $("url").value = "";
  $("url").focus();
}
$("add-tab").addEventListener("click", newTab);
$("chat-toggle").addEventListener("click", () => toggleChat());
$("web").addEventListener("click", () => {
  const web = state && state.projects.find((p) => p.browser);
  if (web) selectProject(web); // keys.js
});
for (const op of ["back", "forward", "reload"]) $(op).addEventListener("click", () => tabAction(op));

// "+" opens a small popup: a project name (~/projects/<name>), a path, or host:name.
// Right-clicking a project's tab opens it for that project's command (what its terminal
// runs when it starts; empty for just the shell).
function closePopup() {
  if ($("popup").hidden) return;
  $("popup").hidden = true;
  pendingProject = null;
  popupFor = null;
  syncViews();
  syncChat();
  focusTerm();
}
function openPopup(anchor, project = null) {
  const r = anchor.getBoundingClientRect();
  $("popup").style.left = `${Math.max(4, Math.min(r.left, window.innerWidth - 310))}px`;
  popupFor = project;
  const p = project !== null && state.projects.find((x) => x.name === project);
  $("popup-label").textContent = p ? `${p.name} runs (from its next start):` : "";
  $("project-spec").placeholder = p ? "a command, e.g. claude (empty: just the shell)" : "project name, a path, or host:name";
  $("project-spec").value = p ? p.command || "" : "";
  $("popup-error").textContent = "";
  $("popup").hidden = false;
  syncViews(); // hides the page, which would cover the popup
  syncChat();
  $("project-spec").focus();
  $("project-spec").select();
}
$("add-project").addEventListener("click", () => {
  if (!$("popup").hidden && popupFor === null) return closePopup();
  openPopup($("add-project"));
});
$("project-spec").addEventListener("blur", closePopup);
$("project-spec").addEventListener("keydown", (e) => {
  if (e.key === "Escape") return closePopup();
  if (e.key !== "Enter") return;
  if (popupFor !== null) {
    if (!ws) return ($("popup-error").textContent = "misod isn't answering");
    send({ t: "project_set", name: popupFor, command: $("project-spec").value.trim() });
    return closePopup();
  }
  const spec = $("project-spec").value.trim();
  if (!spec) return;
  // "host:name" or "host:path" is a remote project (e.g. "mini:unseen", "me@box:~/src/x")
  const remote = /^[A-Za-z]:[\\/]/.test(spec) ? null : /^([\w.@-]+):(.+)$/.exec(spec); // not C:\ paths
  const host = remote ? remote[1] : null;
  const rest = remote ? remote[2] : spec;
  const isPath = rest.includes("/") || rest.startsWith("~");
  const name = isPath ? rest.replace(/\/+$/, "").split("/").pop() : rest;
  $("popup-error").textContent = "";
  if (!ws) return ($("popup-error").textContent = "misod isn't answering");
  pendingProject = name;
  send({ t: "project_add", name, path: isPath ? rest : null, host, select: true });
});

// keyboard shortcuts: keys.js

// ------------------------------------------------------------------ start

connect();
