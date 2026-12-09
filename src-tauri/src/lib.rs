//! miso, the window: projects in tabs along the top; each project has its agent's
//! terminal on the left and Chromium browser tabs on the right.
//!
//! The app holds no state of its own. misod (the session daemon, `misod/`) owns the
//! projects, tabs and terminals; the interface (`ui/`) talks to it over a WebSocket and
//! renders what it says. This side owns only the Chromium webviews, one per browser
//! tab, positioned over the interface's browser area, and reports their page events
//! to the interface, which forwards them to misod. Quitting or rebuilding the app never
//! stops a terminal. The contract is design/misod.md.
//!
//! On startup the app starts misod (detached, so it outlives the window) if it isn't
//! answering on 127.0.0.1:$MISO_PORT.

mod chat;
mod menu;
mod pages;

use serde::{Deserialize, Serialize};
use std::{
  collections::HashMap,
  io::{Read, Write},
  net::TcpStream,
  path::PathBuf,
  process::{Command, Stdio},
  sync::Mutex,
  time::{Duration, Instant},
};
use tauri::{
  webview::{PageLoadEvent, WebviewBuilder},
  window::WindowBuilder,
  AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, Url, Webview, WebviewUrl, WindowEvent,
};

// ---------------------------------------------------------------- config

#[derive(Serialize, Clone)]
pub struct Config {
  pub port: u16,
  pub home: PathBuf,
  /// misod's token for web-page clients ($MISO_HOME/token), read on each config() call.
  pub token: String,
  /// The chat view's local server (chat.rs), 0 until it is up.
  pub chat_port: u16,
  /// MISO_HOME was given explicitly (a test or parallel copy).
  #[serde(skip)]
  pub custom_home: bool,
}

impl Config {
  fn from_env() -> Config {
    let given = std::env::var_os("MISO_HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    let home = given.clone().unwrap_or_else(|| {
      dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")).join(".miso")
    });
    let port = std::env::var("MISO_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(8720);
    Config { port, home, token: String::new(), chat_port: 0, custom_home: given.is_some() }
  }
}

// ---------------------------------------------------------------- misod

/// GET a path from misod; the JSON body if it answered 200.
fn misod_get(port: u16, path: &str) -> Option<serde_json::Value> {
  let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
  let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(500)).ok()?;
  s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
  write!(s, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").ok()?;
  let mut r = String::new();
  s.read_to_string(&mut r).ok()?;
  let (head, body) = r.split_once("\r\n\r\n")?;
  if head.split(' ').nth(1) != Some("200") {
    return None;
  }
  serde_json::from_str(body).ok()
}

/// Where misod is: next to this executable, then in the workspace's target folder (a
/// development build), then on PATH.
fn misod_binary() -> PathBuf {
  let name = format!("misod{}", std::env::consts::EXE_SUFFIX);
  let mut candidates = vec![];
  if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(PathBuf::from)) {
    candidates.push(dir.join(&name));
  }
  let target = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("target");
  let profiles = if cfg!(debug_assertions) { ["debug", "release"] } else { ["release", "debug"] };
  candidates.extend(profiles.iter().map(|p| target.join(p).join(&name)));
  candidates.into_iter().find(|c| c.is_file()).unwrap_or_else(|| PathBuf::from(name))
}

