//! Remote projects: a project with `host` set runs its agent on another machine. Its
//! terminal is a connect command (ssh to the host, attaching to a session there that
//! outlives the connection: dtach, else tmux), run under `misod connect`, which
//! reconnects with backoff whenever the connection drops. Also: `show` from a remote
//! agent (an iTerm2-style escape sequence in the terminal's output), and listing the
//! projects on a host. Contract: design/misod.md, "Remote projects".
//!
//! Which connect command a host gets, first match wins:
//! 1. `MISO_CONNECT` (environment): a shell command used for every host (tests).
//! 2. `$MISO_HOME/hosts.json`: `{"<host>": {"connect": "...", "list": "..."}}`.
//! 3. host `mini` when `~/.local/bin/mini` exists: `mini --chat <project>` (that script
//!    knows the address and attaches with `deskattach` on the mini).
//! 4. any other host is an ssh destination: `ssh -t <host>` + dtach (or tmux) attach.
//!
//! Connect and list commands are run by `sh -c` with MISO_HOST, MISO_PROJECT,
//! MISO_REMOTE_PATH and MISO_COMMAND in their environment (so they need no quoting).

use crate::daemon::Daemon;
use crate::state::Project;
use base64::Engine as _;
use portable_pty::CommandBuilder;
use serde_json::Value;
use std::{
  io::{Read, Write},
  path::{Path, PathBuf},
  process::{Command, Stdio},
  sync::Arc,
  time::{Duration, Instant},
};

const KEEPALIVE: &str = "-o ServerAliveInterval=10 -o ServerAliveCountMax=3 -o ConnectTimeout=10";
/// Lists, on the host, the live dtach chats and the git checkouts in ~/projects and ~.
/// No quotes or globs, so it survives any wrapper (the mini script wraps it in "...").
const LIST_SCRIPT: &str =
  "ls -1 ~/.dtach 2>/dev/null; find ~/projects ~ -mindepth 2 -maxdepth 2 -name .git 2>/dev/null";

fn mini_script() -> PathBuf {
  crate::daemon::user_home().join(".local/bin/mini")
}

/// Project names used on a host: they go into socket names and remote commands.
pub fn check_name(name: &str) -> Result<(), String> {
  let ok = !name.is_empty()
    && !name.starts_with('-')
    && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
  if ok {
    Ok(())
  } else {
    Err(format!("bad remote project name {name:?} (letters, digits, . _ - only)"))
  }
}

fn hosts_file(home: &Path, host: &str, key: &str) -> Option<String> {
  let v: Value = serde_json::from_slice(&std::fs::read(home.join("hosts.json")).ok()?).ok()?;
  v.get(host)?.get(key)?.as_str().map(String::from)
}

/// Single-quote for a POSIX shell.
pub fn shq(s: &str) -> String {
  format!("'{}'", s.replace('\'', r"'\''"))
}

/// A path for a remote shell: `~/x y` becomes `~/'x y'` so the tilde still expands.
fn remote_path(p: &str) -> String {
  match p.strip_prefix("~/") {
    Some(rest) => format!("~/{}", shq(rest)),
    None if p == "~" => "~".into(),
    None => shq(p),
  }
}

/// What the remote login shell runs for a generic ssh host: attach to (or start) the
/// project's session, in dtach if the host has it, else tmux, else a plain shell.
pub fn remote_attach(name: &str, path: &str, command: Option<&str>) -> String {
  let run = match command {
    Some(c) => format!("{c}; exec \"$SHELL\" -l"),
    None => "exec \"$SHELL\" -l".into(),
  };
  let run = shq(&run);
  let script = format!(
    "cd {path} 2>/dev/null || cd ~/{n} 2>/dev/null || cd; \
     if command -v dtach >/dev/null 2>&1; then mkdir -p ~/.dtach; \
     exec dtach -A ~/.dtach/{n}.sock -E -r winch \"$SHELL\" -lc {run}; \
     elif command -v tmux >/dev/null 2>&1; then exec tmux new-session -A -s miso-{n} \"$SHELL\" -lc {run}; \
     else echo 'miso: no dtach or tmux here: this session ends with the connection' >&2; exec \"$SHELL\" -lc {run}; fi",
    path = remote_path(path),
    n = name,
  );
  format!("exec \"$SHELL\" -lc {}", shq(&script))
}

