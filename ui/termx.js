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
// tab in that terminal's project. Not when the click ended a drag that selected
// text (to copy part of a URL).
function openLink(project, term, uri) {
  if (term.hasSelection()) return;
  if (/^https?:\/\//i.test(uri)) send({ t: "tab_new", project, url: uri });
}

// URLs whose host isn't plain ASCII (https://huddle.nøøb.org/...; Ash wants nøøb, never
// its punycode, wherever people read). The web-links addon drops these: it checks that
// the text starts with new URL(text).host, which is the punycode form. Links within one
// terminal row; columns come from the row's cells, so wide characters before a link
// don't shift it.
const IDN_URL = /https?:\/\/[^\s/?#"'<>`]*[^\x00-\x7f][^\s/?#"'<>`]*(?:[/?#][^\s"'<>`]*[^\s"':,.!?{}|\\^~\[\]`()<>])?/gi;
function idnLinks(term, open) {
  return {
    provideLinks(y, callback) {
      const line = term.buffer.active.getLine(y - 1);
      if (!line) return callback(undefined);
      let text = "";
      const col = []; // col[i]: the cell column of text[i]
      for (let x = 0; x < line.length; x++) {
        const ch = line.getCell(x)?.getChars() ?? "";
        if (!ch) continue; // the second half of a wide character
        for (let k = 0; k < ch.length; k++) col.push(x);
        text += ch;
      }
      const links = [];
      for (const m of text.matchAll(IDN_URL)) {
        const uri = m[0];
        try { new URL(uri); } catch { continue; }
        const a = m.index, b = m.index + uri.length - 1;
        links.push({
          text: uri,
          range: { start: { x: col[a] + 1, y }, end: { x: col[b] + 1, y } },
          activate: () => open(uri),
        });
      }
      callback(links.length ? links : undefined);
    },
  };
}

function termExtras(name, t) {
  const term = t.term;
  t.search = new SearchAddon.SearchAddon();
  term.loadAddon(t.search);
  term.loadAddon(new WebLinksAddon.WebLinksAddon((_e, uri) => openLink(name, term, uri)));
  term.registerLinkProvider(idnLinks(term, (uri) => openLink(name, term, uri)));
  term.options.linkHandler = { activate: (_e, uri) => openLink(name, term, uri) };
  // Copy on select, as in iTerm2: whatever is selected with the mouse is copied.
  t.el.addEventListener("mouseup", () => {
    const s = term.getSelection();
    if (s) navigator.clipboard.writeText(s).catch(() => {});
  });
  term.attachCustomKeyEventHandler((e) => {
    // miso's own shortcuts aren't keys for the terminal
    if (shortcutFor(e)) return false;
    // xterm.js sends a plain CR for Ctrl+Enter and Shift+Enter, so claude can't tell
    // them from Enter. Ctrl+Enter is claude's "send now" (a queued message goes on at
    // once): it goes as that action's other default key, the chord Ctrl+X Ctrl+S, plain
    // control characters any claude reads (its CSI u form, ESC [13;5u, stopped working
    // in claude 2.1.339). Shift+Enter goes as ESC CR (Alt+Enter), a newline in its prompt.
    if (e.key === "Enter" && (e.ctrlKey || e.shiftKey) && !(e.ctrlKey && e.shiftKey) && !e.metaKey && !e.altKey) {
      if (e.type === "keydown") term.input(e.ctrlKey ? "\x18\x13" : "\x1b\r");
      e.preventDefault();
      return false;
    }
    // On macOS ⌘C/⌘V reach xterm through the Edit menu, as copy and paste events.
    // Linux/Windows: Ctrl+Shift+C / Ctrl+Shift+V copy and paste (Ctrl+C is ^C).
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

// Text replacements (macOS Keyboard > Text Replacements, e.g. n00b → nøøb), as macOS
// does them in text fields: typing a space, return, tab or punctuation right after a
// whole word that is a shortcut erases the word (DELs) and types its phrase first.
// Each terminal remembers the word being typed; anything but plain typing and
// backspace (arrows, pastes, control keys) forgets it.
let replacements = new Map();
function loadReplacements() {
  invoke("text_replacements").then((r) => (replacements = new Map(r))).catch(() => {});
}
loadReplacements();
window.addEventListener("focus", loadReplacements); // picks up changes made in Settings

function replaceText(t, data) {
  const word = t.word || "";
  t.word = "";
  if (data === "\x7f") {
    t.word = [...word].slice(0, -1).join("");
    return data;
  }
  // a single typed character (one code point; data from a paste or a key sequence isn't)
  if ([...data].length !== 1 || data < " ") {
    if (data !== "\r" && data !== "\t") return data;
  }
  if (/[\s.,;:!?)\]}"']/.test(data)) {
    const phrase = word && replacements.get(word);
    if (/\S/.test(data)) t.word = ""; // punctuation ends the word too
    if (phrase) return "\x7f".repeat([...word].length) + phrase + data;
    return data;
  }
  t.word = (word + data).slice(-64);
  return data;
}

// Give the keyboard to the selected project's terminal (and the interface's webview
// to the keyboard, in case a page had it).
function focusTerm() {
  const p = current();
  // the browser tab set: its page, or the address bar when it has none
  if (p && p.browser) {
    if (p.active_tab != null) invoke("focus_view", { id: p.active_tab }).catch(() => {});
    else $("url").focus();
    return;
  }
  // a project showing its chat view: the chat's box for typing (chat.rs puts the caret
  // there when its page gets the keyboard); tried again while the view is being made
  if (chatOn(p)) {
    const go = (n) => invoke("chat_action", { project: p.name, op: "focus" }).catch(() => n && setTimeout(() => go(n - 1), 150));
    go(5);
    return;
  }
  const t = p && terms[p.name];
  if (!t) return;
  invoke("focus_view", { id: null }).catch(() => {});
  t.term.focus();
}

let focusTermAfterRender = false;
let findProject = null;

// A new tab's page takes the keyboard when Chromium creates and loads it. If the
// interface had it (you were typing in the terminal or the URL bar), take it back.
let knownTabs = null; // tab ids seen so far (null before the first render)
const refocus = new Map(); // new tab id -> deadline
const keepUiFocus = () => invoke("focus_view", { id: null }).catch(() => {});
listen("tab-page", (e) => {
  const until = refocus.get(e.payload.id);
  if (until === undefined) return;
  if (Date.now() < until) keepUiFocus();
  if (e.payload.loading === false) refocus.delete(e.payload.id);
});

function noticeNewTabs() {
  const ids = state.projects.flatMap((p) => p.tabs.map((t) => t.id));
  const starting = !knownTabs; // at startup every page is new; the terminal gets the keyboard
  const fresh = starting ? ids : ids.filter((id) => !knownTabs.has(id));
  knownTabs = new Set(ids);
  if (!fresh.length || !(starting || document.hasFocus())) return;
  for (const id of fresh) refocus.set(id, Date.now() + 5000);
  setTimeout(keepUiFocus, 100);
}

function afterRender() {
  noticeNewTabs();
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