/// Make sure misod is answering; start it, detached, if not.
fn ensure_misod(cfg: &Config) {
  if misod_get(cfg.port, "/health").is_some() {
    return;
  }
  let bin = misod_binary();
  let _ = std::fs::create_dir_all(&cfg.home);
  let log = std::fs::OpenOptions::new().create(true).append(true).open(cfg.home.join("misod.log"));
  let mut cmd = Command::new(&bin);
  cmd
    .env("MISO_HOME", &cfg.home)
    .env("MISO_PORT", cfg.port.to_string())
    .current_dir(&cfg.home)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(log.map(Stdio::from).unwrap_or_else(|_| Stdio::null()));
  #[cfg(unix)]
  {
    use std::os::unix::process::CommandExt;
    // Its own session, so no signal aimed at the app (or its terminal) reaches it; and
    // forked once more so it's not our child either: `cargo tauri dev` kills the app's
    // whole process tree (by parent pid) when it rebuilds.
    unsafe {
      cmd.pre_exec(|| {
        if libc::setsid() == -1 {
          return Err(std::io::Error::last_os_error());
        }
        match libc::fork() {
          -1 => Err(std::io::Error::last_os_error()),
          0 => Ok(()),         // the grandchild goes on to exec misod
          _ => libc::_exit(0), // the child ends here
        }
      });
    }
  }
  #[cfg(windows)]
  {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x8;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
  }
  #[cfg(unix)]
  let spawned = cmd.status().map(|_| ()); // the intermediate child exits at once
  #[cfg(not(unix))]
  let spawned = cmd.spawn().map(std::mem::forget);
  if let Err(e) = spawned {
    eprintln!("miso: can't start misod ({}): {e}", bin.display());
    return;
  }
  let t0 = Instant::now();
  while misod_get(cfg.port, "/health").is_none() && t0.elapsed() < Duration::from_secs(10) {
    std::thread::sleep(Duration::from_millis(50));
  }
  match misod_get(cfg.port, "/health") {
    Some(h) => eprintln!("miso: started misod ({}), pid {}", bin.display(), h["pid"]),
    None => eprintln!("miso: started misod ({}) but it isn't answering", bin.display()),
  }
}

// ---------------------------------------------------------------- webviews

#[derive(Deserialize, Clone, Copy, Debug)]
struct Frame {
  x: f64,
  y: f64,
  w: f64,
  h: f64,
}

#[derive(Default)]
struct Views {
  webviews: HashMap<u64, Webview>,
  /// The browser area in the interface, in logical pixels.
  bounds: Option<Frame>,
  visible: Option<u64>,
  /// Chat views (chat.rs), one per project that has shown one.
  chats: HashMap<String, Webview>,
  /// The project whose chat view shows, and the area it covers (the terminal's).
  chat_visible: Option<String>,
  chat_bounds: Option<Frame>,
}

struct Miso {
  config: Config,
  views: Mutex<Views>,
  chat: std::sync::OnceLock<std::sync::Arc<chat::Chat>>,
}

fn miso(app: &AppHandle) -> &Miso {
  app.state::<Miso>().inner()
}