/// The shell command that connects a remote project's terminal (run once per attempt).
pub fn connect_shell(home: &Path, host: &str) -> String {
  if let Some(c) = std::env::var("MISO_CONNECT").ok().filter(|c| !c.trim().is_empty()) {
    return c;
  }
  if let Some(c) = hosts_file(home, host, "connect") {
    return c;
  }
  if host == "mini" && mini_script().is_file() {
    return format!("exec {} --chat \"$MISO_PROJECT\"", shq(&mini_script().to_string_lossy()));
  }
  format!("exec ssh -t {KEEPALIVE} \"$MISO_HOST\" \"$MISO_REMOTE_CMD\"")
}

/// The pty command for a remote project: this binary's `connect` subcommand, which
/// runs the connect command and reconnects when it drops.
pub fn command(home: &Path, p: &Project) -> Result<CommandBuilder, String> {
  let host = p.host.as_deref().unwrap_or_default();
  check_name(&p.name)?;
  let exe = std::env::current_exe().map_err(|e| format!("can't find misod's binary: {e}"))?;
  let mut cmd = CommandBuilder::new(exe);
  cmd.arg("connect");
  cmd.arg(host);
  cmd.arg(connect_shell(home, host));
  cmd.env("MISO_HOST", host);
  cmd.env("MISO_REMOTE_PATH", &p.path);
  cmd.env("MISO_COMMAND", p.command.as_deref().unwrap_or(""));
  cmd.env("MISO_REMOTE_CMD", remote_attach(&p.name, &p.path, p.command.as_deref()));
  Ok(cmd)
}

// ---------------------------------------------------------------- misod connect

/// `misod connect <host> <shell command>`: runs inside the project's terminal. Runs
/// the command; when it ends, says so and runs it again: after a backoff (1 s, doubling
/// to 30 s, reset by a connection that lasted a minute) if it failed, or after a key
/// press if it ended cleanly (the remote session was closed on purpose). Any key skips
/// the wait; ctrl-C or ctrl-D during the wait closes the terminal.
pub fn connect_main(args: &[String]) -> i32 {
  let (Some(host), Some(shell)) = (args.first(), args.get(1)) else {
    eprintln!("usage: misod connect <host> <shell command>");
    return 2;
  };
  let term = tty::Saved::new();
  tty::ignore_interrupts();
  let mut backoff = 1u64;
  loop {
    let began = Instant::now();
    let status = shell_command(shell).status();
    term.restore();
    if began.elapsed() > Duration::from_secs(60) {
      backoff = 1;
    }
    let code = match status {
      Ok(s) => s.code(),
      Err(e) => {
        say(&format!("can't run the connect command: {e}"));
        None
      }
    };
    let go = if code == Some(0) {
      say(&format!("the session on {host} ended; any key starts it again, ctrl-C closes"));
      tty::wait_key(&term, None)
    } else {
      let why = code.map_or("killed".to_string(), |c| format!("exit {c}"));
      say(&format!(
        "lost the connection to {host} ({why}); reconnecting in {backoff}s (any key: now, ctrl-C: stop)"
      ));
      let go = tty::wait_key(&term, Some(Duration::from_secs(backoff)));
      backoff = (backoff * 2).min(30);
      go
    };
    if !go {
      return 0;
    }
    say(&format!("connecting to {host}…"));
  }
}

fn say(msg: &str) {
  let mut out = std::io::stdout();
  let _ = write!(out, "\r\n\x1b[2m[miso: {msg}]\x1b[0m\r\n");
  let _ = out.flush();
}

fn shell_command(shell: &str) -> Command {
  #[cfg(unix)]
  {
    let mut c = Command::new("/bin/sh");
    c.arg("-c").arg(shell);
    use std::os::unix::process::CommandExt;
    // the connect command gets ctrl-C back (ignored signals survive exec)
    unsafe {
      c.pre_exec(|| {
        libc::signal(libc::SIGINT, libc::SIG_DFL);
        libc::signal(libc::SIGQUIT, libc::SIG_DFL);
        Ok(())
      });
    }
    c
  }
  #[cfg(not(unix))]
  {
    let mut c = Command::new("cmd");
    c.arg("/C").arg(shell);
    c
  }
}

