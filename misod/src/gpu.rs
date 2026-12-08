//! The GPU rules, ported from the iTerm2 miso (~/projects/mgr/miso): WebGPU pages have
//! hung this Mac's GPU and crashed it (ftr/design/reboot-hunt.md), so
//!
//! - a tab is GPU-heavy only when it's marked so (`heavy`: by the agent that opens it,
//!   `/open?heavy=true`, or by Ash, right-clicking it); other tabs are never paused or
//!   held;
//! - at most one project's heavy tabs are live at a time: it holds the GPU
//!   (`state.gpu.holder`); every other project's heavy tabs are `paused` (the app closes
//!   their webviews and shows a placeholder). The latest request wins: opening,
//!   navigating, reloading, selecting or resuming a heavy tab takes the GPU;
//! - after a GPU recovery the GPU is tainted (`miso gpu --json`, polled): every heavy
//!   tab is paused and loading one is refused until the taint is cleared;
//! - on the first misod start after the machine boots, every heavy tab is `held`: it
//!   stays unloaded until its agent loads a page in it or Ash clicks resume, so a page
//!   that crashed the Mac can't reload itself.
//!
//! `paused` is derived (see `enforce`, run after every state change); `held` and
//! `holder` are the state.

use crate::state::State;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{path::PathBuf, time::Duration};

/// `state.gpu`.
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
pub struct Gpu {
  /// The project whose heavy tabs are live, if any.
  #[serde(default)]
  pub holder: Option<String>,
  /// A GPU recovery happened this boot: heavy pages are refused until it's cleared.
  #[serde(default)]
  pub tainted: bool,
  #[serde(default)]
  pub reasons: Vec<String>,
  #[serde(default)]
  pub recoveries: u64,
  #[serde(default)]
  pub resets: u64,
  #[serde(default)]
  pub since: Value,
  /// Whether the taint check (`miso gpu --json`) is available on this machine.
  #[serde(default)]
  pub checked: bool,
  #[serde(flatten)]
  pub extra: Map<String, Value>,
}

/// Where the GPU settings come from (environment, for tests and other machines).
#[derive(Clone, Debug)]
pub struct Settings {
  /// The iTerm2 miso's command, run as `<cmd> gpu --json`; None: no taint check.
  pub cmd: Option<PathBuf>,
  pub poll: Duration,
  /// Seconds since the epoch the machine booted at, if known.
  pub boot_time: Option<u64>,
}

impl Settings {
  /// MISO_GPU_CMD (empty: no taint check; default ~/projects/mgr/miso/miso if it's
  /// there), MISO_GPU_POLL (seconds, default 10), MISO_BOOT_TIME (default: the
  /// system's).
  pub fn from_env() -> Settings {
    let mgr = crate::daemon::user_home().join("projects/mgr/miso");
    let cmd = match std::env::var_os("MISO_GPU_CMD") {
      Some(c) if c.is_empty() => None,
      Some(c) => Some(PathBuf::from(c)),
      None => Some(mgr.join("miso")).filter(|p| p.is_file()),
    };
    let poll = std::env::var("MISO_GPU_POLL")
      .ok()
      .and_then(|s| s.parse::<f64>().ok())
      .filter(|s| *s > 0.0)
      .map(Duration::from_secs_f64)
      .unwrap_or(Duration::from_secs(10));
    let boot_time = match std::env::var("MISO_BOOT_TIME") {
      Ok(s) => s.parse().ok(),
      Err(_) => system_boot_time(),
    };
    Settings { cmd, poll, boot_time }
  }

}

/// When the machine booted (seconds since the epoch): `kern.boottime` on macOS and the
/// BSDs, `btime` in /proc/stat on Linux; None elsewhere (no boot holds).
fn system_boot_time() -> Option<u64> {
  if let Ok(stat) = std::fs::read_to_string("/proc/stat") {
    return stat.lines().find_map(|l| l.strip_prefix("btime ")).and_then(|s| s.trim().parse().ok());
  }
  let out = std::process::Command::new("/usr/sbin/sysctl").args(["-n", "kern.boottime"]).output().ok()?;
  let s = String::from_utf8_lossy(&out.stdout);
  let rest = &s[s.find("sec = ")? + 6..];
  rest[..rest.find(|c: char| !c.is_ascii_digit())?].parse().ok()
}

/// Set up the GPU state at misod start, and hold every heavy tab if this is the first
/// start since the machine booted (the boot time is remembered in `$MISO_HOME/booted`).
pub fn init(st: &mut State, home: &std::path::Path, s: &Settings) {
  gpu_mut(st);
  if let Some(boot) = s.boot_time {
    let marker = home.join("booted");
    let seen: Option<u64> = std::fs::read_to_string(&marker).ok().and_then(|m| m.trim().parse().ok());
    // kern.boottime can drift by a second or so with clock adjustments
    if seen.is_none_or(|m| m.abs_diff(boot) > 5) {
      let mut n = 0;
      for t in st.projects.iter_mut().flat_map(|p| p.tabs.iter_mut()).filter(|t| t.heavy) {
        t.held = true;
        n += 1;
      }
      gpu_mut(st).holder = None;
      eprintln!("misod: first start since boot: holding {n} heavy tab(s) until loaded or resumed");
      if let Err(e) = std::fs::write(&marker, format!("{boot}\n")) {
        eprintln!("misod: can't write {}: {e}", marker.display());
      }
    }
  }
  enforce(st);
}

pub fn gpu_mut(st: &mut State) -> &mut Gpu {
  st.gpu.get_or_insert_with(Gpu::default)
}

