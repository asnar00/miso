// miso's interface: project tabs, the selected project's terminal, its browser tabs.
// The browser pages themselves are separate Chromium webviews that the Rust side
// positions over #browser; this page only reports where #browser is.

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = (id) => document.getElementById(id);

let state = null;
const terms = {}; // project name -> { term, fit, el, ready }
let newTabMode = false;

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

// ------------------------------------------------------------------ terminals

function ensureTerm(name) {
  if (terms[name]) return terms[name];
  const el = document.createElement("div");
  el.className = "term";
  $("left").appendChild(el);
  const term = new Terminal({
    fontFamily: 'Menlo, "SF Mono", Consolas, "DejaVu Sans Mono", monospace',
    fontSize: 13,
    scrollback: 10000,
    cursorBlink: true,
    macOptionIsMeta: true,
    theme: { background: "#000000" },
  });
  const fit = new FitAddon.FitAddon();
  term.loadAddon(fit);
  term.open(el);
  const t = { term, fit, el, ready: false };
  terms[name] = t;
  term.onData((data) => invoke("pty_write", { project: name, data }).catch(() => {}));
  term.onResize(({ cols, rows }) => invoke("pty_resize", { project: name, cols, rows }));
  fit.fit();
  invoke("pty_open", { project: name, cols: term.cols, rows: term.rows }).then((sb) => {
    term.write(b64(sb));
    t.ready = true;
  });
  return t;
}

listen("pty", (e) => {
  const t = terms[e.payload.project];
  if (t && t.ready) t.term.write(b64(e.payload.data));
});

listen("pty-exit", (e) => {
  const t = terms[e.payload.project];
  if (!t) return;
  t.term.write("\r\n\x1b[2m[process ended; press Enter to restart]\x1b[0m\r\n");
  t.ready = false;
  const sub = t.term.onData(() => {
    sub.dispose();
    t.term.reset();
    invoke("pty_open", { project: e.payload.project, cols: t.term.cols, rows: t.term.rows }).then((sb) => {
      t.term.write(b64(sb));
      t.ready = true;
    });
  });
});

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
  if (p) {
    const t = ensureTerm(p.name);
    t.fit.fit();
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
  invoke("set_split", { split: dragFrac });
  dragFrac = null;
};
split.addEventListener("pointerup", endDrag);
split.addEventListener("pointercancel", endDrag);

// ------------------------------------------------------------------ tabs

