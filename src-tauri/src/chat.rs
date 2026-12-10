//! The chat view: a project's agent conversation shown with huddle's page instead of the
//! terminal (Ash's choice, 2026-12-09: "locally", so nothing leaves this machine).
//!
//! A small HTTP server on 127.0.0.1 (a free port) serves huddle's `viewer.html` (fetched
//! from huddle, cached in `$MISO_HOME/chat/viewer.html`) and answers the requests that
//! page makes, from the agent's Claude Code transcript (the session's JSONL):
//!
//! - `GET /<code>`: the page, for the project whose code (`code_for`) that is;
//! - `GET /<code>/feed?after=N`: messages with id > N, held up to 25 s when there are none;
//! - `POST /dashboard/who`: `member: true`, so the page shows its box for typing;
//! - `POST /dashboard/say`: the typed text goes to the interface (`chat-say`), which
//!   types it into the agent's terminal, as if Ash had typed it there.
//!
//! The feed's shape is huddle's (huddle-ash's write-up, "Showing a session in huddle's
//! page, locally"): Ash's messages are the `people` strand, the agent's replies are a
//! member's messages, and a run of tool calls is one agent message carrying `steps`.
//! A message's id is 100 × the transcript line it comes from, plus the block's index in
//! that line, so ids only go up.
//!
//! Which transcript: the one the status hook last recorded for the project
//! (`$MISO_HOME/sessions/<project>`, from hooks/miso-status), else the newest in Claude
//! Code's folder for the project's path.
//!
//! While the agent is working (misod's status for the project), the feed carries
//! `activity`: `{from, steps: [the tool calls of this run so far, the last few], n}`, so the
//! page can show that something is happening before the steps are folded into a
//! message; the feed then answers within 2 s, so the page sees it change.
//!
//! Days before today are each put away behind a short summary, as huddle's are (Ash,
//! 2026-12-10). miso writes them itself: once per (session, UTC day), the day's
//! messages go to `claude -p` (Haiku, no tools, no session kept), and the answer is
//! kept in `$MISO_HOME/chat/summaries/<project>/<session>/<day>.md`. One is written at a
//! time, newest day first; the feed's `summaries` lists those written so far.

use serde_json::{json, Value};
use std::{
  collections::HashMap,
  io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
  net::{TcpListener, TcpStream},
  path::{Path, PathBuf},
  sync::{Arc, Mutex},
  time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter};

/// huddle's one-column page for a session (viewer.html's fields and requests).
const VIEWER_URL: &str = "https://huddle.xn--nb-lkaa.org/chat.html";

