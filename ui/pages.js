// What pages in the content pane ask for (src-tauri/src/pages.rs decides): a new
// window becomes a new tab in the page's project; downloads (to ~/Downloads) get a
// one-line note beside the URL. Loaded after main.js.

const projectOfTab = (id) => state && state.projects.find((p) => p.tabs.some((t) => t.id === id));

// A tab opened by another tab's page remembers that tab (its opener): Back from the new
// tab's first page closes it and goes back to the opener, as a browser does with a new
// tab. Kept by the interface only, so a rebuilt window forgets them.
const openers = {}; // tab id -> the id of the tab that opened it
const awaiting = []; // { project, url, opener, known }: asked misod for a tab, not seen yet

listen("tab-new-window", (e) => {
  const p = projectOfTab(e.payload.id) || current();
  if (!p) return;
  awaiting.push({ project: p.name, url: e.payload.url, opener: e.payload.id, known: new Set(p.tabs.map((t) => t.id)), at: Date.now() });
  send({ t: "tab_new", project: p.name, url: e.payload.url });
});

// Called with each new state: match new tabs to the opener that asked for them.
function noteOpeners(st) {
  const ids = new Set(st.projects.flatMap((p) => p.tabs.map((t) => t.id)));
  for (const id of Object.keys(openers)) if (!ids.has(Number(id))) delete openers[id];
  for (let i = awaiting.length - 1; i >= 0; i--) {
    const a = awaiting[i];
    const p = st.projects.find((q) => q.name === a.project);
    const t = p && p.tabs.find((t) => !a.known.has(t.id) && !(t.id in openers) && t.url === a.url);
    if (t) openers[t.id] = a.opener;
    if (t || Date.now() - a.at > 10000) awaiting.splice(i, 1);
  }
}

// Back reached the start of a tab's history (the runtime's placeholder page).
listen("tab-history-start", (e) => {
  const id = e.payload.id;
  const p = projectOfTab(id);
  const opener = openers[id];
  if (p && opener !== undefined && p.tabs.some((t) => t.id === opener)) {
    send({ t: "tab_select", project: p.name, id: opener });
    send({ t: "tab_close", project: p.name, id });
  } else {
    // nothing before the first page: stay on it
    invoke("webview_action", { id, op: "forward", url: null }).catch(() => {});
  }
});

const note = document.createElement("div");
note.id = "note";
note.hidden = true;
$("nav").appendChild(note);
let noteTimer = null;
const downloads = new Set(); // names still downloading

listen("download", (e) => {
  const { name, state: s } = e.payload;
  clearTimeout(noteTimer);
  if (s === "started") {
    downloads.add(name);
    note.textContent = `↓ ${name}`;
    note.title = "downloading to ~/Downloads";
  } else {
    downloads.delete(name);
    note.textContent = s === "done" ? `✓ ${name || "downloaded"}` : `✗ ${name || "download"} failed`;
    note.title = e.payload.path || "";
    noteTimer = setTimeout(() => {
      // back to one still going, if any
      if (downloads.size) note.textContent = `↓ ${[...downloads].pop()}`;
      else note.hidden = true;
    }, 4000);
  }
  note.hidden = false;
});
