// Terminal extras: links, find, copy/paste, font size and focus. Loaded after main.js
// (uses its state, terms, send, current, $). main.js calls termExtras() for each new
// terminal and afterRender() after each render.

const IS_MAC = /Mac/.test(navigator.platform || navigator.userAgent);
const FONT_DEFAULT = 13;
const fontSize = () => {
  const n = state && state.ui && state.ui.font_size;
  return Number.isFinite(n) ? Math.min(32, Math.max(8, n)) : FONT_DEFAULT;
};

// Links in terminal output (plain URLs and OSC 8 hyperlinks) open as a new content
// tab in that terminal's project.
function openLink(project, uri) {
  if (/^https?:\/\//i.test(uri)) send({ t: "tab_new", project, url: uri });
}

function termExtras(name, t) {
  const term = t.term;
  t.search = new SearchAddon.SearchAddon();
  term.loadAddon(t.search);
  term.loadAddon(new WebLinksAddon.WebLinksAddon((_e, uri) => openLink(name, uri)));
  term.options.linkHandler = { activate: (_e, uri) => openLink(name, uri) };
  // Copy on select, as in iTerm2: whatever is selected with the mouse is copied.
  t.el.addEventListener("mouseup", () => {
    const s = term.getSelection();
    if (s) navigator.clipboard.writeText(s).catch(() => {});
  });
  term.attachCustomKeyEventHandler((e) => {
    // miso's own shortcuts aren't keys for the terminal
    if (shortcutFor(e)) return false;
    // Linux/Windows: Ctrl+Shift+C / Ctrl+Shift+V copy and paste (Ctrl+C is ^C).
    // On macOS ⌘C/⌘V come through the Edit menu as copy and paste events.
    if (!IS_MAC && e.type === "keydown" && e.ctrlKey && e.shiftKey) {
      if (e.code === "KeyC") {
        const s = term.getSelection();
        if (s) navigator.clipboard.writeText(s).catch(() => {});
        return false;
      }
      if (e.code === "KeyV") {
        navigator.clipboard.readText().then((s) => term.paste(s)).catch(() => {});
        return false;
      }
    }
    return true;
  });
}

// Give the keyboard to the selected project's terminal (and the interface's webview
// to the keyboard, in case a page had it).
function focusTerm() {
  const p = current();
  const t = p && terms[p.name];
  if (!t) return;
  invoke("focus_view", { id: null }).catch(() => {});
  t.term.focus();
}

let focusTermAfterRender = false;
let findProject = null;

function afterRender() {
  const n = fontSize();
  for (const t of Object.values(terms)) {
    if (t.term.options.fontSize !== n) {
      t.term.options.fontSize = n;
      t.fit.fit();
    }
  }
  if (findProject && (!current() || current().name !== findProject)) closeFind(false);
  if (focusTermAfterRender) {
    focusTermAfterRender = false;
    focusTerm();
  }
}

function setFontSize(n) {
  n = Math.min(32, Math.max(8, n));
  if (!state || n === fontSize()) return;
  state.ui = { ...(state.ui || {}), font_size: n }; // show it now; misod confirms
  afterRender();
  send({ t: "set_ui", ui: { font_size: n } });
}

// ------------------------------------------------------------------ find bar

const findBar = document.createElement("div");
findBar.id = "find";
findBar.hidden = true;
const findInput = document.createElement("input");
findInput.placeholder = "find";
findInput.spellcheck = false;
findInput.autocomplete = "off";
findBar.appendChild(findInput);
$("left").appendChild(findBar);

function openFind() {
  const p = current();
  if (!p || !terms[p.name]) return;
  findProject = p.name;
  findBar.hidden = false;
  invoke("focus_view", { id: null }).catch(() => {});
  findInput.focus();
  findInput.select();
}

function closeFind(refocus = true) {
  if (findBar.hidden) return;
  findBar.hidden = true;
  findBar.classList.remove("miss");
  const t = terms[findProject];
  findProject = null;
  if (t) t.search.clearDecorations();
  if (refocus) focusTerm();
}

function find(back, incremental = false) {
  const t = terms[findProject];
  if (!t) return;
  const q = findInput.value;
  if (!q) {
    t.term.clearSelection();
    findBar.classList.remove("miss");
    return;
  }
  const found = back ? t.search.findPrevious(q) : t.search.findNext(q, { incremental });
  findBar.classList.toggle("miss", !found);
}

findInput.addEventListener("input", () => find(false, true));
findInput.addEventListener("keydown", (e) => {
  if (e.key === "Escape") {
    e.preventDefault();
    closeFind();
  } else if (e.key === "Enter") {
    e.preventDefault();
    find(e.shiftKey);
  }
});
