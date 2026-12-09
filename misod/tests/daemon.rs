//! Runs the misod binary on a scratch MISO_HOME and a free port, and drives it the way
//! the interface and agents do.

use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
  io::{Read, Write},
  net::TcpStream,
  path::{Path, PathBuf},
  process::{Child, Command, Stdio},
  time::{Duration, Instant},
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Misod {
  child: Child,
}

impl Drop for Misod {
  fn drop(&mut self) {
    let _ = self.child.kill();
    let _ = self.child.wait();
  }
}

fn start(home: &Path, port: u16) -> Misod {
  start_with(home, port, &[])
}

fn start_with(home: &Path, port: u16, env: &[(&str, &str)]) -> Misod {
  let child = Command::new(env!("CARGO_BIN_EXE_misod"))
    .env("MISO_HOME", home)
    .env("MISO_PORT", port.to_string())
    // not this machine's GPU taint or boot holds (tests/gpu.rs covers them)
    .env("MISO_FALLBACK_HOST", "")
    .env("MISO_UPDATE", "")
    .env("MISO_GPU_CMD", "")
    .env("MISO_BOOT_TIME", "")
    .envs(env.iter().copied())
    .stderr(Stdio::null())
    .spawn()
    .unwrap();
  let m = Misod { child };
  let t0 = Instant::now();
  while get(port, "/health").is_err() {
    assert!(t0.elapsed() < Duration::from_secs(10), "misod didn't start");
    std::thread::sleep(Duration::from_millis(50));
  }
  m
}

