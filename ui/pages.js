// What pages in the content pane ask for (src-tauri/src/pages.rs decides): a new
// window becomes a new tab in the page's project; downloads (to ~/Downloads) get a
// one-line note beside the URL. Loaded after main.js.

const projectOfTab = (id) => state && state.projects.find((p) => p.tabs.some((t) => t.id === id));

listen("tab-new-window", (e) => {
  const p = projectOfTab(e.payload.id) || current();
  if (p) send({ t: "tab_new", project: p.name, url: e.payload.url });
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
