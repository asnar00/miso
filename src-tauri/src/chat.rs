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
}

pub struct Chat {
  pub port: u16,
  home: PathBuf,
  misod_port: u16,
  app: AppHandle,
  transcripts: Mutex<HashMap<String, Transcript>>,
  viewer: Mutex<Option<String>>,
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
    let mut r = BufReader::new(f);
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
      viewer: Mutex::new(None),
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

  /// The project (name, path) a code names, from misod's state.
  fn project(&self, code: &str) -> Option<(String, String)> {
    let st = crate::misod_get(self.misod_port, "/state")?;
    st["projects"].as_array()?.iter().find_map(|p| {
      let name = p["name"].as_str()?;
      (code_for(name) == code && p["browser"].as_bool() != Some(true)).then(|| (name.to_string(), p["path"].as_str().unwrap_or("").to_string()))
    })
  }

  fn transcript_path(&self, project: &str, path: &str) -> Option<PathBuf> {
    let recorded = std::fs::read_to_string(self.home.join("sessions").join(project)).ok().map(|s| PathBuf::from(s.trim()));
    recorded.filter(|p| p.is_file()).or_else(|| newest_jsonl(&claude_dir(path)))
  }

  /// The project's messages with id > after, read fresh from its transcript.
  fn messages(&self, project: &str, path: &str, after: u64) -> Vec<Value> {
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

  fn handle(&self, mut s: TcpStream) {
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
      ("GET", [code, "feed"]) => {
        let Some((project, ppath)) = self.project(code) else {
          return respond_json(&mut s, "404 Not Found", &json!({ "error": "no such project" }));
        };
        let after: u64 = query.split('&').find_map(|kv| kv.strip_prefix("after=")).and_then(|v| v.parse().ok()).unwrap_or(0);
        let t0 = Instant::now();
        let mut msgs = self.messages(&project, &ppath, after);
        while msgs.is_empty() && t0.elapsed() < Duration::from_secs(25) {
          std::thread::sleep(Duration::from_millis(300));
          msgs = self.messages(&project, &ppath, after);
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
            "removed": [], "edited": [], "summaries": [],
            "messages": msgs,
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
        respond(&mut s, "200 OK", "text/html; charset=utf-8", page.as_bytes())
      }
      _ => respond_json(&mut s, "404 Not Found", &json!({ "error": "not here" })),
    }
  }

  /// Text typed in the page: into the agent's terminal (by the interface), then answer
  /// with the id it gets in the feed once Claude Code records it (or the next id).
  fn say(&self, s: &mut TcpStream, body: &Value) {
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
    let before = self.messages(&project, &ppath, 0).last().and_then(|m| m["id"].as_u64()).unwrap_or(0);
    if self.app.emit_to("ui", "chat-say", json!({ "project": project, "text": text })).is_err() {
      return respond_json(s, "503 Service Unavailable", &json!({ "error": "miso's window isn't answering" }));
    }
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(3) {
      let mine = self.messages(&project, &ppath, before).into_iter().find(|m| m["strand"] == "people" && m["text"] == text);
      if let Some(m) = mine {
        return respond_json(s, "200 OK", &json!({ "id": m["id"] }));
      }
      std::thread::sleep(Duration::from_millis(200));
    }
    // queued behind a turn in progress: it shows when Claude Code takes it
    respond_json(s, "200 OK", &json!({ "id": before + 1 }))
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
    let _ = std::fs::remove_dir_all(&dir);
  }

  #[test]
  fn names() {
    assert_eq!(code_for("my proj.x"), "my-proj-x");
    assert!(claude_dir("/Users/a/projects/ftr/.claude/w").ends_with("-Users-a-projects-ftr--claude-w"));
  }
}