#[cfg(unix)]
mod tty {
  use std::time::{Duration, Instant};

  /// The terminal's mode when `misod connect` started, put back after each attempt (a
  /// killed ssh can leave it raw).
  pub struct Saved(Option<libc::termios>);

  impl Saved {
    pub fn new() -> Saved {
      unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        Saved((libc::tcgetattr(0, &mut t) == 0).then_some(t))
      }
    }
    pub fn restore(&self) {
      if let Some(t) = &self.0 {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, t) };
      }
    }
  }

  pub fn ignore_interrupts() {
    unsafe {
      libc::signal(libc::SIGINT, libc::SIG_IGN);
      libc::signal(libc::SIGQUIT, libc::SIG_IGN);
    }
  }

  /// Waits for a key (true) or the timeout (true); ctrl-C / ctrl-D / end of input: false.
  pub fn wait_key(saved: &Saved, timeout: Option<Duration>) -> bool {
    if let Some(t) = &saved.0 {
      let mut raw = *t;
      unsafe {
        libc::cfmakeraw(&mut raw);
        libc::tcsetattr(0, libc::TCSANOW, &raw);
      }
    }
    let deadline = timeout.map(|t| Instant::now() + t);
    let go = loop {
      let ms = match deadline {
        Some(d) => {
          let left = d.saturating_duration_since(Instant::now());
          if left.is_zero() {
            break true;
          }
          left.as_millis().min(i32::MAX as u128) as i32
        }
        None => -1,
      };
      let mut fd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
      let n = unsafe { libc::poll(&mut fd, 1, ms) };
      if n < 0 {
        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
          continue;
        }
        break false;
      }
      if n == 0 {
        continue; // the deadline check above ends the wait
      }
      let mut b = [0u8; 64];
      let r = unsafe { libc::read(0, b.as_mut_ptr().cast(), b.len()) };
      if r <= 0 {
        break false;
      }
      break !b[..r as usize].iter().any(|&c| c == 3 || c == 4);
    };
    saved.restore();
    go
  }
}

#[cfg(not(unix))]
mod tty {
  use std::time::Duration;
  pub struct Saved;
  impl Saved {
    pub fn new() -> Saved {
      Saved
    }
    pub fn restore(&self) {}
  }
  pub fn ignore_interrupts() {}
  pub fn wait_key(_: &Saved, timeout: Option<Duration>) -> bool {
    match timeout {
      Some(t) => std::thread::sleep(t),
      None => {
        let mut s = String::new();
        let _ = std::io::stdin().read_line(&mut s);
      }
    }
    true
  }
}

// ---------------------------------------------------------------- show

const MARKER: &[u8] = b"\x1b]1337;SetUserVar=deskshow=";
const MAX_PAYLOAD: usize = 8192;

/// Finds `show` requests in a terminal's output: the escape sequence the iTerm2-era
/// `show` script writes to its terminal, `ESC ] 1337 ; SetUserVar=deskshow=<base64 of
/// "pane|nonce|url">` ended by BEL or ESC \. It reaches misod through ssh and dtach
/// like any output, so remote agents' `show` works with no change on the host.
#[derive(Default)]
pub struct ShowScanner {
  carry: Vec<u8>,
}

#[derive(Debug, PartialEq)]
pub struct ShowRequest {
  pub pane: String,
  pub url: String,
}

impl ShowScanner {
  pub fn feed(&mut self, chunk: &[u8]) -> Vec<ShowRequest> {
    let mut buf = std::mem::take(&mut self.carry);
    buf.extend_from_slice(chunk);
    let mut found = vec![];
    let mut i = 0;
    loop {
      let Some(at) = find(&buf[i..], MARKER).map(|k| i + k) else {
        // keep a tail that could be the start of a marker
        let keep = (MARKER.len() - 1).min(buf.len() - i);
        self.carry = buf[buf.len() - keep..].to_vec();
        break;
      };
      let start = at + MARKER.len();
      let end = buf[start..].iter().position(|&c| c == 0x07 || c == 0x1b).map(|k| start + k);
      match end {
        Some(e) => {
          if let Some(r) = parse_show(&buf[start..e]) {
            found.push(r);
          }
          i = e;
        }
        None => {
          if buf.len() - start <= MAX_PAYLOAD {
            self.carry = buf[at..].to_vec();
          }
          break;
        }
      }
    }
    found
  }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
  hay.windows(needle.len()).position(|w| w == needle)
}