/// miso's own addition to the page: its colours, the working bubble, Send as an icon, and
/// the switch back to the terminal, in the top-right corner (where the window's switch is
/// over the terminal; Ash, 2026-12-10). The switch asks this server (`POST /<code>/toggle`),
/// which tells the interface.
const TOGGLE: &str = r#"<style>
/* nøøb teal, from Ash's desktop background, for the highlights and buttons (Ash, 2026-12-10) */
:root { --accent: #019080; --mine: #d4ece8; }
@media (prefers-color-scheme: dark) { :root { --accent: #019080; --mine: #12403a; } }
/* while the agent works: the dots and its latest step in one bubble, like a message (Ash, 2026-12-10) */
#doing { width: fit-content; max-width: 88%; margin: .4rem 0 0; padding: .4rem .65rem; gap: .45rem;
  background: var(--card); border: 1px solid var(--line); border-radius: .8rem; border-bottom-left-radius: .2rem; }
#doing .dots { padding: 0; background: none; border: 0; border-radius: 0; }
#doingStep:empty { display: none; }
/* a very long message (a resumed session's context, say) is at most half the pane high, and scrolls inside */
.msg { max-height: 50vh; overflow-y: auto; }
/* until the first messages arrive (a remote project's take seconds, over ssh) */
#miso-loading { margin: 3rem auto; display: flex; flex-direction: column; align-items: center; gap: .6rem; color: var(--soft); font-size: .85rem; }
#miso-loading .dots { display: inline-flex; gap: .3rem; }
#miso-loading .dots i { width: .45rem; height: .45rem; border-radius: 50%; background: var(--accent); animation: miso-dot 1.2s infinite ease-in-out; }
#miso-loading .dots i:nth-child(2) { animation-delay: .15s; }
#miso-loading .dots i:nth-child(3) { animation-delay: .3s; }
#miso-loading[hidden] { display: none; }
@keyframes miso-dot { 0%, 60%, 100% { opacity: .25; transform: translateY(0); } 30% { opacity: 1; transform: translateY(-.2rem); } }
#miso-toggle { position: fixed; top: .5rem; right: .9rem; z-index: 5; width: 1.9rem; height: 1.9rem; padding: 0; border: 0; border-radius: 50%;
  background: var(--line); color: var(--soft); font: 600 .72rem ui-monospace, monospace; cursor: pointer; opacity: .75; }
#miso-toggle:hover { color: var(--ink); opacity: 1; }
#say button[type=submit] { width: 2.15rem; height: 2.15rem; padding: 0; border-radius: 50%; display: flex; align-items: center; justify-content: center; }
#say button[type=submit] svg { display: block; }
</style>
<script>
(() => {
  const b = document.createElement('button');
  b.id = 'miso-toggle'; b.type = 'button'; b.textContent = '>_'; b.title = 'Terminal (⇧⌘M)';
  b.onclick = () => fetch(location.pathname.replace(/\/$/, '') + '/toggle', { method: 'POST' });
  document.body.append(b);
  // the page reports a failure with alert(), which miso's webview may not show: a note instead
  window.alert = (msg) => {
    const n = document.createElement('div');
    n.textContent = String(msg);
    n.style.cssText = 'position:fixed;left:.6rem;right:.6rem;bottom:4rem;z-index:6;padding:.5rem .7rem;border-radius:.6rem;background:#7a2d1f;color:#fff;font-size:.85rem';
    document.body.append(n);
    setTimeout(() => n.remove(), 6000);
  };
  // "Loading conversation…" until the first messages arrive, or the page says there are none
  const list = document.getElementById('list'), empty = document.getElementById('empty');
  if (list) {
    const load = document.createElement('div');
    load.id = 'miso-loading';
    load.innerHTML = '<span class="dots"><i></i><i></i><i></i></span><span>Loading conversation…</span>';
    list.before(load);
    const done = () => { if (list.children.length || (empty && !empty.hidden)) load.hidden = true; };
    new MutationObserver(done).observe(list, { childList: true });
    if (empty) new MutationObserver(done).observe(empty, { attributes: true, attributeFilter: ['hidden'] });
    done();
  }
  const form = document.getElementById('say');
  // Send as an icon, so the box for typing has the room
  const send = form && form.querySelector('button[type=submit]');
  if (send) {
    send.innerHTML = '<svg viewBox="0 0 16 16" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M8 13V3.5M3.8 7.5 8 3.3l4.2 4.2"/></svg>';
    send.setAttribute('aria-label', 'Send'); send.title = 'Send (Enter)';
  }
  // given the keyboard (its project selected), the caret goes in the box for typing,
  // unless Ash is selecting text to copy
  const caret = () => { const box = form && form.querySelector('textarea'); if (box && !form.hidden && !String(getSelection())) box.focus(); };
  addEventListener('focus', caret);
  if (form) new MutationObserver(() => document.hasFocus() && caret()).observe(form, { attributes: true, attributeFilter: ['hidden'] });
})();
</script>
"#;

#[derive(Default)]
struct Transcript {
  path: PathBuf,
  /// bytes of the file read so far (always at a line end)
  offset: u64,
  /// lines read so far
  lines: u64,
  messages: Vec<Value>,
  /// tool calls since the last message, not yet sent: (id of the first, labels)
  steps: Option<(u64, Vec<String>)>,
  /// what Ash sent from the page and is already shown (the quick readback), waiting for
  /// Claude Code to record it, when it is not shown again: (text, when sent)
  pending: Vec<(String, Instant)>,
}

/// A remote project's transcript (on its host): where it is, and when that and the file
/// were last looked at over ssh.
#[derive(Default)]
struct Remote {
  file: Option<String>,
  found: Option<Instant>,
  /// the stream of the file's new lines (`tail -f` over ssh): (file, local pid, started)
  stream: Option<(String, u32)>,
  started: Option<Instant>,
}

/// A command that runs `cmd` on `host`: the `mini` script for "mini", as misod connects to
/// it; else ssh.
fn host_command(host: &str, cmd: &str) -> std::process::Command {
  let mini = dirs::home_dir().map(|h| h.join(".local/bin/mini")).filter(|p| p.is_file());
  match (host, mini) {
    ("mini", Some(m)) => {
      let mut c = std::process::Command::new(m);
      c.arg(cmd);
      c
    }
    _ => {
      let mut c = std::process::Command::new("ssh");
      c.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=6", "-o", "ServerAliveInterval=15", host, cmd]);
      c
    }
  }
}

/// Run `cmd` on `host`, giving up after 15 s; its output if it worked.
fn on_host(host: &str, cmd: &str) -> Option<Vec<u8>> {
  let mut c = host_command(host, cmd);
  let mut child = c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn().ok()?;
  let mut out = child.stdout.take()?;
  let reader = std::thread::spawn(move || {
    let mut v = vec![];
    let _ = out.read_to_end(&mut v);
    v
  });
  let t0 = Instant::now();
  loop {
    match child.try_wait() {
      Ok(Some(st)) => {
        let v = reader.join().ok()?;
        return st.success().then_some(v);
      }
      Ok(None) if t0.elapsed() < Duration::from_secs(15) => std::thread::sleep(Duration::from_millis(50)),
      _ => {
        let _ = child.kill();
        return None;
      }
    }
  }
}

pub struct Chat {
  pub port: u16,
  home: PathBuf,
  misod_port: u16,
  app: AppHandle,
  transcripts: Mutex<HashMap<String, Transcript>>,
  remotes: Mutex<HashMap<String, Remote>>,
  viewer: Mutex<Option<String>>,
  /// a summary being written now (only one at a time)
  summarising: Mutex<bool>,
  /// summaries that failed this run (not tried again until the app restarts)
  failed: Mutex<std::collections::HashSet<PathBuf>>,
}

/// The headings a day's summary is written under (huddle's page shows "In short" alone
/// until it is opened).
const SUMMARY_PROMPT: &str = "You are given one day of a conversation between a person and their coding agent: the person's messages, the agent's replies, and (in brackets) the steps the agent took. Summarise the day for the person, who will read it later to remember what happened. Use only what is in the conversation. Write plain sentences, no message numbers, at most 2000 characters. Refer to people by name, or as they/them when you need a pronoun (never guess he or she). Write it under exactly these headings, each on a line of its own:\n## In short\n(the whole day in one sentence of at most 300 characters: what matters most, not everything)\n## Done\n## Decided\n## Open\n(what is not settled or not done, and who it waits on)\nUnder a heading with nothing to report, write \"Nothing.\"";

/// Today's date in UTC, as the transcript's timestamps have it (YYYY-MM-DD).
fn utc_today() -> String {
  utc_now()[..10].to_string()
}

/// Now, as the transcript's timestamps have it (2026-12-10T10:00:00.000Z).
fn utc_now() -> String {
  let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
  let secs = now.as_secs();
  let (hh, mm, ss) = (secs / 3600 % 24, secs / 60 % 60, secs % 60);
  // days since 1970-01-01 to a civil date (Howard Hinnant's algorithm)
  let z = (secs / 86400) as i64 + 719468;
  let era = z.div_euclid(146097);
  let doe = z - era * 146097;
  let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
  let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
  let mp = (5 * doy + 2) / 153;
  let d = doy - (153 * mp + 2) / 5 + 1;
  let m = if mp < 10 { mp + 3 } else { mp - 9 };
  let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
  format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{:03}Z", now.subsec_millis())
}

/// The UTC day of a message (its `at`), if it has one.
fn day_of(m: &Value) -> Option<String> {
  let at = m["at"].as_str()?;
  (at.len() >= 10).then(|| at[..10].to_string())
}

/// A day's messages as text for the summariser, at most about 300 000 characters (the
/// start and the end of a longer day).
fn day_text(msgs: &[Value], human: &str) -> String {
  let mut out = String::new();
  for m in msgs {
    let who = m["from"].as_str().unwrap_or("");
    let who = if m["strand"] == "people" { human } else { who };
    let text = m["text"].as_str().unwrap_or("");
    if !text.is_empty() {
      out.push_str(&format!("{who}: {text}\n\n"));
    }
    if let Some(steps) = m["steps"].as_array() {
      let list: Vec<&str> = steps.iter().filter_map(|s| s.as_str()).take(30).collect();
      out.push_str(&format!("[{who} steps: {}]\n\n", list.join("; ")));
    }
  }
  const MAX: usize = 300_000;
  if out.len() > MAX {
    let cut = |i: usize| (i..out.len()).find(|&j| out.is_char_boundary(j)).unwrap_or(out.len());
    let (a, b) = (cut(MAX / 2), cut(out.len() - MAX / 2));
    out = format!("{}\n\n[… the middle of the day is left out …]\n\n{}", &out[..a], &out[b..]);
  }
  out
}

/// Ask Claude for a summary of `text`: None if it can't be had.
fn summarise(text: &str, cwd: &Path) -> Option<String> {
  let claude = dirs::home_dir().map(|h| h.join(".local/bin/claude")).filter(|p| p.is_file()).unwrap_or_else(|| PathBuf::from("claude"));
  let _ = std::fs::create_dir_all(cwd);
  let mut child = std::process::Command::new(claude)
    .args(["-p", "--model", "haiku", "--no-session-persistence", "--tools", "", "--strict-mcp-config", "--setting-sources", "", "--system-prompt", SUMMARY_PROMPT])
    .current_dir(cwd)
    // not a miso terminal's agent: no status reports, no transcript recorded
    .env_remove("MISO_PROJECT")
    .env_remove("MISO_API")
    .env_remove("MISO_STATE")
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null())
    .spawn()
    .ok()?;
  let mut stdin = child.stdin.take()?;
  let input = text.to_string();
  std::thread::spawn(move || {
    let _ = stdin.write_all(input.as_bytes());
  });
  let out = child.wait_with_output().ok()?;
  let text = String::from_utf8(out.stdout).ok()?;
  (out.status.success() && text.contains("## In short")).then(|| text.trim().to_string())
}