/// Show the visible tab's webview over the browser area, and the visible chat view over
/// the terminal; hide the rest.
fn layout(v: &Views) {
  for (project, wv) in v.chats.iter() {
    match v.chat_bounds {
      Some(b) if v.chat_visible.as_deref() == Some(project) => {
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
  for (id, wv) in v.webviews.iter() {
    match v.bounds {
      Some(b) if Some(*id) == v.visible => {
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

/// What tauri-runtime-cef's initial placeholder URL contains (webview.rs).
const CEF_PLACEHOLDER: &str = "Tauri%20CEF%20internal%20initial%20load%20placeholder";

fn create_webview(app: &AppHandle, id: u64, url: &str) -> Result<Webview, String> {
  let window = app.get_window("main").ok_or("no main window")?;
  let parsed: Url = url.parse().map_err(|e| format!("bad url {url:?}: {e}"))?;
  let (a1, a2) = (app.clone(), app.clone());
  // set once the tab has shown a real page: the placeholder before that is its creation
  let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
  let builder = WebviewBuilder::new(format!("tab{id}"), WebviewUrl::External(parsed))
    .bounds(tauri::Rect {
      position: LogicalPosition::new(0.0, 0.0).into(),
      size: LogicalSize::new(1.0, 1.0).into(),
    })
    .on_page_load(move |_wv, p| {
      // CEF creates each browser at a blank placeholder page and then loads the tab's
      // URL, so Back from a tab's first page lands on the placeholder. That isn't a page
      // to show or record: the interface decides (back to the tab it was opened from, or
      // forward again to the first page).
      use std::sync::atomic::Ordering::Relaxed;
      if p.url().as_str().contains(CEF_PLACEHOLDER) {
        if matches!(p.event(), PageLoadEvent::Started) && started.load(Relaxed) {
          let _ = a1.emit_to("ui", "tab-history-start", serde_json::json!({ "id": id }));
        }
        return;
      }
      started.store(true, Relaxed);
      let loading = matches!(p.event(), PageLoadEvent::Started);
      let _ = a1.emit_to("ui", "tab-page", serde_json::json!({ "id": id, "url": p.url().to_string(), "loading": loading }));
    })
    .on_document_title_changed(move |_wv, title| {
      let _ = a2.emit_to("ui", "tab-page", serde_json::json!({ "id": id, "title": title }));
    });
  let builder = pages::attach(builder, app, id);
  let wv = window.add_child(builder).map_err(|e| e.to_string())?;
  let _ = wv.hide();
  Ok(wv)
}

/// A project's chat view: huddle's page from the local server (chat.rs). Links open in
/// the project's browser tabs, as a content page's new windows do (`tab-new-window`).
fn create_chat_view(app: &AppHandle, project: &str, port: u16) -> Result<Webview, String> {
  let window = app.get_window("main").ok_or("no main window")?;
  let url: Url = format!("http://127.0.0.1:{port}/{}", chat::code_for(project)).parse().map_err(|e| format!("{e}"))?;
  let (a1, a2) = (app.clone(), app.clone());
  let own = format!("127.0.0.1:{port}");
  let label: String = project.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
  let builder = WebviewBuilder::new(format!("chat-{label}"), WebviewUrl::External(url))
    .bounds(tauri::Rect { position: LogicalPosition::new(0.0, 0.0).into(), size: LogicalSize::new(1.0, 1.0).into() })
    .on_navigation(move |u| {
      let mine = u.host_str() == Some("127.0.0.1") && u.port().map(|p| format!("127.0.0.1:{p}")) == Some(own.clone());
      if !mine && (u.scheme() == "http" || u.scheme() == "https") {
        let _ = a1.emit_to("ui", "tab-new-window", serde_json::json!({ "id": 0, "url": u.to_string() }));
      }
      mine || u.as_str().contains(CEF_PLACEHOLDER) || u.scheme() == "about"
    })
    .on_new_window(move |u, _features| {
      let _ = a2.emit_to("ui", "tab-new-window", serde_json::json!({ "id": 0, "url": u.to_string() }));
      tauri::webview::NewWindowResponse::Deny
    });
  let wv = window.add_child(builder).map_err(|e| e.to_string())?;
  let _ = wv.hide();
  Ok(wv)
}

// ---------------------------------------------------------------- commands

#[tauri::command]
async fn config(app: AppHandle) -> Config {
  let mut c = miso(&app).config.clone();
  c.chat_port = miso(&app).chat.get().map_or(0, |ch| ch.port);
  c.token = std::fs::read_to_string(c.home.join("token")).unwrap_or_default().trim().to_string();
  c
}

/// The system's text replacements (macOS: Keyboard > Text Replacements), as
/// [shortcut, phrase] pairs, for the terminal to apply as Ash types (termx.js): the
/// terminal isn't a text field, so macOS doesn't. Read through `defaults`, which sees
/// changes not yet written to disk.
#[tauri::command]
async fn text_replacements() -> Vec<(String, String)> {
  #[cfg(target_os = "macos")]
  {
    let Ok(out) = std::process::Command::new("/usr/bin/defaults").args(["export", "-g", "-"]).output() else {
      return vec![];
    };
    let Ok(plist::Value::Dictionary(d)) = plist::from_bytes::<plist::Value>(&out.stdout) else {
      return vec![];
    };
    let Some(items) = d.get("NSUserDictionaryReplacementItems").and_then(|v| v.as_array()) else {
      return vec![];
    };
    items
      .iter()
      .filter_map(|i| {
        let i = i.as_dictionary()?;
        let on = i.get("on").map_or(true, |v| v.as_boolean().unwrap_or_else(|| v.as_signed_integer().unwrap_or(1) != 0));
        let from = i.get("replace")?.as_string()?.to_string();
        let to = i.get("with")?.as_string()?.to_string();
        (on && !from.is_empty() && from != to).then_some((from, to))
      })
      .collect()
  }
  #[cfg(not(target_os = "macos"))]
  vec![]
}

#[derive(Deserialize)]
struct TabSpec {
  id: u64,
  url: String,
}

/// Make the webviews match misod's tabs: create missing ones, close ones not listed,
/// show only `visible`.
#[tauri::command]
async fn webviews_sync(app: AppHandle, tabs: Vec<TabSpec>, visible: Option<u64>) {
  let mut v = miso(&app).views.lock().unwrap();
  v.webviews.retain(|id, wv| {
    let keep = tabs.iter().any(|t| t.id == *id);
    if !keep {
      let _ = wv.close();
    }
    keep
  });
  for t in &tabs {
    if !v.webviews.contains_key(&t.id) {
      match create_webview(&app, t.id, &t.url) {
        Ok(wv) => {
          v.webviews.insert(t.id, wv);
        }
        Err(e) => eprintln!("miso: tab {} ({}): {e}", t.id, t.url),
      }
    }
  }
  v.visible = visible;
  layout(&v);
}

#[tauri::command]
async fn webview_action(app: AppHandle, id: u64, op: String, url: Option<String>) -> Result<(), String> {
  let wv = miso(&app).views.lock().unwrap().webviews.get(&id).cloned().ok_or(format!("no tab {id}"))?;
  match op.as_str() {
    "navigate" => {
      let u: Url = url.ok_or("url needed")?.parse().map_err(|e| format!("bad url: {e}"))?;
      wv.navigate(u)
    }
    "back" => wv.go_back(),
    "forward" => wv.go_forward(),
    "reload" => wv.reload(),
    "devtools" => {
      wv.open_devtools();
      Ok(())
    }
    _ => return Err(format!("unknown op {op:?}")),
  }
  .map_err(|e| e.to_string())
}

/// Zoom a tab's page (1.0 = 100%).
#[tauri::command]
async fn set_zoom(app: AppHandle, id: u64, scale: f64) -> Result<(), String> {
  let wv = miso(&app).views.lock().unwrap().webviews.get(&id).cloned().ok_or(format!("no tab {id}"))?;
  wv.set_zoom(scale).map_err(|e| e.to_string())
}

/// Give the keyboard to a tab's page (`id`), or to the interface (no `id`).
#[tauri::command]
async fn focus_view(app: AppHandle, id: Option<u64>) -> Result<(), String> {
  match id {
    Some(id) => {
      let wv = miso(&app).views.lock().unwrap().webviews.get(&id).cloned().ok_or(format!("no tab {id}"))?;
      wv.set_focus()
    }
    None => app.get_webview("ui").ok_or("no interface")?.set_focus(),
  }
  .map_err(|e| e.to_string())
}

/// Show `project`'s chat view over the terminal area (x, y, w, h), creating it if need
/// be; no project hides every chat view.
#[tauri::command]
async fn chat_show(app: AppHandle, project: Option<String>, x: f64, y: f64, w: f64, h: f64) -> Result<(), String> {
  let port = miso(&app).chat.get().map(|c| c.port).ok_or("the chat view's server isn't running")?;
  let mut v = miso(&app).views.lock().unwrap();
  if let Some(p) = &project {
    if !v.chats.contains_key(p) {
      let wv = create_chat_view(&app, p, port)?;
      v.chats.insert(p.clone(), wv);
    }
  }
  v.chat_visible = project;
  v.chat_bounds = Some(Frame { x, y, w, h });
  layout(&v);
  Ok(())
}

/// Load a project's chat view again (its agent started another session), or give it
/// the keyboard.
#[tauri::command]
async fn chat_action(app: AppHandle, project: String, op: String) -> Result<(), String> {
  let wv = miso(&app).views.lock().unwrap().chats.get(&project).cloned().ok_or(format!("no chat view for {project}"))?;
  match op.as_str() {
    "reload" => wv.reload(),
    "focus" => wv.set_focus(),
    "devtools" => {
      wv.open_devtools();
      Ok(())
    }
    _ => return Err(format!("unknown op {op:?}")),
  }
  .map_err(|e| e.to_string())
}

#[tauri::command]
async fn set_browser_bounds(app: AppHandle, x: f64, y: f64, w: f64, h: f64) {
  let mut v = miso(&app).views.lock().unwrap();
  v.bounds = Some(Frame { x, y, w, h });
  layout(&v);
}

// ---------------------------------------------------------------- run

pub fn run() {
  let cfg = Config::from_env();
  ensure_misod(&cfg);
  let frame: Option<Frame> = misod_get(cfg.port, "/state")
    .and_then(|s| s.get("window").cloned())
    .and_then(|w| serde_json::from_value(w).ok());

  let mut cef = tauri_runtime_cef::Cef::default().command_line_args([
    // keep pages in hidden tabs running
    ("disable-background-timer-throttling", None::<String>),
    ("disable-renderer-backgrounding", None),
    ("disable-backgrounding-occluded-windows", None),
    // Don't keep Chromium's cookie key in the macOS keychain: a self-signed app gets
    // a keychain prompt after every rebuild (the item's partition list names each
    // build's cdhash; only a team ID would stay the same). Cookies are encrypted with
    // a fixed key instead, as Chromium does on Linux without a keyring.
    ("use-mock-keychain", None),
  ]);
  if cfg.custom_home {
    // A parallel copy gets its own Chromium profile; sharing one would hand this
    // launch to the running copy (Chromium's process singleton).
    cef = cef.root_cache_path(cfg.home.join("cef"));
  }
  tauri::Builder::default()
    .runtime(cef)
    .manage(Miso { config: cfg, views: Mutex::new(Views::default()), chat: Default::default() })
    .invoke_handler(tauri::generate_handler![config, webviews_sync, webview_action, set_zoom, set_browser_bounds, focus_view, text_replacements, chat_show, chat_action])
    .setup(move |app| {
      menu::install(app.handle())?;
      let (home, port) = (miso(app.handle()).config.home.clone(), miso(app.handle()).config.port);
      if let Some(c) = chat::Chat::start(app.handle().clone(), home, port) {
        let _ = miso(app.handle()).chat.set(c);
      }
      let mut wb = WindowBuilder::new(app, "main").title("miso").min_inner_size(600.0, 400.0);
      wb = match frame {
        Some(f) => wb.position(f.x, f.y).inner_size(f.w, f.h),
        None => wb.inner_size(1400.0, 900.0).center(),
      };
      let window = wb.build()?;
      window.add_child(WebviewBuilder::new("ui", WebviewUrl::App("index.html".into())).auto_resize())?;

      let h = app.handle().clone();
      window.on_window_event(move |e| {
        if matches!(e, WindowEvent::Moved(_) | WindowEvent::Resized(_)) {
          if let Some(w) = h.get_window("main") {
            let scale = w.scale_factor().unwrap_or(1.0);
            if let (Ok(pos), Ok(size)) = (w.outer_position(), w.inner_size()) {
              let (p, s) = (pos.to_logical::<f64>(scale), size.to_logical::<f64>(scale));
              let _ = h.emit_to(
                "ui",
                "window-frame",
                serde_json::json!({ "x": p.x, "y": p.y, "w": s.width, "h": s.height }),
              );
            }
          }
        }
      });
      Ok(())
    })
    .run(tauri::generate_context!())
    .expect("error while running miso");
}