fn parse_show(b64: &[u8]) -> Option<ShowRequest> {
  let raw = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
  let s = String::from_utf8(raw).ok()?;
  let mut parts = s.trim_end().splitn(3, '|');
  let pane = parts.next()?.to_string();
  let _nonce = parts.next()?;
  let url = parts.next()?.to_string();
  Some(ShowRequest { pane, url })
}

/// Carries out a `show` from a terminal, as mgr's `show` does for a local agent
/// (newapp.py): pane 1 is the selected tab (a new one if none), pane N the Nth tab
/// (opened if there are fewer; selected), `runner` a tab of its own, reused by later
/// runner shows (remembered in $MISO_HOME/show-runner.json, shared with newapp.py).
/// Only http(s) and about:blank: anything a terminal prints can contain this.
pub fn show(d: &Arc<Daemon>, project: &str, r: &ShowRequest) -> Result<String, String> {
  let url = r.url.trim();
  let allowed = url == "about:blank" || url.starts_with("http://") || url.starts_with("https://");
  if !allowed {
    return Err(format!("show: refused {url:?} (http, https or blank only)"));
  }
  let st = d.state();
  let p = st.project(project)?;
  let ids: Vec<u64> = p.tabs.iter().map(|t| t.id).collect();
  let active = p.active_tab.filter(|a| ids.contains(a));
  if r.pane == "runner" {
    let f = d.config.home.join("show-runner.json");
    let mut runners: serde_json::Map<String, Value> =
      std::fs::read(&f).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if let Some(rid) = runners.get(project).and_then(Value::as_u64).filter(|r| ids.contains(r)) {
      d.tab_action(rid, "navigate", Some(url))?;
      return Ok(format!("runner tab {rid}"));
    }
    if url == "about:blank" {
      return Ok("no runner tab to blank".into());
    }
    // a runner tab is for GPU test runs: heavy
    let rid = d.tab_open(project, url, true)?.id;
    if let Some(a) = active {
      d.tab_select(project, a)?;
    }
    runners.insert(project.into(), rid.into());
    let _ = std::fs::write(&f, Value::Object(runners).to_string());
    return Ok(format!("new runner tab {rid}"));
  }
  let n: usize = r.pane.parse().map_err(|_| format!("show: bad pane {:?}", r.pane))?;
  if n <= 1 {
    if let Some(a) = active {
      d.tab_action(a, "navigate", Some(url))?;
      return Ok(format!("selected tab {a}"));
    }
  } else if let Some(&id) = ids.get(n - 1) {
    d.tab_action(id, "navigate", Some(url))?;
    d.tab_select(project, id)?;
    return Ok(format!("tab {n}"));
  }
  let id = d.tab_open(project, url, false)?.id;
  Ok(format!("new tab {id}"))
}

// ---------------------------------------------------------------- listing

/// The projects on a host: `{host, projects, chats}`, where chats are the projects
/// with a live dtach session. Runs the host's list command (hosts.json `list`, the mini
/// script for `mini`, else `ssh -o BatchMode=yes`), giving up after `timeout`.
/// Whether projects on `host` can be listed without asking anything: a hosts.json
/// entry, or the mini script for "mini".
pub fn available(home: &Path, host: &str) -> bool {
  hosts_file(home, host, "list").is_some() || (host == "mini" && mini_script().is_file())
}

