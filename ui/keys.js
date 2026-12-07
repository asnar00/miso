// Keyboard shortcuts. ⌘ on macOS, Ctrl on Linux/Windows:
//   ⌘1–⌘9 project 1–9 · ⌘⇧[ / ⌘⇧] previous/next project
//   ⌃Tab / ⌃⇧Tab next/previous content tab · ⌘W close the content tab
//   ⌘T new tab · ⌘L location · ⌘[ / ⌘] back/forward · ⌘R reload · ⌥⌘I devtools
//   ⌘+ / ⌘- / ⌘0 terminal text size · ⌘F find in the terminal
// On macOS they arrive from the menu bar (src-tauri/src/menu.rs) as `shortcut` events,
// whichever webview has the keyboard; elsewhere from this page's keydown events.
// Loaded after main.js and termx.js.

function shortcutFor(e) {
  if (e.type !== "keydown") return null;
  const mod = IS_MAC ? e.metaKey : e.ctrlKey;
  const c = e.code;
  if (e.ctrlKey && !e.metaKey && !e.altKey && c === "Tab") return e.shiftKey ? "tab-prev" : "tab-next";
  if (!mod) return null;
  if (e.altKey) return c === "KeyI" ? "devtools" : null;
  if (e.shiftKey) {
    if (c === "BracketLeft") return "project-prev";
    if (c === "BracketRight") return "project-next";
    if (c === "Equal") return "font-bigger"; // ⌘+ is ⌘⇧= on most layouts
    return null;
  }
  const digit = /^Digit([0-9])$/.exec(c);
  if (digit) return digit[1] === "0" ? "font-reset" : `project-${digit[1]}`;
  return (
    {
      BracketLeft: "back",
      BracketRight: "forward",
      KeyW: "tab-close",
      KeyT: "tab-new",
      KeyL: "location",
      KeyR: "reload",
      KeyF: "find",
      Equal: "font-bigger",
      Minus: "font-smaller",
    }[c] || null
  );
}

function selectProject(p) {
  if (!p) return;
  focusTermAfterRender = true;
  if (p.name === state.active) afterRender();
  else send({ t: "project_select", name: p.name });
}

function stepProject(d) {
  if (!state || !state.projects.length) return;
  const n = state.projects.length;
  const i = state.projects.findIndex((p) => p.name === state.active);
  selectProject(state.projects[(i + d + n) % n]);
}

function stepTab(d) {
  const p = current();
  if (!p || p.tabs.length < 2) return;
  const i = p.tabs.findIndex((t) => t.id === p.active_tab);
  const next = p.tabs[(i + d + p.tabs.length) % p.tabs.length];
  // a page had the keyboard: the next page gets it (once it's showing)
  const pageHadFocus = !document.hasFocus();
  send({ t: "tab_select", project: p.name, id: next.id });
  if (pageHadFocus) setTimeout(() => invoke("focus_view", { id: next.id }).catch(() => {}), 100);
}

function closeTab() {
  const p = current();
  const t = activeTab();
  if (!t) return;
  send({ t: "tab_close", project: p.name, id: t.id });
  if (!document.hasFocus()) focusTermAfterRender = true; // the closed page had the keyboard
}

const ACTIONS = {
  "project-prev": () => stepProject(-1),
  "project-next": () => stepProject(1),
  "tab-next": () => stepTab(1),
  "tab-prev": () => stepTab(-1),
  "tab-close": closeTab,
  "tab-new": () => {
    invoke("focus_view", { id: null }).catch(() => {});
    newTab();
  },
  location: () => {
    invoke("focus_view", { id: null }).catch(() => {});
    newTabMode = false;
    $("url").focus();
  },
  back: () => tabAction("back"),
  forward: () => tabAction("forward"),
  reload: () => tabAction("reload"),
  devtools: () => tabAction("devtools"),
  "font-bigger": () => setFontSize(fontSize() + 1),
  "font-smaller": () => setFontSize(fontSize() - 1),
  "font-reset": () => setFontSize(FONT_DEFAULT),
  find: openFind,
};
for (let i = 1; i <= 9; i++) ACTIONS[`project-${i}`] = () => state && selectProject(state.projects[i - 1]);

function runShortcut(action) {
  const f = ACTIONS[action];
  if (f) f();
}

listen("shortcut", (e) => runShortcut(e.payload));

window.addEventListener(
  "keydown",
  (e) => {
    if (IS_MAC) return; // the menu bar has them
    const a = shortcutFor(e);
    if (!a) return;
    e.preventDefault();
    e.stopPropagation();
    runShortcut(a);
  },
  true
);