fn free_port() -> u16 {
  std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// GET path → (status, json)
fn get(port: u16, path: &str) -> std::io::Result<(u16, Value)> {
  let mut s = TcpStream::connect(("127.0.0.1", port))?;
  write!(s, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")?;
  let mut r = String::new();
  s.read_to_string(&mut r)?;
  let (head, body) = r.split_once("\r\n\r\n").unwrap();
  let status = head.split(' ').nth(1).unwrap().parse().unwrap();
  Ok((status, serde_json::from_str(body).unwrap()))
}

fn ok(port: u16, path: &str) -> Value {
  let (st, v) = get(port, path).unwrap();
  assert_eq!(st, 200, "{path}: {v}");
  v
}

async fn connect(port: u16) -> Ws {
  connect_async(format!("ws://127.0.0.1:{port}/ws")).await.unwrap().0
}

async fn send(ws: &mut Ws, v: Value) {
  ws.send(Message::Text(v.to_string().into())).await.unwrap();
}

/// Next message for which `f` returns Some, within 10 s.
async fn until<T>(ws: &mut Ws, mut f: impl FnMut(&Value) -> Option<T>) -> T {
  let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
  loop {
    let msg = tokio::time::timeout_at(deadline, ws.next()).await.expect("timed out").unwrap().unwrap();
    if let Message::Text(t) = msg {
      let v: Value = serde_json::from_str(&t).unwrap();
      if let Some(x) = f(&v) {
        return x;
      }
    }
  }
}

fn b64(v: &Value) -> String {
  String::from_utf8_lossy(&base64::engine::general_purpose::STANDARD.decode(v.as_str().unwrap()).unwrap()).into()
}

fn scratch(name: &str) -> PathBuf {
  let d = std::env::temp_dir().join(format!("misod-test-{name}-{}", std::process::id()));
  let _ = std::fs::remove_dir_all(&d);
  std::fs::create_dir_all(&d).unwrap();
  d
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_end_to_end() {
  let home = scratch("home");
  let folder = scratch("proj");
  // an existing state with a field this version doesn't know about
  std::fs::write(
    home.join("state.json"),
    json!({ "projects": [], "future": { "x": 1 }, "split": 0.5 }).to_string(),
  )
  .unwrap();
  let port = free_port();
  let m = start(&home, port);

  let h = ok(port, "/health");
  assert_eq!(h["ok"], true);
  assert_eq!(h["pid"], m.child.id());

  let mut ws = connect(port).await;
  let st = until(&mut ws, |v| (v["t"] == "state").then(|| v["state"].clone())).await;
  assert_eq!(st["api"], format!("http://127.0.0.1:{port}"));
  assert_eq!(st["future"]["x"], 1);

  // add a project; errors come back as {"t":"error"}
  send(&mut ws, json!({ "t": "project_add", "name": "t", "path": "/no/such/folder" })).await;
  let e = until(&mut ws, |v| (v["t"] == "error").then(|| v["message"].clone())).await;
  assert!(e.as_str().unwrap().contains("no folder"), "{e}");
  send(&mut ws, json!({ "t": "project_add", "name": "t", "path": folder.to_str().unwrap(), "command": "", "select": true })).await;
  until(&mut ws, |v| (v["t"] == "state" && v["state"]["active"] == "t").then_some(())).await;

  // terminal: open, type, see output
  send(&mut ws, json!({ "t": "pty_open", "project": "t", "cols": 80, "rows": 24 })).await;
  until(&mut ws, |v| (v["t"] == "pty_replay").then_some(())).await;
  send(&mut ws, json!({ "t": "pty_write", "project": "t", "data": "echo hel''lo-$MISO_PROJECT\r" })).await;
  let mut out = String::new();
  until(&mut ws, |v| {
    if v["t"] == "pty" {
      out += &b64(&v["data"]);
    }
    out.contains("hello-t").then_some(())
  })
  .await;

  // a second interface gets it all in the replay
  let mut ws2 = connect(port).await;
  send(&mut ws2, json!({ "t": "pty_open", "project": "t", "cols": 80, "rows": 24 })).await;
  let replay = until(&mut ws2, |v| (v["t"] == "pty_replay").then(|| b64(&v["data"]))).await;
  assert!(replay.contains("hello-t"), "{replay}");
  drop(ws2);

  // HTTP API
  let tab = ok(port, "/open?project=t&url=example.com");
  assert_eq!(tab["url"], "https://example.com");
  let id = tab["id"].as_u64().unwrap();
  let tabs = ok(port, "/tabs?project=t");
  assert_eq!(tabs["active_tab"], id);
  ok(port, "/open?url=localhost:3000"); // project defaults to the selected one
  ok(port, &format!("/select?project=t&tab={id}"));
  ok(port, "/navigate?url=https://example.org/");
  let cmd = until(&mut ws, |v| (v["t"] == "cmd").then(|| v.clone())).await;
  assert_eq!(cmd["op"], "navigate");
  assert_eq!(cmd["tab"], id);
  assert_eq!(cmd["url"], "https://example.org/");
  ok(port, "/reload");
  let cmd = until(&mut ws, |v| (v["t"] == "cmd").then(|| v.clone())).await;
  assert_eq!(cmd["op"], "reload");
  send(&mut ws, json!({ "t": "tab_update", "id": id, "title": "Example", "loading": false })).await;
  send(&mut ws, json!({ "t": "set_split", "split": 0.3 })).await;
  send(&mut ws, json!({ "t": "set_ui", "ui": { "font_size": 15, "gone": 1 } })).await;
  send(&mut ws, json!({ "t": "set_ui", "ui": { "gone": null, "later": "x" } })).await;
  send(&mut ws, json!({ "t": "set_window", "window": { "x": 1, "y": 2, "w": 800, "h": 600 } })).await;
  ok(port, "/status?status=working");
  assert_eq!(get(port, "/status?status=bogus").unwrap().0, 400);
  assert_eq!(get(port, "/nope").unwrap().0, 400);
  assert_eq!(get(port, "/tabs?project=nope").unwrap().0, 400);
  let other = ok(port, "/tabs")["tabs"][1]["id"].as_u64().unwrap();
  // tabs reorder: the second moves to the front
  send(&mut ws, json!({ "t": "tab_move", "project": "t", "id": other, "to": 0 })).await;
  until(&mut ws, |v| (v["t"] == "state" && v["state"]["projects"][0]["tabs"][0]["id"] == other).then_some(())).await;
  assert_eq!(ok(port, "/tabs")["tabs"][1]["id"], id);
  ok(port, &format!("/close?tab={other}"));
  ok(port, "/project?name=t");
  std::thread::sleep(Duration::from_millis(200));
  let st = ok(port, "/state");
  let p = &st["projects"][0];
  assert_eq!(p["status"], "working");
  assert_eq!(p["tabs"].as_array().unwrap().len(), 1);
  assert_eq!(p["tabs"][0]["title"], "Example");
  assert_eq!(p["tabs"][0]["url"], "https://example.org/");
  assert_eq!(st["split"], 0.3);
  assert_eq!(st["ui"], json!({ "font_size": 15, "later": "x" }));
  assert_eq!(st["window"]["w"], 800.0);

  // the file matches, and survives a restart
  let file: Value = serde_json::from_slice(&std::fs::read(home.join("state.json")).unwrap()).unwrap();
  assert_eq!(file["projects"][0]["tabs"][0]["title"], "Example");
  assert_eq!(file["future"]["x"], 1);
  assert!(home.join("misod.pid").exists());
  drop(ws);
  drop(m);
  let _m = start(&home, port);
  let st = ok(port, "/state");
  assert_eq!(st["projects"][0]["name"], "t");
  assert_eq!(st["projects"][0]["tabs"][0]["url"], "https://example.org/");
  assert_eq!(st["future"]["x"], 1);

  // web pages can't connect
  let mut req = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
    format!("ws://127.0.0.1:{port}/ws"),
  )
  .unwrap();
  req.headers_mut().insert("origin", "https://evil.example".parse().unwrap());
  assert!(connect_async(req).await.is_err());
  let token = std::fs::read_to_string(home.join("token")).unwrap();
  let mut req = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
    format!("ws://127.0.0.1:{port}/ws?token={token}"),
  )
  .unwrap();
  req.headers_mut().insert("origin", "http://127.0.0.1:1431".parse().unwrap());
  assert!(connect_async(req).await.is_ok());

  // closing a project ends its terminal
  let mut ws = connect(port).await;
  send(&mut ws, json!({ "t": "project_close", "name": "t" })).await;
  until(&mut ws, |v| (v["t"] == "state" && v["state"]["projects"].as_array().unwrap().len() == 1).then_some(())).await;
}

/// Terminal output for `project` until it contains `want`.
async fn output_until(ws: &mut Ws, project: &str, want: &str) -> String {
  let mut out = String::new();
  until(ws, |v| {
    if (v["t"] == "pty" || v["t"] == "pty_replay") && v["project"] == project {
      out += &b64(&v["data"]);
    }
    out.contains(want).then_some(())
  })
  .await;
  out
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_prompts_and_statuses() {
  let home = scratch("home2");
  let folder = scratch("proj2");
  // a stand-in for claude that only prints its arguments (never the real one)
  let bin = scratch("bin2");
  let fake = bin.join("claude");
  std::fs::write(&fake, "#!/bin/sh\nprintf 'ARGS[%s]:' \"$#\"; for a in \"$@\"; do printf ' <%s>' \"$a\"; done; echo\n").unwrap();
  std::os::unix::fs::PermissionsExt::set_mode(&mut std::fs::metadata(&fake).unwrap().permissions(), 0o755);
  std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
  let fake = fake.to_str().unwrap();
  let port = free_port();
  let _m = start_with(&home, port, &[("SHELL", "/bin/sh"), ("HOME", home.to_str().unwrap())]);
  let mut ws = connect(port).await;
  let f = folder.to_str().unwrap();

  // new projects get `claude --dangerously-skip-permissions` unless told otherwise; "" means just the shell
  send(&mut ws, json!({ "t": "project_add", "name": "dflt", "path": f })).await;
  send(&mut ws, json!({ "t": "project_add", "name": "bare", "path": f, "command": "" })).await;
  let st = until(&mut ws, |v| (v["t"] == "state" && v["state"]["projects"].as_array().unwrap().len() == 3).then(|| v["state"].clone())).await;
  assert_eq!(st["projects"][0]["command"], "claude --dangerously-skip-permissions");
  assert_eq!(st["projects"][1]["command"], Value::Null);
  // the first project is selected; a later add without "select" leaves it selected
  assert_eq!(st["active"], "dflt");
  // settable over HTTP and the WebSocket
  ok(port, "/project_set?name=dflt&command=claude%20--model%20x");
  assert_eq!(get(port, "/project_set?name=dflt").unwrap().0, 400);
  assert_eq!(get(port, "/project_set?name=nope&command=x").unwrap().0, 400);
  std::thread::sleep(Duration::from_millis(100));
  assert_eq!(ok(port, "/state")["projects"][0]["command"], "claude --model x");
  send(&mut ws, json!({ "t": "project_set", "name": "dflt", "command": null })).await;
  until(&mut ws, |v| (v["t"] == "state" && v["state"]["projects"][0]["command"].is_null()).then_some(())).await;
  send(&mut ws, json!({ "t": "project_close", "name": "dflt" })).await;
  send(&mut ws, json!({ "t": "project_close", "name": "bare" })).await;

  // a fresh restart prompt: passed to the agent once (continuing), then deleted
  let prompts = home.join("prompts");
  std::fs::create_dir_all(&prompts).unwrap();
  let text = "Don't `rm` $HOME; say \"hi\"";
  std::fs::write(prompts.join("p"), text).unwrap();
  std::fs::write(prompts.join("ready"), "").unwrap();
  send(&mut ws, json!({ "t": "project_add", "name": "p", "path": f, "command": format!("{fake} --flag"), "select": true })).await;
  until(&mut ws, |v| (v["t"] == "state" && v["state"]["active"] == "p").then_some(())).await;
  send(&mut ws, json!({ "t": "pty_open", "project": "p", "cols": 200, "rows": 24 })).await;
  output_until(&mut ws, "p", &format!("ARGS[3]: <--continue> <--flag> <{text}>")).await;
  assert!(!prompts.join("p").exists());

  // a stale one (over 30 minutes old) is deleted, not used: the agent continues with
  // miso's own resume prompt instead
  let old = prompts.join("q");
  std::fs::write(&old, "stale").unwrap();
  std::fs::File::options().write(true).open(&old).unwrap()
    .set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::now() - Duration::from_secs(31 * 60)))
    .unwrap();
  send(&mut ws, json!({ "t": "project_add", "name": "q", "path": f, "command": format!("{fake} --flag"), "select": true })).await;
  until(&mut ws, |v| (v["t"] == "state" && v["state"]["active"] == "q").then_some(())).await;
  send(&mut ws, json!({ "t": "pty_open", "project": "q", "cols": 200, "rows": 24 })).await;
  output_until(&mut ws, "q", "ARGS[3]: <--continue> <--flag> <miso restarted this terminal").await;
  assert!(!old.exists());

  // statuses: set by the hook's endpoint; the terminal ending clears it
  send(&mut ws, json!({ "t": "project_add", "name": "x", "path": f, "command": "exit", "select": true })).await;
  until(&mut ws, |v| (v["t"] == "state" && v["state"]["active"] == "x").then_some(())).await;
  for s in ["working", "waiting", "idle", "unknown", "waiting"] {
    ok(port, &format!("/status?project=x&status={s}"));
  }
  assert_eq!(get(port, "/status?project=x&status=busy").unwrap().0, 400);
  assert_eq!(get(port, "/status?project=nope&status=idle").unwrap().0, 400);
  until(&mut ws, |v| (v["t"] == "state" && v["state"]["projects"][2]["status"] == "waiting").then_some(())).await;
  send(&mut ws, json!({ "t": "pty_open", "project": "x", "cols": 80, "rows": 24 })).await;
  until(&mut ws, |v| (v["t"] == "pty_exit" && v["project"] == "x").then_some(())).await;
  until(&mut ws, |v| (v["t"] == "state" && v["state"]["projects"][2]["status"] == "unknown").then_some(())).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_start_after_the_update() {
  let home = scratch("home-upd");
  let folder = scratch("proj-upd");
  let marker = home.join("updated");
  let update = format!("sleep 1; echo UPDATED > {}", marker.display());
  let port = free_port();
  let _m = start_with(&home, port, &[("SHELL", "/bin/sh"), ("HOME", home.to_str().unwrap()), ("MISO_UPDATE", &update)]);
  let mut ws = connect(port).await;
  let f = folder.to_str().unwrap();
  // a local agent's terminal waits for misod's update, then types its command
  send(&mut ws, json!({ "t": "project_add", "name": "u", "path": f, "command": format!("cat {}", marker.display()) })).await;
  send(&mut ws, json!({ "t": "project_add", "name": "sh", "path": f, "command": "" })).await;
  until(&mut ws, |v| (v["t"] == "state" && v["state"]["projects"].as_array().unwrap().len() == 3).then_some(())).await;
  send(&mut ws, json!({ "t": "pty_open", "project": "u", "cols": 120, "rows": 24 })).await;
  // a project with no command (just the shell) doesn't wait
  send(&mut ws, json!({ "t": "pty_open", "project": "sh", "cols": 120, "rows": 24 })).await;
  output_until(&mut ws, "u", "miso: updating claude").await;
  assert!(!marker.exists());
  send(&mut ws, json!({ "t": "pty_write", "project": "sh", "data": "echo SHELL-READY\r" })).await;
  output_until(&mut ws, "sh", "SHELL-READY\r\n").await;
  assert!(!marker.exists(), "the plain shell started during the update");
  output_until(&mut ws, "u", "UPDATED").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn statuses_from_terminal_output() {
  let home = scratch("home-sig");
  let folder = scratch("proj-sig");
  let port = free_port();
  let _m = start_with(&home, port, &[("SHELL", "/bin/sh"), ("HOME", home.to_str().unwrap())]);
  let mut ws = connect(port).await;
  // a stand-in agent: a spinner title (working), ✳ (stopped), then a bell (wants Ash)
  let script = folder.join("agent.sh");
  std::fs::write(&script, "printf '\\033]0;\\342\\227\\220 task\\007'; sleep 1; printf '\\033]0;\\342\\234\\263 task\\007'; sleep 1; printf '\\007'; sleep 30\n").unwrap();
  let cmd = format!("sh {}", script.display());
  send(&mut ws, json!({ "t": "project_add", "name": "s", "path": folder.to_str().unwrap(), "command": cmd })).await;
  until(&mut ws, |v| (v["t"] == "state" && v["state"]["projects"].as_array().unwrap().len() == 2).then_some(())).await;
  send(&mut ws, json!({ "t": "pty_open", "project": "s", "cols": 120, "rows": 24 })).await;
  let status = |want: &'static str| move |v: &Value| (v["t"] == "state" && v["state"]["projects"][0]["status"] == want).then_some(());
  until(&mut ws, status("working")).await;
  until(&mut ws, status("idle")).await;
  until(&mut ws, status("waiting")).await;
  // Ash typing clears it; the terminal's own replies (ESC ...) don't
  send(&mut ws, json!({ "t": "pty_write", "project": "s", "data": "\u{1b}[I" })).await;
  std::thread::sleep(Duration::from_millis(200));
  assert_eq!(ok(port, "/state")["projects"][0]["status"], "waiting");
  send(&mut ws, json!({ "t": "pty_write", "project": "s", "data": "y" })).await;
  until(&mut ws, status("idle")).await;
}

/// misod keeps a browser tab set: a project with tabs and no terminal, always last.
#[tokio::test]
async fn the_browser_tab_set() {
  let home = scratch("home");
  let folder = scratch("proj");
  let port = free_port();
  // a home with no ~/projects/miso, so the first run starts with no project of its own
  let _m = start_with(&home, port, &[("HOME", home.to_str().unwrap())]);
  let st = ok(port, "/state");
  assert_eq!(st["projects"].as_array().unwrap().len(), 1);
  assert_eq!(st["projects"][0]["name"], "web");
  assert_eq!(st["projects"][0]["browser"], true);
  let mut ws = connect(port).await;
  send(&mut ws, json!({ "t": "project_add", "name": "t", "path": folder.to_str().unwrap(), "command": "" })).await;
  let st = until(&mut ws, |v| (v["t"] == "state" && v["state"]["projects"].as_array().unwrap().len() == 2).then(|| v["state"].clone())).await;
  assert_eq!(st["projects"][0]["name"], "t");
  assert!(st["projects"][0].get("browser").is_none());
  assert_eq!(st["projects"][1]["name"], "web");
  // tabs like any project; no terminal; it can't be closed
  ok(port, "/open?project=web&url=https://example.org/");
  assert_eq!(ok(port, "/state")["projects"][1]["tabs"][0]["url"], "https://example.org/");
  send(&mut ws, json!({ "t": "pty_open", "project": "web", "cols": 80, "rows": 24 })).await;
  until(&mut ws, |v| (v["t"] == "error" && v["message"].as_str().unwrap_or("").contains("no terminal")).then_some(())).await;
  send(&mut ws, json!({ "t": "project_close", "name": "web" })).await;
  until(&mut ws, |v| (v["t"] == "error" && v["message"].as_str().unwrap_or("").contains("stays")).then_some(())).await;
}