/// A project name as a code in the page's addresses: letters, digits and hyphens.
pub fn code_for(project: &str) -> String {
  project.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// Claude Code's folder for a project path: every character but letters and digits
/// becomes `-` (`/Users/a/projects/miso` -> `-Users-a-projects-miso`).
fn claude_dir(path: &str) -> PathBuf {
  let name: String = path.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
  dirs::home_dir().unwrap_or_default().join(".claude").join("projects").join(name)
}

fn newest_jsonl(dir: &Path) -> Option<PathBuf> {
  std::fs::read_dir(dir)
    .ok()?
    .filter_map(|e| e.ok())
    .map(|e| e.path())
    .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
    .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
}

/// One line for a tool call: its name and what it worked on.
fn step_label(name: &str, input: &Value) -> String {
  let s = |k: &str| input.get(k).and_then(|v| v.as_str()).unwrap_or("");
  let what = match name {
    "Bash" => {
      let d = s("description");
      if d.is_empty() { s("command").lines().next().unwrap_or("").to_string() } else { d.to_string() }
    }
    "Read" | "Write" | "Edit" | "NotebookEdit" => s("file_path").to_string(),
    "Grep" | "Glob" => s("pattern").to_string(),
    "Agent" | "Task" => s("description").to_string(),
    "Skill" => s("skill").to_string(),
    "WebFetch" => s("url").to_string(),
    "WebSearch" => s("query").to_string(),
    _ => String::new(),
  };
  let what: String = what.chars().take(140).collect();
  if what.is_empty() { name.to_string() } else { format!("{name}: {what}") }
}

/// What Ash typed, from a user entry, if it is that (not a tool result, a notice, a
/// command's output or text Claude Code added).
fn typed_text(d: &Value) -> Option<String> {
  if d.get("isMeta").and_then(|v| v.as_bool()) == Some(true) {
    return None;
  }
  if d.get("turnOrigin").and_then(|v| v.as_str()) != Some("human") {
    return None;
  }
  let content = d.get("message")?.get("content")?;
  let text = match content {
    Value::String(s) => s.clone(),
    Value::Array(blocks) => {
      let mut parts = vec![];
      for b in blocks {
        match b.get("type").and_then(|t| t.as_str()) {
          Some("text") => parts.push(b.get("text")?.as_str()?.to_string()),
          Some("image") => parts.push("[image]".to_string()),
          _ => return None, // tool results
        }
      }
      parts.join("\n\n")
    }
    _ => return None,
  };
  let text = text.trim();
  if let Some(cmd) = text.strip_prefix("<bash-input>").and_then(|t| t.strip_suffix("</bash-input>")) {
    return Some(format!("! {cmd}"));
  }
  if text.is_empty() || text.starts_with('<') || text.starts_with("[Request interrupted") {
    return None;
  }
  Some(text.to_string())
}

impl Transcript {
  fn flush_steps(&mut self, agent: &str) {
    if let Some((id, steps)) = self.steps.take() {
      let n = steps.len();
      self.messages.push(json!({
        "id": id, "from": agent, "at": self.last_at(), "text": "",
        "steps": steps, "steps_label": if n == 1 { "1 step".to_string() } else { format!("{n} steps") },
      }));
    }
  }
  fn last_at(&self) -> Value {
    self.messages.last().map(|m| m["at"].clone()).unwrap_or(json!(""))
  }

  /// Read what has been added to the file since last time.
  fn update(&mut self, human: &str, agent: &str) {
    let Ok(mut f) = std::fs::File::open(&self.path) else { return };
    let Ok(len) = f.metadata().map(|m| m.len()) else { return };
    if len < self.offset {
      // rewritten: start again
      *self = Transcript { path: self.path.clone(), ..Default::default() };
    }
    if len == self.offset || f.seek(SeekFrom::Start(self.offset)).is_err() {
      return;
    }
    self.ingest(BufReader::new(f), human, agent);
  }

  /// Take in the complete lines of what follows `offset` (a line still being written is
  /// left for next time).
  fn ingest(&mut self, mut r: impl BufRead, human: &str, agent: &str) {
    let mut line = String::new();
    loop {
      line.clear();
      match r.read_line(&mut line) {
        Ok(0) | Err(_) => break,
        Ok(n) if !line.ends_with('\n') => {
          let _ = n; // a line still being written: read it next time
          break;
        }
        Ok(n) => {
          self.offset += n as u64;
          self.lines += 1;
        }
      }
      let id = self.lines * 100;
      let Ok(d) = serde_json::from_str::<Value>(&line) else { continue };
      if d.get("isSidechain").and_then(|v| v.as_bool()) == Some(true) {
        continue;
      }
      let at = d.get("timestamp").cloned().unwrap_or(json!(""));
      match d.get("type").and_then(|t| t.as_str()) {
        Some("user") => {
          if let Some(text) = typed_text(&d) {
            self.flush_steps(agent);
            // already shown when it was sent from the page
            self.pending.retain(|(_, t)| t.elapsed() < Duration::from_secs(600));
            if let Some(i) = self.pending.iter().position(|(p, _)| p.trim() == text.trim()) {
              self.pending.remove(i);
              continue;
            }
            self.messages.push(json!({ "id": id, "from": human, "at": at, "text": text, "strand": "people" }));
          }
        }
        Some("assistant") => {
          let Some(blocks) = d.pointer("/message/content").and_then(|c| c.as_array()) else { continue };
          for (i, b) in blocks.iter().enumerate().take(100) {
            let id = id + i as u64;
            match b.get("type").and_then(|t| t.as_str()) {
              Some("text") => {
                let text = b.get("text").and_then(|t| t.as_str()).unwrap_or("").trim();
                if !text.is_empty() {
                  self.flush_steps(agent);
                  self.messages.push(json!({ "id": id, "from": agent, "at": at, "text": text }));
                }
              }
              Some("tool_use") => {
                let label = step_label(b.get("name").and_then(|n| n.as_str()).unwrap_or("tool"), b.get("input").unwrap_or(&Value::Null));
                self.steps.get_or_insert_with(|| (id, vec![])).1.push(label);
              }
              _ => {}
            }
          }
        }
        _ => {}
      }
    }
  }
}

fn respond(s: &mut TcpStream, status: &str, ctype: &str, body: &[u8]) {
  let _ = write!(
    s,
    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
    body.len()
  );
  let _ = s.write_all(body);
}

fn respond_json(s: &mut TcpStream, status: &str, v: &Value) {
  respond(s, status, "application/json", v.to_string().as_bytes());
}

impl Chat {
  /// Start the server; None if no port could be had.
  pub fn start(app: AppHandle, home: PathBuf, misod_port: u16) -> Option<Arc<Chat>> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).ok()?;
    let port = listener.local_addr().ok()?.port();
    let chat = Arc::new(Chat {
      port,
      home,
      misod_port,
      app,
      transcripts: Mutex::new(HashMap::new()),
      remotes: Mutex::new(HashMap::new()),
      viewer: Mutex::new(None),
      summarising: Mutex::new(false),
      failed: Mutex::new(Default::default()),
    });
    let c = chat.clone();
    std::thread::spawn(move || {
      for s in listener.incoming().flatten() {
        let c = c.clone();
        std::thread::spawn(move || c.handle(s));
      }
    });
    eprintln!("miso: chat view on 127.0.0.1:{port}");
    Some(chat)
  }

  /// The project (name, place) a code names, from misod's state: the place is its path,
  /// or `host:path` for a remote project.
  fn project(&self, code: &str) -> Option<(String, String)> {
    self.project_status(code).map(|(n, p, _)| (n, p))
  }

  /// The project (name, place as `project` gives it, agent status) a code names.
  fn project_status(&self, code: &str) -> Option<(String, String, String)> {
    let st = crate::misod_get(self.misod_port, "/state")?;
    st["projects"].as_array()?.iter().find_map(|p| {
      let name = p["name"].as_str()?;
      let path = p["path"].as_str().unwrap_or("");
      let place = match p["host"].as_str() {
        Some(h) if !h.is_empty() => format!("{h}:{path}"),
        _ => path.to_string(),
      };
      (code_for(name) == code && p["browser"].as_bool() != Some(true)).then(|| (name.to_string(), place, p["status"].as_str().unwrap_or("").to_string()))
    })
  }

  fn transcript_path(&self, project: &str, path: &str) -> Option<PathBuf> {
    let recorded = std::fs::read_to_string(self.home.join("sessions").join(project)).ok().map(|s| PathBuf::from(s.trim()));
    recorded.filter(|p| p.is_file()).or_else(|| newest_jsonl(&claude_dir(path)))
  }

  /// A remote project's messages with id > after: its transcript on the host is found
  /// (again each minute) as the newest in Claude Code's folder for a directory named like
  /// the project (the mini keeps projects in `~/<name>` or `~/projects/<name>`), and its
  /// new lines arrive as they are written, over one ssh connection kept open (`stream`).
  fn remote_messages(self: &Arc<Self>, project: &str, host: &str, path: &str, after: u64) -> Vec<Value> {
    let base = path.rsplit('/').next().unwrap_or(project);
    let file = {
      let mut rs = self.remotes.lock().unwrap();
      let r = rs.entry(project.to_string()).or_default();
      if r.found.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
        r.found = Some(Instant::now());
        drop(rs);
        let cmd = format!("setopt nullglob 2>/dev/null; ls -t ~/.claude/projects/*-{}/*.jsonl | head -1", code_for(base));
        let found = on_host(host, &cmd).and_then(|o| String::from_utf8(o).ok()).map(|s| s.trim().to_string());
        let found = found.filter(|f| f.ends_with(".jsonl") && f.chars().all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c)));
        rs = self.remotes.lock().unwrap();
        let r = rs.entry(project.to_string()).or_default();
        if found.is_some() {
          r.file = found;
        }
      }
      rs.get(project).and_then(|r| r.file.clone())
    };
    let pick = |all: &HashMap<String, Transcript>| -> Vec<Value> {
      all.get(project).map(|t| t.messages.iter().filter(|m| m["id"].as_u64().unwrap_or(0) > after).cloned().collect()).unwrap_or_default()
    };
    // not found (yet): what is already here, such as a message just sent
    let Some(file) = file else { return pick(&self.transcripts.lock().unwrap()) };
    let offset = {
      let mut all = self.transcripts.lock().unwrap();
      let t = all.entry(project.to_string()).or_default();
      let p = PathBuf::from(&file);
      if t.path != p {
        let changed = !t.path.as_os_str().is_empty();
        *t = Transcript { path: p, ..Default::default() };
        if changed {
          let _ = self.app.emit_to("ui", "chat-reload", json!({ "project": project }));
        }
      }
      t.offset
    };
    {
      let mut rs = self.remotes.lock().unwrap();
      let r = rs.entry(project.to_string()).or_default();
      let streaming = r.stream.as_ref().is_some_and(|(f, _)| *f == file);
      if !streaming && r.started.is_none_or(|t| t.elapsed() > Duration::from_secs(5)) {
        if let Some((_, pid)) = r.stream.take() {
          #[cfg(unix)]
          unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
          }
        }
        r.started = Some(Instant::now());
        let me = self.clone();
        let (project, host, file) = (project.to_string(), host.to_string(), file.clone());
        std::thread::spawn(move || me.stream(&project, &host, &file, offset));
      }
    }
    pick(&self.transcripts.lock().unwrap())
  }

  /// Follow a remote transcript from `offset`: `tail -f` on its host, each complete line
  /// taken in as it comes. Ends when the connection does (`remote_messages` starts it
  /// again) or the project moves to another file.
  fn stream(&self, project: &str, host: &str, file: &str, offset: u64) {
    let mut c = host_command(host, &format!("tail -c +{} -f {file}", offset + 1));
    c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
    let Ok(mut child) = c.spawn() else { return };
    let pid = child.id();
    if let Some(r) = self.remotes.lock().unwrap().get_mut(project) {
      r.stream = Some((file.to_string(), pid));
    }
    let human = human_name();
    if let Some(mut out) = child.stdout.take() {
      let (mut buf, mut carry) = (vec![0u8; 1 << 16], Vec::<u8>::new());
      loop {
        let n = match out.read(&mut buf) {
          Ok(0) | Err(_) => break,
          Ok(n) => n,
        };
        carry.extend_from_slice(&buf[..n]);
        let Some(end) = carry.iter().rposition(|&b| b == b'\n') else { continue };
        let lines: Vec<u8> = carry.drain(..=end).collect();
        let mut all = self.transcripts.lock().unwrap();
        let Some(t) = all.get_mut(project).filter(|t| t.path == PathBuf::from(file)) else { break };
        t.ingest(&lines[..], &human, project);
      }
    }
    let _ = child.kill();
    let _ = child.wait();
    if let Some(r) = self.remotes.lock().unwrap().get_mut(project) {
      if r.stream.as_ref().is_some_and(|(_, p)| *p == pid) {
        r.stream = None;
      }
    }
  }

  /// The project's messages with id > after, read fresh from its transcript.
  fn messages(self: &Arc<Self>, project: &str, path: &str, after: u64) -> Vec<Value> {
    if let Some((host, rpath)) = path.split_once(':').filter(|(h, _)| !h.starts_with('/') && !h.is_empty()) {
      return self.remote_messages(project, host, rpath, after);
    }
    let Some(file) = self.transcript_path(project, path) else { return vec![] };
    let mut all = self.transcripts.lock().unwrap();
    let t = all.entry(project.to_string()).or_default();
    if t.path != file {
      // another session: the page's ids start again, so it is loaded again
      let changed = !t.path.as_os_str().is_empty();
      *t = Transcript { path: file, ..Default::default() };
      if changed {
        let _ = self.app.emit_to("ui", "chat-reload", json!({ "project": project }));
      }
    }
    t.update(&human_name(), project);
    t.messages.iter().filter(|m| m["id"].as_u64().unwrap_or(0) > after).cloned().collect()
  }

  /// What the agent is doing now, if it's working: the tool calls since its last message.
  fn activity(&self, project: &str, status: &str) -> Value {
    if status != "working" {
      return Value::Null;
    }
    let all = self.transcripts.lock().unwrap();
    let steps = all.get(project).and_then(|t| t.steps.as_ref()).map(|(_, s)| s.clone()).unwrap_or_default();
    let n = steps.len();
    json!({ "from": project, "steps": steps[n.saturating_sub(5)..], "n": n })
  }

  /// The summaries of the project's days before today, as huddle's feed gives them; starts
  /// writing the newest missing one if none is being written.
  fn summaries(self: &Arc<Self>, project: &str) -> Vec<Value> {
    let today = utc_today();
    let (session, days) = {
      let all = self.transcripts.lock().unwrap();
      let Some(t) = all.get(project) else { return vec![] };
      let session = t.path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
      let mut days: Vec<(String, Vec<Value>)> = vec![];
      for m in &t.messages {
        let Some(d) = day_of(m) else { continue };
        if d >= today {
          continue;
        }
        match days.last_mut() {
          Some((last, list)) if *last == d => list.push(m.clone()),
          _ => days.push((d, vec![m.clone()])),
        }
      }
      (session, days)
    };
    let dir = self.home.join("chat").join("summaries").join(project).join(&session);
    let mut out = vec![];
    let mut missing = None;
    for (day, msgs) in days.iter().rev() {
      let file = dir.join(format!("{day}.md"));
      match std::fs::read_to_string(&file) {
        Ok(text) => {
          let covers_to = msgs.last().and_then(|m| m["id"].as_u64()).unwrap_or(0);
          out.push(json!({
            "id": day, "day": day, "state": "final", "text": text, "draft": "",
            "by": [project], "turn": "", "approved_by": [], "covers_to": covers_to,
          }));
        }
        Err(_) if missing.is_none() && !self.failed.lock().unwrap().contains(&file) => missing = Some((file, msgs.clone())),
        Err(_) => {}
      }
    }
    if let Some((file, msgs)) = missing {
      let mut busy = self.summarising.lock().unwrap();
      if !*busy {
        *busy = true;
        let me = self.clone();
        std::thread::spawn(move || {
          let text = day_text(&msgs, &human_name());
          match summarise(&text, &me.home.join("chat")) {
            Some(sum) => {
              let _ = std::fs::create_dir_all(file.parent().unwrap());
              let tmp = file.with_extension("tmp");
              if std::fs::write(&tmp, sum).is_ok() {
                let _ = std::fs::rename(&tmp, &file);
              }
            }
            None => {
              eprintln!("miso: chat: no summary for {}", file.display());
              me.failed.lock().unwrap().insert(file);
            }
          }
          *me.summarising.lock().unwrap() = false;
        });
      }
    }
    out.reverse();
    out
  }

  /// huddle's page template: fetched once per run (with the human key, sent on curl's
  /// stdin so it is never on a command line), cached on disk for when huddle can't be
  /// reached.
  fn viewer(&self) -> Option<String> {
    if let Some(v) = self.viewer.lock().unwrap().clone() {
      return Some(v);
    }
    let cache = self.home.join("chat").join("viewer.html");
    let key = dirs::home_dir().and_then(|h| std::fs::read_to_string(h.join(".huddle").join("human-key")).ok());
    let fetched = (|| {
      let mut child = std::process::Command::new("curl")
        .args(["-sf", "--max-time", "10", "-H", "@-", VIEWER_URL])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .ok()?;
      let header = key.map(|k| format!("Authorization: Bearer {}\n", k.trim())).unwrap_or_default();
      child.stdin.take()?.write_all(header.as_bytes()).ok()?;
      let out = child.wait_with_output().ok()?;
      out.status.success().then(|| String::from_utf8(out.stdout).ok()).flatten()
    })();
    let page = match fetched.filter(|p| p.contains("{{code}}")) {
      Some(p) => {
        let _ = std::fs::create_dir_all(cache.parent().unwrap());
        let _ = std::fs::write(&cache, &p);
        p
      }
      None => std::fs::read_to_string(&cache).ok()?,
    };
    *self.viewer.lock().unwrap() = Some(page.clone());
    Some(page)
  }

  fn handle(self: &Arc<Self>, mut s: TcpStream) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let mut r = BufReader::new(match s.try_clone() {
      Ok(c) => c,
      Err(_) => return,
    });
    let mut first = String::new();
    if r.read_line(&mut first).is_err() {
      return;
    }
    let mut len = 0usize;
    loop {
      let mut h = String::new();
      if r.read_line(&mut h).is_err() || h.trim().is_empty() {
        break;
      }
      if let Some((k, v)) = h.split_once(':') {
        if k.eq_ignore_ascii_case("content-length") {
          len = v.trim().parse().unwrap_or(0).min(1 << 20);
        }
      }
    }
    let mut body = vec![0u8; len];
    if r.read_exact(&mut body).is_err() {
      return;
    }
    let mut parts = first.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or("/"));
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();

    match (method, segs.as_slice()) {
      ("POST", ["dashboard", "who"]) => {
        respond_json(&mut s, "200 OK", &json!({ "member": true, "humans": [{ "name": human_name(), "here": true }] }))
      }
      ("POST", ["dashboard", "say"]) => self.say(&mut s, &body),
      ("POST", [code, "toggle"]) => {
        let Some((project, _)) = self.project(code) else {
          return respond_json(&mut s, "404 Not Found", &json!({ "error": "no such project" }));
        };
        let _ = self.app.emit_to("ui", "chat-toggle", json!({ "project": project }));
        respond_json(&mut s, "200 OK", &json!({ "ok": true }))
      }
      ("GET", [code, "feed"]) => {
        let Some((project, ppath, mut status)) = self.project_status(code) else {
          return respond_json(&mut s, "404 Not Found", &json!({ "error": "no such project" }));
        };
        let after: u64 = query.split('&').find_map(|kv| kv.strip_prefix("after=")).and_then(|v| v.parse().ok()).unwrap_or(0);
        let t0 = Instant::now();
        let mut msgs = self.messages(&project, &ppath, after);
        let mut seen = self.activity(&project, &status);
        // held until there are messages, or (while the agent works) for at most 2 s, or
        // until it starts or stops working
        while msgs.is_empty() && t0.elapsed() < Duration::from_secs(if seen.is_null() { 25 } else { 2 }) {
          std::thread::sleep(Duration::from_millis(300));
          msgs = self.messages(&project, &ppath, after);
          if let Some((_, _, st)) = self.project_status(code) {
            status = st;
          }
          let now = self.activity(&project, &status);
          if now.is_null() != seen.is_null() {
            break;
          }
          seen = now;
        }
        let human = human_name();
        respond_json(
          &mut s,
          "200 OK",
          &json!({
            "purpose": format!("{project}: the conversation with its agent"),
            "one_human": true,
            "members": [{ "moniker": project, "human": human, "goal": "", "offer": "", "joined_at": "", "left_at": "" }],
            "humans": [{ "name": human, "here": true }],
            "removed": [], "edited": [], "summaries": self.summaries(&project),
            "messages": msgs,
            "activity": self.activity(&project, &status),
          }),
        )
      }
      ("GET", [code]) if !code.is_empty() => {
        let Some((project, _)) = self.project(code) else {
          return respond(&mut s, "404 Not Found", "text/plain", b"no such project");
        };
        let Some(page) = self.viewer() else {
          return respond(&mut s, "503 Service Unavailable", "text/plain", b"huddle's page isn't available (no copy cached yet)");
        };
        let page = page
          .replace("{{code}}", code)
          .replace("{{name}}", &html_escape(&project))
          .replace("{{nonce}}", "")
          .replace("{{briefing}}", "")
          .replace("{{about}}", "");
        let page = match page.rfind("</body>") {
          Some(i) => format!("{}{TOGGLE}{}", &page[..i], &page[i..]),
          None => format!("{page}{TOGGLE}"),
        };
        respond(&mut s, "200 OK", "text/html; charset=utf-8", page.as_bytes())
      }
      _ => respond_json(&mut s, "404 Not Found", &json!({ "error": "not here" })),
    }
  }

  /// Text typed in the page: into the agent's terminal (by the interface), then answer
  /// with the id it gets in the feed once Claude Code records it (or the next id).
  fn say(self: &Arc<Self>, s: &mut TcpStream, body: &Value) {
    let (Some(code), Some(text)) = (body["code"].as_str(), body["text"].as_str()) else {
      return respond_json(s, "400 Bad Request", &json!({ "error": "code and text needed" }));
    };
    let text = text.trim();
    let Some((project, ppath)) = self.project(code) else {
      return respond_json(s, "404 Not Found", &json!({ "error": "no such project" }));
    };
    if text.is_empty() {
      return respond_json(s, "400 Bad Request", &json!({ "error": "nothing to send" }));
    }
    if self.app.emit_to("ui", "chat-say", json!({ "project": project, "text": text })).is_err() {
      return respond_json(s, "503 Service Unavailable", &json!({ "error": "miso's window isn't answering" }));
    }
    // the quick readback: shown at once as the next message; when Claude Code records it,
    // that copy is not shown again (Transcript::pending)
    // (a local transcript is read first; a remote one is not fetched here, which takes
    // seconds over ssh: the page waits on this answer before it shows anything)
    if !ppath.contains(':') {
      let _ = self.messages(&project, &ppath, u64::MAX);
    }
    let mut all = self.transcripts.lock().unwrap();
    let t = all.entry(project.clone()).or_default();
    // steps in progress become a message first: the page reads only ids above the last it has
    t.flush_steps(&project);
    let id = t.messages.last().and_then(|m| m["id"].as_u64()).unwrap_or(0) + 1;
    t.messages.push(json!({ "id": id, "from": human_name(), "at": utc_now(), "text": text, "strand": "people" }));
    t.pending.push((text.to_string(), Instant::now()));
    respond_json(s, "200 OK", &json!({ "id": id }))
  }
}

