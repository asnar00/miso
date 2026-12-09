//! The daemon's core: the state, the terminals and their scrollback, and the event
//! stream every connected interface listens to. Everything that changes state goes
//! through here, whether it came from the HTTP API or the WebSocket.

use crate::gpu;
use crate::prompt;
use crate::state::{Frame, Project, State, Tab, STATUSES};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::{
  collections::{HashMap, HashSet},
  io::{Read, Write},
  path::PathBuf,
  sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
  },
  time::{Duration, SystemTime},
};
use tokio::sync::{broadcast, Notify};

pub const SCROLLBACK: usize = 512 * 1024;
/// The longest misod's update (`claude install`) may hold up the agents.
const UPDATE_LIMIT: Duration = Duration::from_secs(180);
/// A new project's command unless one is given.
pub const DEFAULT_COMMAND: &str = "claude --dangerously-skip-permissions";

/// What every connected interface hears about.
#[derive(Clone, Debug)]
pub enum Event {
  /// The state changed (the connection sends the current state).
  State,
  /// Terminal output; `end` is the project's output offset after this chunk, so a
  /// connection can skip what its replay already covered.
  Pty { project: Arc<str>, end: u64, data: Arc<[u8]> },
  PtyExit { project: Arc<str> },
  /// A webview action for the app: navigate/back/forward/reload/devtools.
  Cmd { op: String, tab: u64, url: Option<String> },
}

struct Pty {
  writer: Box<dyn Write + Send>,
  master: Box<dyn MasterPty + Send>,
  child: Box<dyn Child + Send + Sync>,
  /// Distinguishes this terminal from a later one for the same project.
  generation: u64,
}

/// A project's terminal output so far (the last SCROLLBACK bytes), and the total
/// written since misod started (never reset, so offsets stay comparable).
#[derive(Default)]
pub struct Scrollback {
  pub buf: Vec<u8>,
  pub total: u64,
}

pub struct Config {
  pub home: PathBuf,
  pub port: u16,
  pub gpu: gpu::Settings,
}