pub fn list(home: &Path, host: &str, timeout: Duration) -> Result<Value, String> {
  let shell = if let Some(c) = hosts_file(home, host, "list") {
    c
  } else if host == "mini" && mini_script().is_file() {
    format!("exec {} \"$MISO_LIST\"", shq(&mini_script().to_string_lossy()))
  } else {
    "exec ssh -o BatchMode=yes -o ConnectTimeout=6 \"$MISO_HOST\" \"$MISO_LIST\"".into()
  };
  let mut c = Command::new("/bin/sh");
  c.arg("-c").arg(&shell).env("MISO_HOST", host).env("MISO_LIST", LIST_SCRIPT);
  c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
  let mut child = c.spawn().map_err(|e| e.to_string())?;
  let mut out = child.stdout.take().unwrap();
  let reader = std::thread::spawn(move || {
    let mut s = String::new();
    let _ = out.read_to_string(&mut s);
    s
  });
  let deadline = Instant::now() + timeout;
  loop {
    if child.try_wait().map_err(|e| e.to_string())?.is_some() {
      break;
    }
    if Instant::now() > deadline {
      let _ = child.kill();
      let _ = child.wait();
      return Err(format!("{host} didn't answer within {}s", timeout.as_secs()));
    }
    std::thread::sleep(Duration::from_millis(50));
  }
  let text = reader.join().unwrap_or_default();
  let (projects, chats) = parse_list(&text);
  Ok(serde_json::json!({ "host": host, "projects": projects, "chats": chats }))
}

pub fn parse_list(text: &str) -> (Vec<String>, Vec<String>) {
  let mut projects = std::collections::BTreeSet::new();
  let mut chats = std::collections::BTreeSet::new();
  for line in text.lines().map(str::trim) {
    let name = if let Some(n) = line.strip_suffix(".sock") {
      chats.insert(n.to_string());
      n
    } else if let Some(dir) = line.strip_suffix("/.git") {
      dir.rsplit('/').next().unwrap_or_default()
    } else {
      continue;
    };
    if check_name(name).is_ok() {
      projects.insert(name.to_string());
    }
  }
  (projects.into_iter().collect(), chats.into_iter().collect())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn esc(pane: &str, url: &str) -> Vec<u8> {
    let p = base64::engine::general_purpose::STANDARD.encode(format!("{pane}|17000001234|{url}\n"));
    format!("\x1b]1337;SetUserVar=deskshow={p}\x07").into_bytes()
  }

  #[test]
  fn scanner_finds_requests_across_chunks() {
    let mut out = b"hello ".to_vec();
    out.extend(esc("1", "http://localhost:3000/"));
    out.extend(b" between ");
    out.extend(esc("runner", "about:blank"));
    out.extend(b"after");
    let want = vec![
      ShowRequest { pane: "1".into(), url: "http://localhost:3000/".into() },
      ShowRequest { pane: "runner".into(), url: "about:blank".into() },
    ];
    // every split point, in two chunks
    for cut in 0..out.len() {
      let mut s = ShowScanner::default();
      let mut got = s.feed(&out[..cut]);
      got.extend(s.feed(&out[cut..]));
      assert_eq!(got, want, "cut at {cut}");
    }
    // a byte at a time
    let mut s = ShowScanner::default();
    let got: Vec<_> = out.iter().flat_map(|b| s.feed(&[*b])).collect();
    assert_eq!(got, want);
  }

  #[test]
  fn names_and_quoting() {
    assert!(check_name("unseen").is_ok());
    assert!(check_name("a b").is_err() && check_name("-x").is_err() && check_name("a/b").is_err());
    assert_eq!(shq("it's"), r"'it'\''s'");
    assert_eq!(remote_path("~/projects/x y"), "~/'projects/x y'");
    let (p, c) = parse_list("huddle.sock\n/Users/u/projects/ftr/.git\n/Users/u/huddle/.git\njunk\n");
    assert_eq!(p, vec!["ftr", "huddle"]);
    assert_eq!(c, vec!["huddle"]);
  }

  /// The generic attach script is valid shell and runs the command in a fallback
  /// shell when the host has neither dtach nor tmux.
  #[test]
  fn remote_attach_runs() {
    let script = remote_attach("x", "~/no-such-dir", Some("echo ran-it; exit 0"));
    let out = Command::new("/bin/sh")
      .arg("-c")
      .arg(&script)
      .env("SHELL", "/bin/sh")
      .env("PATH", "/usr/bin:/bin") // no dtach or tmux
      .stdin(Stdio::null())
      .output()
      .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("ran-it"), "{text} {}", String::from_utf8_lossy(&out.stderr));
  }
}
