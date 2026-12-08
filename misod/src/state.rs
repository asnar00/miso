//! The state: projects, their tabs, the selected project, the split and the window
//! frame. Kept in `$MISO_HOME/state.json`, rewritten atomically on every change.
//! Fields this version doesn't know about are kept (`extra`), so a newer piece can add
//! fields without an older one dropping them.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

pub const STATUSES: [&str; 4] = ["working", "waiting", "idle", "unknown"];

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Tab {
  pub id: u64,
  pub url: String,
  #[serde(default)]
  pub title: String,
  #[serde(default)]
  pub loading: bool,
  /// Another heavy project holds the GPU, or the GPU is tainted: no page (derived, see
  /// gpu::enforce).
  #[serde(default)]
  pub paused: bool,
  /// Held since boot: no page until its agent loads one or Ash resumes it.
  #[serde(default)]
  pub held: bool,
  /// GPU-heavy: subject to the GPU rules (gpu.rs). Marked by whoever opens it, or Ash.
  #[serde(default)]
  pub heavy: bool,
  #[serde(flatten)]
  pub extra: Map<String, Value>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Project {
  pub name: String,
  pub path: String,
  /// null for local; an ssh destination for a remote project.
  #[serde(default)]
  pub host: Option<String>,
  /// Typed into a new terminal once it starts, e.g. "claude".
  #[serde(default)]
  pub command: Option<String>,
  /// The general-purpose browser tab set: tabs and no terminal (misod keeps one).
  #[serde(default, skip_serializing_if = "is_false")]
  pub browser: bool,
  /// The agent's status: working | waiting | idle | unknown.
  #[serde(default = "unknown")]
  pub status: String,
  #[serde(default)]
  pub tabs: Vec<Tab>,
  #[serde(default)]
  pub active_tab: Option<u64>,
  #[serde(flatten)]
  pub extra: Map<String, Value>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct Frame {
  pub x: f64,
  pub y: f64,
  pub w: f64,
  pub h: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct State {
  /// Written for agents reading the file; set from MISO_PORT on load.
  #[serde(default)]
  pub api: String,
  /// Name of the selected project.
  #[serde(default)]
  pub active: Option<String>,
  /// Fraction of the window width given to the terminal.
  #[serde(default = "default_split")]
  pub split: f64,
  #[serde(default)]
  pub window: Option<Frame>,
  #[serde(default = "one")]
  pub next_id: u64,
  #[serde(default)]
  pub projects: Vec<Project>,
  /// The GPU rules' state (see gpu.rs); absent in a state from before them.
  #[serde(default)]
  pub gpu: Option<crate::gpu::Gpu>,
  #[serde(flatten)]
  pub extra: Map<String, Value>,
}

fn is_false(b: &bool) -> bool {
  !*b
}

fn unknown() -> String {
  "unknown".into()
}
fn default_split() -> f64 {
  0.45
}
fn one() -> u64 {
  1
}

impl Default for State {
  fn default() -> Self {
    State {
      api: String::new(),
      active: None,
      split: default_split(),
      window: None,
      next_id: 1,
      projects: vec![],
      gpu: None,
      extra: Map::new(),
    }
  }
}

impl Project {
  pub fn new(name: String, path: String, host: Option<String>, command: Option<String>) -> Self {
    Project {
      name,
      path,
      host,
      command,
      browser: false,
      status: unknown(),
      tabs: vec![],
      active_tab: None,
      extra: Map::new(),
    }
  }
}

impl State {
  pub fn project(&self, name: &str) -> Result<&Project, String> {
    self.projects.iter().find(|p| p.name == name).ok_or(format!("no project {name:?}"))
  }
  pub fn project_mut(&mut self, name: &str) -> Result<&mut Project, String> {
    self.projects.iter_mut().find(|p| p.name == name).ok_or(format!("no project {name:?}"))
  }
  /// The name of the project a tab is in.
  pub fn project_of(&self, id: u64) -> Result<String, String> {
    self.projects.iter().find(|p| p.tabs.iter().any(|t| t.id == id)).map(|p| p.name.clone()).ok_or(format!("no tab {id}"))
  }
  pub fn tab_mut(&mut self, id: u64) -> Option<&mut Tab> {
    self.projects.iter_mut().flat_map(|p| p.tabs.iter_mut()).find(|t| t.id == id)
  }

  /// Read the state file; a missing or unreadable file gives a fresh state.
  pub fn load(path: &Path) -> State {
    let mut st: State = match std::fs::read(path) {
      Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
        eprintln!("misod: {} unreadable ({e}); starting fresh", path.display());
        let _ = std::fs::copy(path, path.with_extension("json.bad"));
        State::default()
      }),
      Err(_) => State::default(),
    };
    // Nothing is loading until a window reports it.
    for t in st.projects.iter_mut().flat_map(|p| p.tabs.iter_mut()) {
      t.loading = false;
    }
    let max_id = st.projects.iter().flat_map(|p| p.tabs.iter()).map(|t| t.id).max().unwrap_or(0);
    st.next_id = st.next_id.max(max_id + 1);
    if st.active.as_ref().is_none_or(|a| !st.projects.iter().any(|p| &p.name == a)) {
      st.active = st.projects.first().map(|p| p.name.clone());
    }
    st
  }

  /// Write the state file atomically (temporary file, then rename).
  pub fn save(&self, path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
      std::fs::create_dir_all(dir)?;
    }
    let tmp: PathBuf = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
    std::fs::rename(&tmp, path)
  }
}