/// The person's name: their huddle account's (asked once, with the human key), else
/// the login name.
fn human_name() -> String {
  static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
  NAME
    .get_or_init(|| {
      let key = dirs::home_dir().map(|h| h.join(".huddle").join("human-key")).filter(|k| k.is_file());
      let asked = key.and_then(|k| {
        // the key goes from its file (curl's name@file), never on a command line
        let out = std::process::Command::new("curl")
          .args(["-sf", "--max-time", "5", "https://huddle.xn--nb-lkaa.org/account/whoami", "--data-urlencode"])
          .arg(format!("human_key@{}", k.display()))
          .output()
          .ok()?;
        let v: Value = serde_json::from_slice(&out.stdout).ok()?;
        v["human"].as_str().filter(|h| !h.is_empty()).map(String::from)
      });
      asked.unwrap_or_else(|| std::env::var("USER").unwrap_or_else(|_| "you".into()))
    })
    .clone()
}

fn html_escape(s: &str) -> String {
  s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn reads_a_transcript() {
    let dir = std::env::temp_dir().join(format!("miso-chat-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let f = dir.join("s.jsonl");
    let lines = [
      json!({"type":"user","turnOrigin":"human","timestamp":"2026-12-09T10:00:00Z","message":{"content":"hello"}}),
      json!({"type":"assistant","timestamp":"2026-12-09T10:00:01Z","message":{"content":[{"type":"thinking","thinking":"x"}]}}),
      json!({"type":"assistant","timestamp":"2026-12-09T10:00:02Z","message":{"content":[{"type":"text","text":"Looking."}]}}),
      json!({"type":"assistant","timestamp":"2026-12-09T10:00:03Z","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"ls -la\nmore","description":"List files"}}]}}),
      json!({"type":"user","timestamp":"2026-12-09T10:00:04Z","message":{"content":[{"type":"tool_result","content":"a b"}]}}),
      json!({"type":"assistant","timestamp":"2026-12-09T10:00:05Z","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/x/y.rs"}}]}}),
      json!({"type":"user","turnOrigin":"task_notification","timestamp":"2026-12-09T10:00:06Z","message":{"content":"<task-notification>"}}),
      json!({"type":"assistant","timestamp":"2026-12-09T10:00:07Z","message":{"content":[{"type":"text","text":"Done."}]}}),
      json!({"type":"user","turnOrigin":"human","isMeta":true,"message":{"content":"skill text"}}),
    ];
    let mut text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    text.push_str("{\"type\":\"user\",\"turnOrigin\":\"hu"); // a line still being written
    std::fs::write(&f, &text).unwrap();
    let mut t = Transcript { path: f.clone(), ..Default::default() };
    t.update("ash", "miso");
    let got: Vec<(u64, String)> = t.messages.iter().map(|m| (m["id"].as_u64().unwrap(), m["text"].as_str().unwrap().to_string())).collect();
    assert_eq!(got, vec![(100, "hello".into()), (300, "Looking.".into()), (400, "".into()), (800, "Done.".into())]);
    assert_eq!(t.messages[0]["strand"], "people");
    assert_eq!(t.messages[2]["steps"], json!(["Bash: List files", "Read: /x/y.rs"]));
    assert_eq!(t.messages[2]["steps_label"], "2 steps");
    // the rest of the last line arrives
    std::fs::OpenOptions::new().append(true).open(&f).unwrap().write_all(b"man\",\"message\":{\"content\":\"again\"}}\n").unwrap();
    t.update("ash", "miso");
    assert_eq!(t.messages.last().unwrap()["text"], "again");
    assert_eq!(t.messages.last().unwrap()["id"], 1000);
    // a message sent from the page is shown at once, and not again when it is recorded
    let id = t.messages.last().unwrap()["id"].as_u64().unwrap() + 1;
    t.messages.push(json!({"id": id, "from": "ash", "at": "", "text": "quick", "strand": "people"}));
    t.pending.push(("quick".into(), Instant::now()));
    std::fs::OpenOptions::new().append(true).open(&f).unwrap().write_all(b"{\"type\":\"user\",\"turnOrigin\":\"human\",\"message\":{\"content\":\"quick\"}}\n").unwrap();
    t.update("ash", "miso");
    assert_eq!(t.messages.iter().filter(|m| m["text"] == "quick").count(), 1);
    assert!(t.pending.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
  }

  #[test]
  fn days() {
    let t = utc_today();
    assert!(t.len() == 10 && t.starts_with("20") && &t[4..5] == "-" && &t[7..8] == "-");
    assert_eq!(day_of(&json!({"at": "2026-12-09T23:59:59.000Z"})).as_deref(), Some("2026-12-09"));
    let msgs = vec![
      json!({"from": "ash", "strand": "people", "text": "hi"}),
      json!({"from": "miso", "text": "", "steps": ["Bash: ls"]}),
      json!({"from": "miso", "text": "done"}),
    ];
    assert_eq!(day_text(&msgs, "ash"), "ash: hi\n\n[miso steps: Bash: ls]\n\nmiso: done\n\n");
    let long = vec![json!({"from": "miso", "text": "é".repeat(200_000)})];
    let cut = day_text(&long, "ash");
    assert!(cut.len() < 310_000 && cut.contains("left out"));
  }

  #[test]
  fn names() {
    assert_eq!(code_for("my proj.x"), "my-proj-x");
    assert!(claude_dir("/Users/a/projects/ftr/.claude/w").ends_with("-Users-a-projects-ftr--claude-w"));
  }
}
