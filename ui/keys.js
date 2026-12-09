// Keyboard shortcuts. ⌘ on macOS, Ctrl on Linux/Windows:
//   ⌘1–⌘9 project 1–9 · ⌘⇧[ / ⌘⇧] previous/next project
//   ⌃Tab / ⌃⇧Tab next/previous content tab · ⌘W close the content tab
//   ⌘T new tab · ⌘L location · ⌘[ / ⌘] back/forward · ⌘R reload · ⌥⌘I devtools
//   ⌘+ / ⌘- / ⌘0 zoom the page · ⌥⌘+ / ⌥⌘- / ⌥⌘0 terminal text size · ⌘F find in the terminal
//   ⇧⌘M the agent's chat view / its terminal
// On macOS they arrive from the menu bar (src-tauri/src/menu.rs) as `shortcut` events,
// whichever webview has the keyboard; elsewhere from this page's keydown events.
// Loaded after main.js and termx.js.

function shortcutFor(e) {
  if (e.type !== "keydown") return null;
  const mod = IS_MAC ? e.metaKey : e.ctrlKey;
  const c = e.code;
  if (e.ctrlKey && !e.metaKey && !e.altKey && c === "Tab") return e.shiftKey ? "tab-prev" : "tab-next";
  if (!mod) return null;
  if (e.altKey) return { KeyI: "devtools", Equal: "font-bigger", Minus: "font-smaller", Digit0: "font-reset" }[c] || null;
  if (e.shiftKey) {
    if (c === "BracketLeft") return "project-prev";
    if (c === "BracketRight") return "project-next";
    if (c === "Equal") return "zoom-in"; // ⌘+ is ⌘⇧= on most layouts
    if (c === "KeyM") return "chat-toggle";
    return null;
  }
  const digit = /^Digit([0-9])$/.exec(c);
  if (digit) return digit[1] === "0" ? "zoom-reset" : `project-${digit[1]}`;
  return (
    {
      BracketLeft: "back",
      BracketRight: "forward",
      KeyW: "tab-close",
      KeyT: "tab-new",
      KeyL: "location",
      KeyR: "reload",
      KeyF: "find",
      Equal: "zoom-in",
      Minus: "zoom-out",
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
  "zoom-in": () => zoomStep(1),
  "zoom-out": () => zoomStep(-1),
  "zoom-reset": () => zoomStep(0),
  "font-bigger": () => setFontSize(fontSize() + 1),
  "font-smaller": () => setFontSize(fontSize() - 1),
  "font-reset": () => setFontSize(FONT_DEFAULT),
  find: openFind,
  "chat-toggle": () => toggleChat(), // main.js
};
// Page zoom, per site (host) as in Chrome, kept in this page's localStorage and applied to
// each tab as its pages load. Chrome's steps.
const ZOOMS = [0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1, 1.1, 1.25, 1.5, 1.75, 2, 2.5, 3, 4, 5];
const hostOf = (url) => { try { return new URL(url).host; } catch { return ""; } };
const zoomFor = (url) => Number(localStorage.getItem("zoom:" + hostOf(url))) || 1;
function zoomStep(d) {
  const t = activeTab();
  if (!t || !hostOf(t.url)) return;
  const z = zoomFor(t.url);
  const next =
    d === 0 ? 1
    : d > 0 ? (ZOOMS.find((s) => s > z + 1e-6) ?? ZOOMS[ZOOMS.length - 1])
    : ([...ZOOMS].reverse().find((s) => s < z - 1e-6) ?? ZOOMS[0]);
  if (next === 1) localStorage.removeItem("zoom:" + hostOf(t.url));
  else localStorage.setItem("zoom:" + hostOf(t.url), String(next));
  // every tab on that site follows, as in Chrome
  for (const p of state.projects) for (const u of p.tabs) if (hostOf(u.url) === hostOf(t.url)) invoke("set_zoom", { id: u.id, scale: next }).catch(() => {});
  notice(next === 1 ? "zoom 100%" : `zoom ${Math.round(next * 100)}%`);
}
listen("tab-page", (e) => {
  if (e.payload.url) {
    const z = zoomFor(e.payload.url);
    invoke("set_zoom", { id: e.payload.id, scale: z }).catch(() => {});
  }
});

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