function tabEl({ label, title, active, dot, onSelect, onClose }) {
  const el = document.createElement("div");
  el.className = "tab" + (active ? " active" : "");
  el.title = title || label;
  if (dot) {
    const d = document.createElement("span");
    d.className = "dot";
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

function renderProjects() {
  const box = $("projects");
  box.replaceChildren();
  state.projects.forEach((p, i) => {
    const el = tabEl({
      label: p.name,
      title: p.path,
      active: p.name === state.active,
      onSelect: () => invoke("project_select", { name: p.name }),
      onClose: () => {
        if (confirm(`Close ${p.name}? Its terminal will be ended.`)) invoke("project_close", { name: p.name });
      },
    });
    el.draggable = true;
    el.addEventListener("dragstart", (e) => {
      e.dataTransfer.setData("text/plain", p.name);
      el.classList.add("dragging");
    });
    el.addEventListener("dragend", () => el.classList.remove("dragging"));
    el.addEventListener("dragover", (e) => e.preventDefault());
    el.addEventListener("drop", (e) => {
      e.preventDefault();
      invoke("project_move", { name: e.dataTransfer.getData("text/plain"), to: i });
    });
    box.appendChild(el);
  });
}

function renderTabs() {
  const p = current();
  const list = $("tab-list");
  list.replaceChildren();
  const tabs = p ? p.tabs : [];
  for (const t of tabs) {
    list.appendChild(
      tabEl({
        label: t.title || prettyUrl(t.url).replace(/^https?:\/\//, ""),
        title: prettyUrl(t.url),
        active: t.id === p.active_tab,
        dot: t.loading,
        onSelect: () => invoke("tab_activate", { project: p.name, id: t.id }),
        onClose: () => invoke("tab_remove", { project: p.name, id: t.id }),
      })
    );
  }
  $("empty").style.display = tabs.length ? "none" : "";
  for (const b of ["back", "reload"]) $(b).classList.toggle("nav-btn-hidden", !tabs.length);
  const active = tabs.find((t) => t.id === p.active_tab);
  if (document.activeElement !== $("url")) $("url").value = active ? prettyUrl(active.url) : "";
}

function render() {
  applySplit(state.split);
  renderProjects();
  renderTabs();
  showTerm();
  reportBounds();
}

// ------------------------------------------------------------------ controls

const activeTab = () => {
  const p = current();
  return p && p.tabs.find((t) => t.id === p.active_tab);
};

$("url").addEventListener("keydown", (e) => {
  if (e.key === "Escape") {
    newTabMode = false;
    $("url").blur();
    renderTabs();
  }
  if (e.key !== "Enter" || !$("url").value.trim()) return;
  const p = current();
  const t = activeTab();
  const url = $("url").value;
  if (t && !newTabMode) invoke("tab_go", { id: t.id, url });
  else invoke("tab_new", { project: p.name, url });
  newTabMode = false;
  $("url").blur();
});
$("url").addEventListener("focus", () => $("url").select());

function newTab() {
  newTabMode = true;
  $("url").value = "";
  $("url").focus();
}
$("add-tab").addEventListener("click", newTab);
for (const action of ["back", "reload"]) {
  $(action).addEventListener("click", () => {
    const t = activeTab();
    if (t) invoke("tab_history", { id: t.id, action });
  });
}

// "+" opens a small popup: a project name (~/projects/<name>) or a path.
function closePopup() {
  if ($("popup").hidden) return;
  $("popup").hidden = true;
  invoke("set_browser_hidden", { hidden: false });
}
$("add-project").addEventListener("click", () => {
  if (!$("popup").hidden) return closePopup();
  const r = $("add-project").getBoundingClientRect();
  $("popup").style.left = `${Math.min(r.left, window.innerWidth - 310)}px`;
  $("popup").hidden = false;
  $("popup-error").textContent = $("project-spec").value = "";
  invoke("set_browser_hidden", { hidden: true }); // the page would cover the popup
  $("project-spec").focus();
});
$("project-spec").addEventListener("blur", closePopup);
$("project-spec").addEventListener("keydown", (e) => {
  if (e.key === "Escape") return closePopup();
  if (e.key !== "Enter") return;
  const spec = $("project-spec").value.trim();
  if (!spec) return;
  const isPath = spec.includes("/") || spec.startsWith("~");
  const name = isPath ? spec.replace(/\/+$/, "").split("/").pop() : spec;
  invoke("project_add", { name, path: isPath ? spec : null, command: null })
    .then(closePopup)
    .catch((err) => ($("popup-error").textContent = err));
});

window.addEventListener("keydown", (e) => {
  const mod = e.metaKey || e.ctrlKey;
  if (mod && e.key === "t") { e.preventDefault(); newTab(); }
  if (mod && e.key === "l") { e.preventDefault(); newTabMode = false; $("url").focus(); }
  const t = activeTab();
  const act = (a) => { e.preventDefault(); if (t) invoke("tab_history", { id: t.id, action: a }); };
  if (mod && e.key === "[") act("back");
  if (mod && e.key === "]") act("forward");
  if (mod && e.key === "r") act("reload");
  if (mod && e.altKey && (e.key === "i" || e.code === "KeyI")) act("devtools");
});

// ------------------------------------------------------------------ start

listen("state", (e) => {
  state = e.payload;
  render();
});
invoke("get_state").then((s) => {
  state = s;
  render();
});