impl Config {
  pub fn from_env() -> Config {
    let home = std::env::var_os("MISO_HOME")
      .filter(|h| !h.is_empty())
      .map(PathBuf::from)
      .unwrap_or_else(|| user_home().join(".miso"));
    let port = std::env::var("MISO_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(8720);
    Config { home, port, gpu: gpu::Settings::from_env() }
  }
  pub fn state_path(&self) -> PathBuf {
    self.home.join("state.json")
  }
  pub fn prompts_dir(&self) -> PathBuf {
    self.home.join("prompts")
  }
  pub fn api(&self) -> String {
    format!("http://127.0.0.1:{}", self.port)
  }
}

pub struct Daemon {
  pub config: Config,
  state: Mutex<State>,
  ptys: Mutex<HashMap<String, Pty>>,
  scrollback: Mutex<HashMap<String, Scrollback>>,
  next_generation: Mutex<u64>,
  /// Terminals waiting (just after a boot) for mgr to write this boot's prompts.
  starting: Mutex<HashSet<String>>,
  /// The update command (`claude install`) misod runs once when it starts is running:
  /// local agents start once it's done.
  updating: AtomicBool,
  /// Each project's last requested terminal size.
  sizes: Mutex<HashMap<String, (u16, u16)>>,
  pub events: broadcast::Sender<Event>,
  dirty: Notify,
  /// Required from web-page clients (see server::allowed); kept in $MISO_HOME/token.
  pub token: String,
}

pub fn user_home() -> PathBuf {
  dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

impl Daemon {
  pub fn new(config: Config) -> Arc<Daemon> {
    let first_run = !config.state_path().exists();
    let mut st = State::load(&config.state_path());
    st.api = config.api();
    // No terminal outlives misod, so no agent's last status still holds.
    for p in st.projects.iter_mut() {
      p.status = "unknown".into();
    }
    // first run: start with miso itself, if it's there
    if first_run && st.projects.is_empty() {
      let path = user_home().join("projects").join("miso");
      if path.is_dir() {
        st.projects.push(Project::new("miso".into(), path.to_string_lossy().into(), None, Some(DEFAULT_COMMAND.into())));
        st.active = Some("miso".into());
      }
    }
    // the general-purpose browser tab set: always there, after the projects
    if !st.projects.iter().any(|p| p.browser) {
      let name = ["web", "browser", "internet"].into_iter().find(|n| st.project(n).is_err()).unwrap_or("web-tabs");
      let mut p = Project::new(name.into(), user_home().to_string_lossy().into(), None, None);
      p.browser = true;
      st.projects.push(p);
    }
    gpu::init(&mut st, &config.home, &config.gpu);
    if let Err(e) = st.save(&config.state_path()) {
      eprintln!("misod: can't write {}: {e}", config.state_path().display());
    }
    let token = load_token(&config.home.join("token"));
    let (events, _) = broadcast::channel(4096);
    Arc::new(Daemon {
      config,
      state: Mutex::new(st),
      ptys: Mutex::new(HashMap::new()),
      scrollback: Mutex::new(HashMap::new()),
      next_generation: Mutex::new(0),
      starting: Mutex::new(HashSet::new()),
      updating: AtomicBool::new(false),
      sizes: Mutex::new(HashMap::new()),
      events,
      dirty: Notify::new(),
      token,
    })
  }

  pub fn state(&self) -> State {
    self.state.lock().unwrap().clone()
  }

  /// Change the state; it's saved and broadcast shortly after (changes are batched).
  /// The GPU rules' derived fields are brought up to date after every change.
  pub fn update<T>(&self, f: impl FnOnce(&mut State) -> Result<T, String>) -> Result<T, String> {
    let r = {
      let mut st = self.state.lock().unwrap();
      let r = f(&mut st);
      gpu::enforce(&mut st);
      r?
    };
    self.dirty.notify_one();
    Ok(r)
  }

  /// Saves and broadcasts the state after changes, batching bursts.
  pub async fn saver(self: Arc<Self>) {
    loop {
      self.dirty.notified().await;
      tokio::time::sleep(Duration::from_millis(20)).await;
      self.save();
      let _ = self.events.send(Event::State);
    }
  }

  pub fn save(&self) {
    let st = self.state();
    if let Err(e) = st.save(&self.config.state_path()) {
      eprintln!("misod: can't write {}: {e}", self.config.state_path().display());
    }
  }

  // ------------------------------------------------------------ projects

  pub fn project_add(
    &self,
    name: &str,
    path: Option<&str>,
    host: Option<&str>,
    command: Option<&str>,
    select: bool,
  ) -> Result<(), String> {
    let name = name.trim().to_string();
    if name.is_empty() {
      return Err("empty name".into());
    }
    let host = host.map(str::trim).filter(|h| !h.is_empty()).map(String::from);
    // not given: the default; given but empty: none (just the shell)
    let command = match command {
      None => Some(DEFAULT_COMMAND.to_string()),
      Some(c) => Some(c.trim().to_string()).filter(|c| !c.is_empty()),
    };
    let spec = path.map(str::trim).filter(|p| !p.is_empty());
    if host.is_some() {
      crate::remote::check_name(&name)?;
    }
    // A bare name with no local folder: the project of that name on the fallback host
    // (the mini, as the iTerm2 miso does), if it has one there.
    let mut host = host;
    if host.is_none() && spec.is_none() && !user_home().join("projects").join(&name).is_dir() {
      let fallback = std::env::var("MISO_FALLBACK_HOST").unwrap_or_else(|_| "mini".into());
      if !fallback.is_empty() && crate::remote::available(&self.config.home, &fallback) {
        crate::remote::check_name(&name)?;
        let listed = crate::remote::list(&self.config.home, &fallback, std::time::Duration::from_secs(15))?;
        let has = listed["projects"].as_array().is_some_and(|a| a.iter().any(|p| p.as_str() == Some(name.as_str())));
        if !has {
          return Err(format!("no folder at ~/projects/{name}, and {fallback} has no project {name}"));
        }
        host = Some(fallback);
      }
    }
    let path = match (&host, spec) {
      (Some(_), Some(p)) => p.to_string(),
      (Some(_), None) => format!("~/projects/{name}"),
      (None, spec) => {
        let path = match spec {
          Some(p) if p == "~" || p.starts_with("~/") => user_home().join(p[1..].trim_start_matches('/')),
          Some(p) => PathBuf::from(p),
          None => user_home().join("projects").join(&name),
        };
        if !path.is_dir() {
          return Err(format!("no folder at {}", path.display()));
        }
        path.to_string_lossy().into_owned()
      }
    };
    self.update(|st| {
      if st.projects.iter().any(|p| p.name == name) {
        return Err(format!("{name} is already open"));
      }
      let p = Project::new(name.clone(), path, host, command);
      // before the browser tab set, which stays last
      let at = st.projects.iter().position(|p| p.browser).unwrap_or(st.projects.len());
      st.projects.insert(at, p);
      // Only the + popup selects the new project: an add from an agent or script must not
      // move the keyboard to a new terminal while Ash is typing elsewhere.
      if select || st.active.is_none() {
        st.active = Some(name.clone());
      }
      Ok(())
    })
  }

  pub fn project_select(&self, name: &str) -> Result<(), String> {
    self.update(|st| {
      st.project(name)?;
      st.active = Some(name.to_string());
      gpu::take_on_select(st, name);
      Ok(())
    })
  }

  pub fn project_close(&self, name: &str) -> Result<(), String> {
    self.update(|st| {
      let i = st.projects.iter().position(|p| p.name == name).ok_or(format!("no project {name:?}"))?;
      if st.projects[i].browser {
        return Err(format!("{name} is the browser tab set; it stays (close its tabs instead)"));
      }
      st.projects.remove(i);
      if st.active.as_deref() == Some(name) {
        st.active = st.projects.get(i.min(st.projects.len().saturating_sub(1))).map(|p| p.name.clone());
      }
      Ok(())
    })?;
    if let Some(mut p) = self.ptys.lock().unwrap().remove(name) {
      let _ = p.child.kill();
    }
    self.scrollback.lock().unwrap().remove(name);
    Ok(())
  }

  pub fn project_move(&self, name: &str, to: usize) -> Result<(), String> {
    self.update(|st| {
      let i = st.projects.iter().position(|p| p.name == name).ok_or(format!("no project {name:?}"))?;
      let p = st.projects.remove(i);
      let to = to.min(st.projects.len());
      st.projects.insert(to, p);
      Ok(())
    })
  }

  /// Change a project's settings; None leaves a field as it is. An empty command or
  /// host clears it (a changed command or host applies to the next terminal started).
  pub fn project_set(
    &self,
    name: &str,
    command: Option<&str>,
    host: Option<&str>,
  ) -> Result<(), String> {
    let clean = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
    self.update(|st| {
      let p = st.project_mut(name)?;
      if let Some(c) = command {
        p.command = clean(c);
      }
      if let Some(h) = host {
        p.host = clean(h);
      }
      Ok(())
    })
  }

  pub fn set_status(&self, project: &str, status: &str) -> Result<(), String> {
    if !STATUSES.contains(&status) {
      return Err(format!("status must be one of {}", STATUSES.join(", ")));
    }
    self.update(|st| {
      st.project_mut(project)?.status = status.to_string();
      Ok(())
    })
  }

  /// What the agent's terminal output says (signals.rs). Working and waiting always
  /// apply; a stop (✳ title) doesn't clear waiting, which waits for Ash's input
  /// (pty_write) or the agent starting again.
  fn agent_signal(&self, project: &str, sig: crate::signals::Signal) {
    use crate::signals::Signal;
    let Ok(now) = self.state.lock().unwrap().project(project).map(|p| p.status.clone()) else { return };
    let next = match sig {
      Signal::Working => "working",
      Signal::Waiting => "waiting",
      Signal::Idle if now == "waiting" => return,
      Signal::Idle => "idle",
    };
    if now != next {
      let _ = self.set_status(project, next);
    }
  }

  pub fn set_split(&self, split: f64) -> Result<(), String> {
    if !split.is_finite() {
      return Err("bad split".into());
    }
    self.update(|st| {
      st.split = split.clamp(0.1, 0.9);
      Ok(())
    })
  }

  /// Merge `patch` into the state's `ui` object (the interface's settings, e.g.
  /// `font_size`): a null value removes that key; keys not in `patch` are kept.
  pub fn set_ui(&self, patch: &serde_json::Map<String, serde_json::Value>) -> Result<(), String> {
    self.update(|st| {
      let ui = st.extra.entry("ui").or_insert_with(|| serde_json::Value::Object(Default::default()));
      if !ui.is_object() {
        *ui = serde_json::Value::Object(Default::default());
      }
      let ui = ui.as_object_mut().unwrap();
      for (k, v) in patch {
        if v.is_null() {
          ui.remove(k);
        } else {
          ui.insert(k.clone(), v.clone());
        }
      }
      Ok(())
    })
  }

  pub fn set_window(&self, f: Frame) -> Result<(), String> {
    self.update(|st| {
      if st.window != Some(f) {
        st.window = Some(f);
      }
      Ok(())
    })
  }

  // ------------------------------------------------------------ tabs

  /// Open a tab; `heavy` marks it GPU-heavy (it takes the GPU, see gpu.rs).
  pub fn tab_open(&self, project: &str, url: &str, heavy: bool) -> Result<Tab, String> {
    let url = normalize_url(url)?;
    let id = self.update(|st| {
      if heavy && st.gpu.as_ref().is_some_and(|g| g.tainted) {
        return Err(gpu::taint_message(st.gpu.as_ref().unwrap()));
      }
      let id = st.next_id;
      st.next_id += 1;
      let tab = Tab { id, url, title: String::new(), loading: true, heavy, ..Default::default() };
      let p = st.project_mut(project)?;
      p.tabs.push(tab);
      p.active_tab = Some(id);
      gpu::take(st, id)?;
      Ok(id)
    })?;
    // as it is after the GPU rules
    Ok(self.state.lock().unwrap().tab_mut(id).cloned().expect("just made"))
  }

  pub fn tab_select(&self, project: &str, id: u64) -> Result<(), String> {
    self.update(|st| {
      let p = st.project_mut(project)?;
      let held = p.tabs.iter().find(|t| t.id == id).ok_or(format!("no tab {id} in {project}"))?.held;
      p.active_tab = Some(id);
      if !held {
        let _ = gpu::take(st, id);
      }
      Ok(())
    })
  }

  pub fn tab_close(&self, project: &str, id: u64) -> Result<(), String> {
    self.update(|st| {
      let p = st.project_mut(project)?;
      let i = p.tabs.iter().position(|t| t.id == id).ok_or(format!("no tab {id} in {project}"))?;
      p.tabs.remove(i);
      if p.active_tab == Some(id) {
        p.active_tab = p.tabs.get(i.min(p.tabs.len().saturating_sub(1))).map(|t| t.id);
      }
      Ok(())
    })
  }

  /// Move a tab to position `to` among its project's tabs.
  pub fn tab_move(&self, project: &str, id: u64, to: usize) -> Result<(), String> {
    self.update(|st| {
      let p = st.project_mut(project)?;
      let i = p.tabs.iter().position(|t| t.id == id).ok_or(format!("no tab {id} in {project}"))?;
      let t = p.tabs.remove(i);
      let to = to.min(p.tabs.len());
      p.tabs.insert(to, t);
      Ok(())
    })
  }

  /// Page events reported by the app's webviews.
  pub fn tab_update(&self, id: u64, url: Option<String>, title: Option<String>, loading: Option<bool>) -> Result<(), String> {
    self.update(|st| {
      let t = st.tab_mut(id).ok_or(format!("no tab {id}"))?;
      if let Some(u) = url {
        t.url = u;
      }
      if let Some(x) = title {
        t.title = x;
      }
      if let Some(l) = loading {
        t.loading = l;
      }
      Ok(())
    })
  }

  /// A webview action, carried out by the app (broadcast as `cmd`). Navigating also
  /// records the new url, so a window that starts later opens the tab there.
  /// Navigating, reloading, back and forward load a page: the tab's project takes the
  /// GPU if the tab is heavy (refused while it's tainted) and the tab is no longer held.
  pub fn tab_action(&self, id: u64, op: &str, url: Option<&str>) -> Result<(), String> {
    let url = match op {
      "navigate" => Some(normalize_url(url.ok_or("url needed")?)?),
      "back" | "forward" | "reload" | "devtools" => None,
      _ => return Err(format!("unknown op {op:?}")),
    };
    self.update(|st| {
      st.project_of(id)?;
      if op != "devtools" {
        gpu::take(st, id)?;
      }
      let t = st.tab_mut(id).expect("found above");
      if op != "devtools" {
        t.held = false;
      }
      if let Some(u) = &url {
        t.url = u.clone();
        t.loading = true;
      }
      Ok(())
    })?;
    let _ = self.events.send(Event::Cmd { op: op.to_string(), tab: id, url });
    Ok(())
  }

  /// Load a paused or held tab again (Ash clicked resume): its project takes the GPU.
  pub fn tab_resume(&self, id: u64) -> Result<(), String> {
    self.update(|st| {
      st.project_of(id)?;
      gpu::take(st, id)?;
      st.tab_mut(id).expect("found above").held = false;
      Ok(())
    })
  }

  /// Mark a tab GPU-heavy or not. Newly heavy, it takes the GPU (the latest request wins)
  /// unless the GPU is tainted, when it's just paused.
  pub fn tab_set(&self, id: u64, heavy: bool) -> Result<(), String> {
    self.update(|st| {
      let t = st.tab_mut(id).ok_or(format!("no tab {id}"))?;
      let was = t.heavy;
      t.heavy = heavy;
      if heavy && !was && !t.held {
        let _ = gpu::take(st, id);
      }
      Ok(())
    })
  }

  // ------------------------------------------------------------ terminals

  /// Start the project's terminal unless it's running; returns the scrollback so far
  /// and the output offset it ends at. Holding the scrollback lock while reading means
  /// no output is lost or repeated between the replay and the `pty` events after it.
  pub fn pty_open(self: &Arc<Self>, project: &str, cols: u16, rows: u16) -> Result<(Vec<u8>, u64), String> {
    let running = self.ptys.lock().unwrap().contains_key(project) || self.starting.lock().unwrap().contains(project);
    if !running {
      self.pty_begin(project, cols, rows)?;
    } else {
      self.pty_resize(project, cols, rows);
    }
    let sb = self.scrollback.lock().unwrap();
    Ok(sb.get(project).map(|s| (s.buf.clone(), s.total)).unwrap_or_default())
  }

  pub fn pty_write(&self, project: &str, data: &[u8]) -> Result<(), String> {
    {
      let mut ptys = self.ptys.lock().unwrap();
      let p = ptys.get_mut(project).ok_or("terminal not running")?;
      p.writer.write_all(data).and_then(|_| p.writer.flush()).map_err(|e| e.to_string())?;
    }
    // Ash answering (typing; not the terminal's own replies to queries or focus
    // reports, which start with ESC): the agent is no longer waiting for him (it says
    // when it works again)
    let typed = !data.starts_with(b"\x1b") || data == b"\x1b" || data == b"\x1b\r";
    if typed && self.state.lock().unwrap().project(project).is_ok_and(|p| p.status == "waiting") {
      let _ = self.set_status(project, "idle");
    }
    Ok(())
  }

  pub fn pty_resize(&self, project: &str, cols: u16, rows: u16) {
    if cols == 0 || rows == 0 {
      return;
    }
    self.sizes.lock().unwrap().insert(project.to_string(), (cols, rows));
    if let Some(p) = self.ptys.lock().unwrap().get(project) {
      let _ = p.master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
    }
  }

  /// Run the update command (`$MISO_UPDATE`, default `claude install`; empty: none) in
  /// a login shell, once, as misod starts: every local agent then starts on the latest
  /// claude. Gives up after UPDATE_LIMIT.
  pub fn update_agent(self: &Arc<Self>) {
    let cmd = std::env::var("MISO_UPDATE").unwrap_or_else(|_| "claude install".into());
    if cmd.trim().is_empty() {
      return;
    }
    self.updating.store(true, Ordering::SeqCst);
    let d = self.clone();
    std::thread::spawn(move || {
      eprintln!("misod: updating: {cmd}");
      let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
      let child = std::process::Command::new(&shell)
        .args(["-l", "-c", &cmd])
        .current_dir(user_home())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
      match child {
        Err(e) => eprintln!("misod: can't run {cmd}: {e}"),
        Ok(mut child) => {
          let t0 = std::time::Instant::now();
          loop {
            match child.try_wait() {
              Ok(Some(status)) => {
                let out = child.wait_with_output().map(|o| [o.stdout, o.stderr].concat()).unwrap_or_default();
                let out = String::from_utf8_lossy(&out);
                for line in out.lines().map(str::trim).filter(|l| !l.is_empty()).take(20) {
                  eprintln!("misod: update: {line}");
                }
                eprintln!("misod: update finished ({status}) in {:.1}s", t0.elapsed().as_secs_f32());
                break;
              }
              Ok(None) if t0.elapsed() > UPDATE_LIMIT => {
                let _ = child.kill();
                eprintln!("misod: update took over {}s; going on without it", UPDATE_LIMIT.as_secs());
                break;
              }
              Ok(None) => std::thread::sleep(Duration::from_millis(200)),
              Err(e) => {
                eprintln!("misod: update: {e}");
                break;
              }
            }
          }
        }
      }
      d.updating.store(false, Ordering::SeqCst);
    });
  }

  /// Start the terminal now, or, while misod's update runs or just after a boot when
  /// mgr hasn't yet written this boot's restart prompts, once they're done (or WAIT has
  /// passed for the prompts), as claude-start does.
  fn pty_begin(self: &Arc<Self>, name: &str, cols: u16, rows: u16) -> Result<(), String> {
    let project = self.state.lock().unwrap().project(name)?.clone();
    if project.browser {
      return Err(format!("{name} is the browser tab set; it has no terminal"));
    }
    self.sizes.lock().unwrap().insert(name.to_string(), (cols, rows));
    let dir = self.config.prompts_dir();
    let boot = prompt::boot_time();
    let local_agent = project.command.is_some() && project.host.is_none();
    let boot_wait = move |d: &Daemon| local_agent && prompt::should_wait(&d.config.prompts_dir(), SystemTime::now(), boot);
    let update_wait = move |d: &Daemon| local_agent && d.updating.load(Ordering::SeqCst);
    if !boot_wait(self) && !update_wait(self) {
      return self.pty_start(name, cols, rows);
    }
    self.starting.lock().unwrap().insert(name.to_string());
    if update_wait(self) {
      self.output(name, "miso: updating claude\u{2026}\r\n".as_bytes());
    }
    let (d, name) = (self.clone(), name.to_string());
    std::thread::spawn(move || {
      while update_wait(&d) {
        std::thread::sleep(Duration::from_millis(250));
      }
      if boot_wait(&d) {
        d.output(&name, "miso: waiting for mgr's boot agent\u{2026}\r\n".as_bytes());
      }
      let t0 = std::time::Instant::now();
      while t0.elapsed() < prompt::WAIT && prompt::should_wait(&dir, SystemTime::now(), boot) {
        std::thread::sleep(Duration::from_secs(1));
      }
      let (cols, rows) = d.sizes.lock().unwrap().get(&name).copied().unwrap_or((cols, rows));
      if let Err(e) = d.pty_start(&name, cols, rows) {
        eprintln!("misod: can't start the terminal for {name}: {e}");
      }
      d.starting.lock().unwrap().remove(&name);
      if !d.ptys.lock().unwrap().contains_key(&name) {
        let _ = d.events.send(Event::PtyExit { project: name.into() });
      }
    });
    Ok(())
  }

  /// Output that isn't the terminal's (a note from misod), into its scrollback.
  fn output(&self, name: &str, data: &[u8]) {
    let mut sbs = self.scrollback.lock().unwrap();
    let sb = sbs.entry(name.to_string()).or_default();
    sb.buf.extend_from_slice(data);
    sb.total += data.len() as u64;
    let _ = self.events.send(Event::Pty { project: name.into(), end: sb.total, data: data.into() });
  }

  fn pty_start(self: &Arc<Self>, name: &str, cols: u16, rows: u16) -> Result<(), String> {
    let project = self.state.lock().unwrap().project(name)?.clone();
    // A one-shot restart prompt, for a local project's agent (see prompt.rs).
    let restart_prompt = match (&project.command, &project.host) {
      (Some(_), None) => prompt::take(&self.config.prompts_dir(), name, SystemTime::now(), prompt::boot_time()),
      _ => None,
    };
    let size = PtySize { rows: rows.max(2), cols: cols.max(2), pixel_width: 0, pixel_height: 0 };
    let pair = native_pty_system().openpty(size).map_err(|e| e.to_string())?;
    // a remote project's terminal is its connect command (remote.rs)
    let mut cmd = match &project.host {
      Some(_) => crate::remote::command(&self.config.home, &project)?,
      None => CommandBuilder::new_default_prog(),
    };
    let cwd = PathBuf::from(&project.path);
    cmd.cwd(if project.host.is_none() && cwd.is_dir() { cwd } else { user_home() });
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    cmd.env("MISO_PROJECT", &project.name);
    cmd.env("MISO_STATE", self.config.state_path());
    cmd.env("MISO_API", self.config.api());
    // Without mgr's prompt, a plain claude agent continues with RESUME (prompt.rs).
    let resume = match (&project.host, &project.command, &restart_prompt) {
      (None, Some(c), None) => prompt::resume_line(c),
      _ => None,
    };
    if let Some(p) = &restart_prompt {
      cmd.env("MISO_PROMPT", p);
      eprintln!("misod: starting {name}'s agent with its restart prompt");
    } else if resume.is_some() {
      cmd.env("MISO_PROMPT", prompt::RESUME);
    }
    let child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
    let mut writer = pair.master.take_writer().map_err(|e| e.to_string())?;
    // a remote project's command runs on the host (remote.rs), not typed here
    if let (None, Some(c)) = (&project.host, &project.command) {
      let line = resume.clone().unwrap_or_else(|| prompt::command_line(c, restart_prompt.is_some()));
      let _ = writer.write_all(format!("{line}\r").as_bytes());
    }
    let generation = {
      let mut g = self.next_generation.lock().unwrap();
      *g += 1;
      *g
    };
    {
      // A fresh terminal starts with an empty scrollback (the offset carries on).
      let mut sb = self.scrollback.lock().unwrap();
      sb.entry(name.to_string()).or_default().buf.clear();
    }
    self
      .ptys
      .lock()
      .unwrap()
      .insert(name.to_string(), Pty { writer, master: pair.master, child, generation });
    eprintln!("misod: terminal started for {name} (pid {:?})", self.pid_of(name));

    let (d, name): (Arc<Daemon>, Arc<str>) = (self.clone(), name.into());
    std::thread::spawn(move || {
      let mut buf = vec![0u8; 16384];
      let mut shows = crate::remote::ShowScanner::default();
      let mut signals = crate::signals::Scanner::default();
      loop {
        let n = match reader.read(&mut buf) {
          Ok(0) | Err(_) => break,
          Ok(n) => n,
        };
        for r in shows.feed(&buf[..n]) {
          match crate::remote::show(&d, &name, &r) {
            Ok(what) => eprintln!("misod: show from {name}'s terminal: {} in {what}", r.url),
            Err(e) => eprintln!("misod: show from {name}'s terminal: {e}"),
          }
        }
        if let Some(sig) = signals.feed(&buf[..n]).pop() {
          d.agent_signal(&name, sig);
        }
        let mut sbs = d.scrollback.lock().unwrap();
        let Some(sb) = sbs.get_mut(&*name) else { break }; // project closed
        sb.buf.extend_from_slice(&buf[..n]);
        if sb.buf.len() > SCROLLBACK {
          let cut = sb.buf.len() - SCROLLBACK;
          sb.buf.drain(..cut);
        }
        sb.total += n as u64;
        // sent under the lock, so events are in offset order
        let _ = d.events.send(Event::Pty { project: name.clone(), end: sb.total, data: buf[..n].into() });
      }
      let mut ptys = d.ptys.lock().unwrap();
      if ptys.get(&*name).is_some_and(|p| p.generation == generation) {
        if let Some(mut p) = ptys.remove(&*name) {
          let _ = p.child.wait();
        }
      }
      let current = !ptys.contains_key(&*name);
      drop(ptys);
      eprintln!("misod: terminal for {name} ended");
      if current {
        // no terminal, so no agent
        let _ = d.update(|st| {
          if let Ok(p) = st.project_mut(&name) {
            p.status = "unknown".into();
          }
          Ok(())
        });
      }
      let _ = d.events.send(Event::PtyExit { project: name });
    });
    Ok(())
  }

  pub fn pid_of(&self, project: &str) -> Option<u32> {
    self.ptys.lock().unwrap().get(project).and_then(|p| p.child.process_id())
  }

  /// End every terminal (misod is stopping).
  pub fn shutdown(&self) {
    for (_, mut p) in self.ptys.lock().unwrap().drain() {
      let _ = p.child.kill();
    }
  }
}

/// The token in `path`, made (random, readable only by this user) if there isn't one.
/// Kept across restarts, so an interface that reconnects still has the right one.
fn load_token(path: &std::path::Path) -> String {
  if let Ok(t) = std::fs::read_to_string(path) {
    if t.trim().len() >= 32 {
      return t.trim().to_string();
    }
  }
  let mut bytes = [0u8; 24];
  let random = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes));
  if random.is_err() {
    // no /dev/urandom (Windows): the std hasher's random keys
    use std::hash::{BuildHasher, Hasher};
    for chunk in bytes.chunks_mut(8) {
      let mut h = std::collections::hash_map::RandomState::new().build_hasher();
      h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
      chunk.copy_from_slice(&h.finish().to_le_bytes()[..chunk.len()]);
    }
  }
  let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
  let mut opts = std::fs::OpenOptions::new();
  opts.write(true).create(true).truncate(true);
  #[cfg(unix)]
  std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
  match opts.open(path).and_then(|mut f| f.write_all(token.as_bytes())) {
    Ok(()) => {}
    Err(e) => eprintln!("misod: can't write {}: {e}", path.display()),
  }
  token
}

/// What the user typed in a URL bar (or an agent passed) as a URL: full URLs as they
/// are, hosts get a scheme, anything else becomes a search.
pub fn normalize_url(url: &str) -> Result<String, String> {
  let u = url.trim();
  if u.is_empty() {
    return Err("empty url".into());
  }
  let out = if u.contains("://") || u.starts_with("about:") || u.starts_with("data:") {
    u.to_string()
  } else if u.starts_with("localhost") || u.starts_with("127.") {
    format!("http://{u}")
  } else if u.contains('.') && !u.contains(' ') {
    format!("https://{u}")
  } else {
    let q: String = url::form_urlencoded::byte_serialize(u.as_bytes()).collect();
    format!("https://www.google.com/search?q={q}")
  };
  url::Url::parse(&out).map_err(|e| format!("bad url {out:?}: {e}"))?;
  Ok(out)
}
