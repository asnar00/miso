//! miso: projects in tabs along the top; each project has its agent's terminal on the
//! left and Chromium browser tabs on the right, split by a draggable boundary.
//!
//! The window holds one webview for miso's own interface (`ui`, the whole window) and
//! one child webview per browser tab, which miso positions over the interface's
//! browser area. Each project's terminal runs in a pseudo-terminal owned here.
//!
//! State (projects, tabs with their url, title and loading flag, the split, the window
//! frame) is kept in `~/.miso/state.json`, rewritten whenever it changes, so agents
//! can read it at any time. Agents can also drive tabs through a small HTTP API on
//! 127.0.0.1:8720 (see `api`). Each terminal gets `MISO_PROJECT`, `MISO_STATE` and
//! `MISO_API` in its environment.

use base64::Engine as _;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use std::{
  collections::HashMap,
  io::{Read, Write},
  path::PathBuf,
  sync::{mpsc, Mutex},
  time::Duration,
};
use tauri::{
  webview::{PageLoadEvent, WebviewBuilder},
  window::WindowBuilder,
  AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, Url, Webview, WebviewUrl, WindowEvent,
};

const API_ADDR: &str = "127.0.0.1:8720";
const SCROLLBACK: usize = 512 * 1024;

// ---------------------------------------------------------------- state

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Tab {
  pub id: u64,
  pub url: String,
  #[serde(default)]
  pub title: String,
  #[serde(default)]
  pub loading: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Project {
  pub name: String,
  pub path: String,
  /// Typed into the terminal when it starts, e.g. "claude".
  #[serde(default)]
  pub command: Option<String>,
  #[serde(default)]
  pub tabs: Vec<Tab>,
  #[serde(default)]
  pub active_tab: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
pub struct Frame {
  pub x: f64,
  pub y: f64,
  pub w: f64,
  pub h: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct State {
  #[serde(default)]
  pub projects: Vec<Project>,
  /// Name of the selected project.
  #[serde(default)]
  pub active: Option<String>,
  /// Fraction of the window width given to the terminal.
  #[serde(default = "default_split")]
  pub split: f64,
  #[serde(default = "one")]
  pub next_id: u64,
  #[serde(default)]
  pub window: Option<Frame>,
  /// Written for agents reading the file; ignored on load.
  #[serde(default)]
  pub api: String,
}

fn default_split() -> f64 {
  0.45
}
fn one() -> u64 {
  1
}

impl Default for State {
  fn default() -> Self {
    State { projects: vec![], active: None, split: default_split(), next_id: 1, window: None, api: String::new() }
  }
}

impl State {
  fn project(&mut self, name: &str) -> Result<&mut Project, String> {
    self.projects.iter_mut().find(|p| p.name == name).ok_or(format!("no project {name:?}"))
  }
  fn tab(&mut self, id: u64) -> Option<&mut Tab> {
    self.projects.iter_mut().flat_map(|p| p.tabs.iter_mut()).find(|t| t.id == id)
  }
  /// The tab whose webview should be showing, if any.
  fn visible_tab(&self) -> Option<u64> {
    let p = self.projects.iter().find(|p| Some(&p.name) == self.active.as_ref())?;
    p.active_tab.filter(|id| p.tabs.iter().any(|t| t.id == *id))
  }
}

fn home() -> PathBuf {
  dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}
fn state_path() -> PathBuf {
  home().join(".miso").join("state.json")
}

fn load_state() -> State {
  let mut st: State = std::fs::read(state_path())
    .ok()
    .and_then(|b| serde_json::from_slice(&b).ok())
    .unwrap_or_default();
  for t in st.projects.iter_mut().flat_map(|p| p.tabs.iter_mut()) {
    t.loading = false;
  }
  if st.projects.is_empty() {
    let path = home().join("projects").join("miso");
    st.projects.push(Project {
      name: "miso".into(),
      path: path.to_string_lossy().into(),
      command: None,
      tabs: vec![],
      active_tab: None,
    });
    st.active = Some("miso".into());
  }
  st.api = format!("http://{API_ADDR}");
  st
}

fn save_state(st: &State) {
  let path = state_path();
  let _ = std::fs::create_dir_all(path.parent().unwrap());
  let tmp = path.with_extension("json.tmp");
  if let Ok(json) = serde_json::to_vec_pretty(st) {
    if std::fs::write(&tmp, json).is_ok() {
      let _ = std::fs::rename(&tmp, &path);
    }
  }
}

// ---------------------------------------------------------------- app

struct Pty {
  writer: Box<dyn Write + Send>,
  master: Box<dyn MasterPty + Send>,
  _child: Box<dyn Child + Send + Sync>,
}

pub struct Miso {
  state: Mutex<State>,
  ptys: Mutex<HashMap<String, Pty>>,
  scrollback: Mutex<HashMap<String, Vec<u8>>>,
  webviews: Mutex<HashMap<u64, Webview>>,
  /// The browser area in the interface, in logical pixels.
  bounds: Mutex<Option<Frame>>,
  /// True while the interface needs the browser area uncovered (dragging the split).
  hidden: Mutex<bool>,
  changed: Mutex<Option<mpsc::Sender<()>>>,
}

fn miso(app: &AppHandle) -> &Miso {
  app.state::<Miso>().inner()
}

/// Something in the state changed: save it and tell the interface (batched).
fn changed(app: &AppHandle) {
  if let Some(tx) = miso(app).changed.lock().unwrap().as_ref() {
    let _ = tx.send(());
  }
}

fn notifier(app: AppHandle, rx: mpsc::Receiver<()>) {
  while rx.recv().is_ok() {
    std::thread::sleep(Duration::from_millis(30));
    while rx.try_recv().is_ok() {}
    let st = miso(&app).state.lock().unwrap().clone();
    save_state(&st);
    let _ = app.emit_to("ui", "state", &st);
  }
}

/// Show the selected project's selected tab over the browser area; hide the rest.
fn layout(app: &AppHandle) {
  let m = miso(app);
  let visible = m.state.lock().unwrap().visible_tab();
  let bounds = *m.bounds.lock().unwrap();
  let hidden = *m.hidden.lock().unwrap();
  for (id, wv) in m.webviews.lock().unwrap().iter() {
    match bounds {
      Some(b) if Some(*id) == visible && !hidden => {
        let _ = wv.set_bounds(tauri::Rect {
          position: LogicalPosition::new(b.x, b.y).into(),
          size: LogicalSize::new(b.w.max(1.0), b.h.max(1.0)).into(),
        });
        let _ = wv.show();
      }
      _ => {
        let _ = wv.hide();
      }
    }
  }
}

fn update_tab(app: &AppHandle, id: u64, f: impl FnOnce(&mut Tab)) {
  if let Some(t) = miso(app).state.lock().unwrap().tab(id) {
    f(t);
  }
  changed(app);
}

fn create_webview(app: &AppHandle, id: u64, url: &str) -> Result<(), String> {
  let window = app.get_window("main").ok_or("no main window")?;
  let parsed: Url = url.parse().map_err(|e| format!("bad url {url:?}: {e}"))?;
  let (a1, a2) = (app.clone(), app.clone());
  let builder = WebviewBuilder::new(format!("tab{id}"), WebviewUrl::External(parsed))
    .bounds(tauri::Rect {
      position: LogicalPosition::new(0.0, 0.0).into(),
      size: LogicalSize::new(1.0, 1.0).into(),
    })
    .on_page_load(move |_wv, p| {
      let url = p.url().to_string();
      let loading = matches!(p.event(), PageLoadEvent::Started);
      update_tab(&a1, id, |t| {
        t.url = url;
        t.loading = loading;
      });
    })
    .on_document_title_changed(move |_wv, title| update_tab(&a2, id, |t| t.title = title));
  let wv = window.add_child(builder).map_err(|e| e.to_string())?;
  let _ = wv.hide();
  miso(app).webviews.lock().unwrap().insert(id, wv);
  Ok(())
}

fn normalize_url(url: &str) -> String {
  let u = url.trim();
  if u.contains("://") || u.starts_with("about:") || u.starts_with("data:") {
    u.to_string()
  } else if u.starts_with("localhost") || u.starts_with("127.") {
    format!("http://{u}")
  } else if u.contains('.') && !u.contains(' ') {
    format!("https://{u}")
  } else {
    let q: String = url::form_urlencoded::byte_serialize(u.as_bytes()).collect();
    format!("https://www.google.com/search?q={q}")
  }
}

// ------------------------------------------------- operations (UI and API)

pub fn tab_open(app: &AppHandle, project: &str, url: &str) -> Result<Tab, String> {
  let url = normalize_url(url);
  let tab = {
    let mut st = miso(app).state.lock().unwrap();
    let id = st.next_id;
    st.next_id += 1;
    let tab = Tab { id, url: url.clone(), title: String::new(), loading: true };
    let p = st.project(project)?;
    p.tabs.push(tab.clone());
    p.active_tab = Some(id);
    tab
  };
  create_webview(app, tab.id, &url)?;
  layout(app);
  changed(app);
  Ok(tab)
}

pub fn tab_select(app: &AppHandle, project: &str, id: u64) -> Result<(), String> {
  {
    let mut st = miso(app).state.lock().unwrap();
    let p = st.project(project)?;
    if !p.tabs.iter().any(|t| t.id == id) {
      return Err(format!("no tab {id} in {project}"));
    }
    p.active_tab = Some(id);
  }
  layout(app);
  changed(app);
  Ok(())
}

pub fn tab_close(app: &AppHandle, project: &str, id: u64) -> Result<(), String> {
  {
    let mut st = miso(app).state.lock().unwrap();
    let p = st.project(project)?;
    let i = p.tabs.iter().position(|t| t.id == id).ok_or(format!("no tab {id}"))?;
    p.tabs.remove(i);
    if p.active_tab == Some(id) {
      p.active_tab = p.tabs.get(i.min(p.tabs.len().saturating_sub(1))).map(|t| t.id);
    }
  }
  if let Some(wv) = miso(app).webviews.lock().unwrap().remove(&id) {
    let _ = wv.close();
  }
  layout(app);
  changed(app);
  Ok(())
}

fn webview(app: &AppHandle, id: u64) -> Result<Webview, String> {
  miso(app).webviews.lock().unwrap().get(&id).cloned().ok_or(format!("no tab {id}"))
}

pub fn tab_navigate(app: &AppHandle, id: u64, url: &str) -> Result<(), String> {
  let url = normalize_url(url);
  let parsed: Url = url.parse().map_err(|e| format!("bad url: {e}"))?;
  webview(app, id)?.navigate(parsed).map_err(|e| e.to_string())
}

pub fn select_project(app: &AppHandle, name: &str) -> Result<(), String> {
  {
    let mut st = miso(app).state.lock().unwrap();
    st.project(name)?;
    st.active = Some(name.to_string());
  }
  layout(app);
  changed(app);
  Ok(())
}

// ---------------------------------------------------------------- terminals

fn pty_start(app: &AppHandle, name: &str, cols: u16, rows: u16) -> Result<(), String> {
  let project = miso(app).state.lock().unwrap().project(name)?.clone();
  let pair = native_pty_system()
    .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
    .map_err(|e| e.to_string())?;
  let mut cmd = CommandBuilder::new_default_prog();
  let cwd = PathBuf::from(&project.path);
  cmd.cwd(if cwd.is_dir() { cwd } else { home() });
  cmd.env("TERM", "xterm-256color");
  cmd.env("COLORTERM", "truecolor");
  cmd.env("MISO_PROJECT", &project.name);
  cmd.env("MISO_STATE", state_path());
  cmd.env("MISO_API", format!("http://{API_ADDR}"));
  let child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
  drop(pair.slave);
  let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
  let mut writer = pair.master.take_writer().map_err(|e| e.to_string())?;
  if let Some(c) = &project.command {
    let _ = writer.write_all(format!("{c}\r").as_bytes());
  }
  miso(app)
    .ptys
    .lock()
    .unwrap()
    .insert(name.to_string(), Pty { writer, master: pair.master, _child: child });

  let (app, name) = (app.clone(), name.to_string());
  std::thread::spawn(move || {
    let mut buf = [0u8; 16384];
    loop {
      let n = match reader.read(&mut buf) {
        Ok(0) | Err(_) => break,
        Ok(n) => n,
      };
      {
        let mut sb = miso(&app).scrollback.lock().unwrap();
        let v = sb.entry(name.clone()).or_default();
        v.extend_from_slice(&buf[..n]);
        if v.len() > SCROLLBACK {
          let cut = v.len() - SCROLLBACK;
          v.drain(..cut);
        }
      }
      let data = base64::engine::general_purpose::STANDARD.encode(&buf[..n]);
      let _ = app.emit_to("ui", "pty", serde_json::json!({ "project": name, "data": data }));
    }
    miso(&app).ptys.lock().unwrap().remove(&name);
    let _ = app.emit_to("ui", "pty-exit", serde_json::json!({ "project": name }));
  });
  Ok(())
}

// ---------------------------------------------------------------- commands

#[tauri::command]
async fn get_state(app: AppHandle) -> State {
  miso(&app).state.lock().unwrap().clone()
}

/// Attach the interface to a project's terminal, starting it if needed; returns
/// what it has printed so far (base64).
#[tauri::command]
async fn pty_open(app: AppHandle, project: String, cols: u16, rows: u16) -> Result<String, String> {
  let running = miso(&app).ptys.lock().unwrap().contains_key(&project);
  if !running {
    miso(&app).scrollback.lock().unwrap().remove(&project);
    pty_start(&app, &project, cols, rows)?;
  }
  let sb = miso(&app).scrollback.lock().unwrap().get(&project).cloned().unwrap_or_default();
  Ok(base64::engine::general_purpose::STANDARD.encode(sb))
}

#[tauri::command]
async fn pty_write(app: AppHandle, project: String, data: String) -> Result<(), String> {
  let m = miso(&app);
  let mut ptys = m.ptys.lock().unwrap();
  let p = ptys.get_mut(&project).ok_or("terminal not running")?;
  p.writer.write_all(data.as_bytes()).map_err(|e| e.to_string())
}

#[tauri::command]
async fn pty_resize(app: AppHandle, project: String, cols: u16, rows: u16) -> Result<(), String> {
  let m = miso(&app);
  let ptys = m.ptys.lock().unwrap();
  if let Some(p) = ptys.get(&project) {
    p.master
      .resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
      .map_err(|e| e.to_string())?;
  }
  Ok(())
}

#[tauri::command]
async fn set_split(app: AppHandle, split: f64) {
  miso(&app).state.lock().unwrap().split = split.clamp(0.1, 0.9);
  changed(&app);
}

#[tauri::command]
async fn set_browser_bounds(app: AppHandle, x: f64, y: f64, w: f64, h: f64) {
  *miso(&app).bounds.lock().unwrap() = Some(Frame { x, y, w, h });
  layout(&app);
}

#[tauri::command]
async fn set_browser_hidden(app: AppHandle, hidden: bool) {
  *miso(&app).hidden.lock().unwrap() = hidden;
  layout(&app);
}

#[tauri::command]
async fn project_select(app: AppHandle, name: String) -> Result<(), String> {
  select_project(&app, &name)
}

#[tauri::command]
async fn project_add(app: AppHandle, name: String, path: Option<String>, command: Option<String>) -> Result<(), String> {
  let name = name.trim().to_string();
  if name.is_empty() {
    return Err("empty name".into());
  }
  {
    let mut st = miso(&app).state.lock().unwrap();
    if st.projects.iter().any(|p| p.name == name) {
      return Err(format!("{name} is already open"));
    }
    let path = match path.map(|p| p.trim().to_string()).filter(|p| !p.is_empty()) {
      Some(p) if p == "~" || p.starts_with("~/") => home().join(p.trim_start_matches('~').trim_start_matches('/')),
      Some(p) => PathBuf::from(p),
      None => home().join("projects").join(&name),
    };
    if !path.is_dir() {
      return Err(format!("no folder at {}", path.display()));
    }
    let path = path.to_string_lossy().into_owned();
    st.projects.push(Project { name: name.clone(), path, command, tabs: vec![], active_tab: None });
  }
  select_project(&app, &name)
}

#[tauri::command]
async fn project_close(app: AppHandle, name: String) -> Result<(), String> {
  let ids: Vec<u64> = {
    let mut st = miso(&app).state.lock().unwrap();
    let i = st.projects.iter().position(|p| p.name == name).ok_or("no such project")?;
    let p = st.projects.remove(i);
    if st.active.as_deref() == Some(&name) {
      st.active = st.projects.get(i.min(st.projects.len().saturating_sub(1))).map(|p| p.name.clone());
    }
    p.tabs.iter().map(|t| t.id).collect()
  };
  for id in ids {
    if let Some(wv) = miso(&app).webviews.lock().unwrap().remove(&id) {
      let _ = wv.close();
    }
  }
  if let Some(mut p) = miso(&app).ptys.lock().unwrap().remove(&name) {
    let _ = p._child.kill();
  }
  layout(&app);
  changed(&app);
  Ok(())
}

#[tauri::command]
async fn project_move(app: AppHandle, name: String, to: usize) -> Result<(), String> {
  {
    let mut st = miso(&app).state.lock().unwrap();
    let i = st.projects.iter().position(|p| p.name == name).ok_or("no such project")?;
    let p = st.projects.remove(i);
    let to = to.min(st.projects.len());
    st.projects.insert(to, p);
  }
  changed(&app);
  Ok(())
}

#[tauri::command]
async fn tab_new(app: AppHandle, project: String, url: String) -> Result<Tab, String> {
  tab_open(&app, &project, &url)
}

#[tauri::command]
async fn tab_activate(app: AppHandle, project: String, id: u64) -> Result<(), String> {
  tab_select(&app, &project, id)
}

#[tauri::command]
async fn tab_remove(app: AppHandle, project: String, id: u64) -> Result<(), String> {
  tab_close(&app, &project, id)
}

#[tauri::command]
async fn tab_go(app: AppHandle, id: u64, url: String) -> Result<(), String> {
  tab_navigate(&app, id, &url)
}

#[tauri::command]
async fn tab_history(app: AppHandle, id: u64, action: String) -> Result<(), String> {
  let wv = webview(&app, id)?;
  match action.as_str() {
    "back" => wv.go_back(),
    "forward" => wv.go_forward(),
    "reload" => wv.reload(),
    "devtools" => {
      wv.open_devtools();
      Ok(())
    }
    _ => return Err(format!("unknown action {action}")),
  }
  .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- HTTP API

/// GET /state                         everything (same as ~/.miso/state.json)
/// GET /tabs?project=P                one project's tabs and selected tab
/// GET /open?project=P&url=U          new tab, selected
/// GET /navigate?project=P&tab=ID&url=U   (tab defaults to the selected one)
/// GET /select?project=P&tab=ID
/// GET /close?project=P&tab=ID
/// GET /project?name=P                select a project
fn api(app: AppHandle) {
  let server = match tiny_http::Server::http(API_ADDR) {
    Ok(s) => s,
    Err(e) => {
      eprintln!("miso: API not started on {API_ADDR}: {e}");
      return;
    }
  };
  for req in server.incoming_requests() {
    let url = Url::parse(&format!("http://x{}", req.url())).unwrap();
    let q: HashMap<String, String> = url.query_pairs().into_owned().collect();
    let res = handle(&app, url.path(), &q);
    let (code, body) = match res {
      Ok(v) => (200, v),
      Err(e) => (400, serde_json::json!({ "error": e })),
    };
    let header = tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap();
    let _ = req.respond(
      tiny_http::Response::from_string(serde_json::to_string_pretty(&body).unwrap())
        .with_status_code(code)
        .with_header(header),
    );
  }
}

fn handle(app: &AppHandle, path: &str, q: &HashMap<String, String>) -> Result<serde_json::Value, String> {
  let state = || miso(app).state.lock().unwrap().clone();
  let project = || -> Result<String, String> {
    q.get("project").cloned().or_else(|| state().active).ok_or("no project".into())
  };
  let tab_id = |p: &str| -> Result<u64, String> {
    match q.get("tab") {
      Some(t) => t.parse().map_err(|_| "bad tab".to_string()),
      None => miso(app).state.lock().unwrap().project(p)?.active_tab.ok_or("no tab selected".into()),
    }
  };
  let ok = serde_json::json!({ "ok": true });
  match path {
    "/" | "/state" => Ok(serde_json::to_value(state()).unwrap()),
    "/tabs" => {
      let p = project()?;
      let st = state();
      let pr = st.projects.iter().find(|x| x.name == p).ok_or("no such project")?;
      Ok(serde_json::json!({ "project": pr.name, "active_tab": pr.active_tab, "tabs": pr.tabs }))
    }
    "/open" => {
      let url = q.get("url").ok_or("url needed")?;
      Ok(serde_json::to_value(tab_open(app, &project()?, url)?).unwrap())
    }
    "/navigate" => {
      let p = project()?;
      let url = q.get("url").ok_or("url needed")?;
      tab_navigate(app, tab_id(&p)?, url)?;
      Ok(ok)
    }
    "/select" => {
      let p = project()?;
      tab_select(app, &p, tab_id(&p)?)?;
      Ok(ok)
    }
    "/close" => {
      let p = project()?;
      tab_close(app, &p, tab_id(&p)?)?;
      Ok(ok)
    }
    "/project" => {
      select_project(app, q.get("name").ok_or("name needed")?)?;
      Ok(ok)
    }
    _ => Err(format!("unknown endpoint {path}")),
  }
}

// ---------------------------------------------------------------- run

pub fn run() {
  let cef = tauri_runtime_cef::Cef::default().command_line_args([
    // keep pages in hidden tabs running
    ("disable-background-timer-throttling", None::<String>),
    ("disable-renderer-backgrounding", None),
    ("disable-backgrounding-occluded-windows", None),
  ]);
  tauri::Builder::default()
    .runtime(cef)
    .manage(Miso {
      state: Mutex::new(load_state()),
      ptys: Mutex::new(HashMap::new()),
      scrollback: Mutex::new(HashMap::new()),
      webviews: Mutex::new(HashMap::new()),
      bounds: Mutex::new(None),
      hidden: Mutex::new(false),
      changed: Mutex::new(None),
    })
    .invoke_handler(tauri::generate_handler![
      get_state,
      pty_open,
      pty_write,
      pty_resize,
      set_split,
      set_browser_bounds,
      set_browser_hidden,
      project_select,
      project_add,
      project_close,
      project_move,
      tab_new,
      tab_activate,
      tab_remove,
      tab_go,
      tab_history,
    ])
    .setup(|app| {
      let handle = app.handle().clone();
      let (tx, rx) = mpsc::channel();
      *miso(&handle).changed.lock().unwrap() = Some(tx);
      let h = handle.clone();
      std::thread::spawn(move || notifier(h, rx));
      let h = handle.clone();
      std::thread::spawn(move || api(h));

      let st = miso(&handle).state.lock().unwrap().clone();
      let mut wb = WindowBuilder::new(app, "main").title("miso").min_inner_size(600.0, 400.0);
      wb = match st.window {
        Some(f) => wb.position(f.x, f.y).inner_size(f.w, f.h),
        None => wb.inner_size(1400.0, 900.0).center(),
      };
      let window = wb.build()?;
      window.add_child(WebviewBuilder::new("ui", WebviewUrl::App("index.html".into())).auto_resize())?;

      let h = handle.clone();
      window.on_window_event(move |e| {
        if matches!(e, WindowEvent::Moved(_) | WindowEvent::Resized(_)) {
          if let Some(w) = h.get_window("main") {
            let scale = w.scale_factor().unwrap_or(1.0);
            if let (Ok(pos), Ok(size)) = (w.outer_position(), w.inner_size()) {
              let (p, s) = (pos.to_logical::<f64>(scale), size.to_logical::<f64>(scale));
              miso(&h).state.lock().unwrap().window = Some(Frame { x: p.x, y: p.y, w: s.width, h: s.height });
              changed(&h);
            }
          }
        }
      });

      for p in &st.projects {
        for t in &p.tabs {
          if let Err(e) = create_webview(&handle, t.id, &t.url) {
            eprintln!("miso: tab {} ({}): {e}", t.id, t.url);
          }
        }
      }
      changed(&handle);
      Ok(())
    })
    .run(tauri::generate_context!())
    .expect("error while running miso");
}