/// Make the derived fields match the rules: tabs that aren't heavy are never paused or
/// held; while tainted nobody holds the GPU; a heavy tab is paused unless its project
/// holds the GPU. Run after every state change.
pub fn enforce(st: &mut State) {
  let g = gpu_mut(st);
  if g.tainted {
    g.holder = None;
  }
  let mut holder = g.holder.clone();
  if holder.as_ref().is_some_and(|h| !st.projects.iter().any(|p| &p.name == h && p.tabs.iter().any(|t| t.heavy))) {
    holder = None;
  }
  gpu_mut(st).holder = holder.clone();
  for p in st.projects.iter_mut() {
    let holds = holder.as_deref() == Some(p.name.as_str());
    for t in p.tabs.iter_mut() {
      t.paused = t.heavy && !holds;
      if !t.heavy {
        t.held = false;
      }
      if t.paused || t.held {
        t.loading = false;
      }
    }
  }
}

/// Why heavy pages are refused while tainted.
pub fn taint_message(g: &Gpu) -> String {
  let why = if g.reasons.is_empty() { "a GPU recovery".to_string() } else { g.reasons.join("; ") };
  format!(
    "the GPU is tainted ({why}): GPU-heavy pages are held until the next boot, or until Ash runs `miso gpu clear`"
  )
}

/// Tab `id` wants its page live (an agent opened, navigated or reloaded it, or Ash
/// selected or resumed it): if it's heavy its project takes the GPU, pausing every other
/// project's heavy tabs. Refused while the GPU is tainted.
pub fn take(st: &mut State, id: u64) -> Result<(), String> {
  let project = st.project_of(id)?;
  if !st.tab_mut(id).is_some_and(|t| t.heavy) {
    return Ok(());
  }
  let g = gpu_mut(st);
  if g.tainted {
    return Err(taint_message(g));
  }
  if g.holder.as_deref() != Some(project.as_str()) {
    eprintln!("misod: {project} takes the GPU (was {:?})", g.holder);
    g.holder = Some(project);
  }
  Ok(())
}

/// Ash selected `project`: it takes the GPU if its selected tab is heavy and not held;
/// never an error (while tainted the page just stays paused).
pub fn take_on_select(st: &mut State, project: &str) {
  let tab = st.project(project).ok().and_then(|p| p.tabs.iter().find(|t| Some(t.id) == p.active_tab)).filter(|t| !t.held).map(|t| t.id);
  if let Some(id) = tab {
    let _ = take(st, id);
  }
}

/// A summary for `/gpu` and `/health`.
pub fn summary(st: &State) -> Value {
  let g = st.gpu.clone().unwrap_or_default();
  let heavy: Vec<Value> = st
    .projects
    .iter()
    .filter(|p| p.tabs.iter().any(|t| t.heavy))
    .map(|p| {
      let n = |f: &dyn Fn(&crate::state::Tab) -> bool| p.tabs.iter().filter(|t| t.heavy && f(t)).count();
      serde_json::json!({
        "name": p.name,
        "live": n(&|t| !t.paused && !t.held),
        "paused": n(&|t| t.paused),
        "held": n(&|t| t.held),
      })
    })
    .collect();
  serde_json::json!({
    "holder": g.holder,
    "tainted": g.tainted,
    "reasons": g.reasons,
    "recoveries": g.recoveries,
    "resets": g.resets,
    "since": g.since,
    "checked": g.checked,
    "heavy": heavy,
  })
}

/// Run `<cmd> gpu --json` once: Some(the reply) if it answered with JSON.
async fn check(cmd: &std::path::Path) -> Option<Value> {
  let run = tokio::process::Command::new(cmd)
    .args(["gpu", "--json"])
    .stdin(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .kill_on_drop(true)
    .output();
  let out = tokio::time::timeout(Duration::from_secs(10), run).await.ok()?.ok()?;
  if !out.status.success() {
    return None;
  }
  serde_json::from_slice(&out.stdout).ok()
}

/// Polls the taint every `poll` and puts it in the state. If the check fails, the last
/// answer stands (a taint isn't lifted because the check broke).
pub async fn poll(d: std::sync::Arc<crate::daemon::Daemon>) {
  let s = d.config.gpu.clone();
  let Some(cmd) = s.cmd else {
    eprintln!("misod: no GPU taint check (MISO_GPU_CMD empty or ~/projects/mgr/miso/miso missing)");
    return;
  };
  let mut failing = false;
  loop {
    match check(&cmd).await {
      Some(v) => {
        failing = false;
        let tainted = v.get("tainted").and_then(Value::as_bool).unwrap_or(false);
        let reasons: Vec<String> = v
          .get("reasons")
          .and_then(Value::as_array)
          .map(|a| a.iter().map(|r| r.as_str().map(String::from).unwrap_or_else(|| r.to_string())).collect())
          .unwrap_or_default();
        let num = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
        let (recoveries, resets, since) = (num("recoveries"), num("resets"), v.get("since").cloned().unwrap_or(Value::Null));
        let changed = {
          let st = d.state();
          let g = st.gpu.unwrap_or_default();
          !g.checked || g.tainted != tainted || g.reasons != reasons || g.recoveries != recoveries
            || g.resets != resets || g.since != since
        };
        if changed {
          let _ = d.update(|st| {
            let g = gpu_mut(st);
            if g.tainted != tainted {
              eprintln!("misod: GPU {}", if tainted { format!("tainted: {}", reasons.join("; ")) } else { "taint cleared".into() });
            }
            g.checked = true;
            g.tainted = tainted;
            g.reasons = reasons;
            g.recoveries = recoveries;
            g.resets = resets;
            g.since = since;
            Ok(())
          });
        }
      }
      None => {
        if !failing {
          eprintln!("misod: GPU taint check ({} gpu --json) failed; keeping the last answer", cmd.display());
          failing = true;
        }
      }
    }
    tokio::time::sleep(s.poll).await;
  }
}
