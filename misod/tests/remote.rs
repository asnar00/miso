//! Remote projects, with a fake connect command (MISO_CONNECT) standing in for ssh: it
//! drops the connection, comes back, ends cleanly, and sends a `show` escape sequence
//! the way the mini's `show` script does. Runs the misod binary on a scratch home.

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

struct Misod(Child);

impl Drop for Misod {
  fn drop(&mut self) {
    let _ = self.0.kill();
    let _ = self.0.wait();
  }
}

fn start(home: &Path, port: u16, connect: &str) -> Misod {
  start_with(home, port, &[("MISO_CONNECT", connect)])
}

fn start_with(home: &Path, port: u16, env: &[(&str, &str)]) -> Misod {
  let mut c = Command::new(env!("CARGO_BIN_EXE_misod"));
  c.env("MISO_HOME", home).env("MISO_PORT", port.to_string()).env_remove("MISO_CONNECT").env("MISO_FALLBACK_HOST", "").env("MISO_UPDATE", "");
  for (k, v) in env {
    c.env(k, v);
  }
  let child = c.stderr(Stdio::null()).spawn().unwrap();
  let m = Misod(child);
  let t0 = Instant::now();
  while get(port, "/health").is_err() {
    assert!(t0.elapsed() < Duration::from_secs(10), "misod didn't start");
    std::thread::sleep(Duration::from_millis(50));
  }
  m
}

fn get(port: u16, path: &str) -> std::io::Result<(u16, Value)> {
  let mut s = TcpStream::connect(("127.0.0.1", port))?;
  write!(s, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")?;
  let mut r = String::new();
  s.read_to_string(&mut r)?;
  let (head, body) = r.split_once("\r\n\r\n").unwrap();
  Ok((head.split(' ').nth(1).unwrap().parse().unwrap(), serde_json::from_str(body).unwrap()))
}

async fn send(ws: &mut Ws, v: Value) {
  ws.send(Message::Text(v.to_string().into())).await.unwrap();
}

async fn next(ws: &mut Ws, deadline: tokio::time::Instant) -> Value {
  loop {
    let Ok(msg) = tokio::time::timeout_at(deadline, ws.next()).await else { return json!({ "t": "timeout" }) };
    let msg = msg.unwrap().unwrap();
    if let Message::Text(t) = msg {
      return serde_json::from_str(&t).unwrap();
    }
  }
}

/// Terminal output (appended to `out.0`) until it contains `want` after `out.1`, where
/// the last match ended; panics on pty_exit.
async fn output_until(ws: &mut Ws, out: &mut (String, usize), want: &str) {
  let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
  loop {
    if let Some(k) = out.0[out.1..].find(want) {
      out.1 += k + want.len();
      return;
    }
    let v = next(ws, deadline).await;
    match v["t"].as_str() {
      Some("pty") => out.0.push_str(&String::from_utf8_lossy(
        &base64::engine::general_purpose::STANDARD.decode(v["data"].as_str().unwrap()).unwrap(),
      )),
      Some("timeout") => panic!("timed out waiting for {want:?}; output: {}", out.0),
      Some("pty_exit") => panic!("terminal ended waiting for {want:?}; output: {}", out.0),
      _ => {}
    }
  }
}

fn scratch(name: &str) -> PathBuf {
  let d = std::env::temp_dir().join(format!("misod-remote-{name}-{}", std::process::id()));
  let _ = std::fs::remove_dir_all(&d);
  std::fs::create_dir_all(&d).unwrap();
  d
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_project_reconnects_and_shows() {
  let home = scratch("home");
  let count = home.join("attempts");
  // attempt 1: says hello, sends `show`, then the connection "drops" (ssh's 255);
  // attempt 2: waits for a line, then the session ends cleanly; attempt 3: stays up.
  let show = base64::engine::general_purpose::STANDARD.encode("1|123|http://localhost:3000/\n");
  let fake = format!(
    r#"n=$(( $(cat '{c}' 2>/dev/null || echo 0) + 1 )); echo $n > '{c}'
echo "attempt $n: $MISO_HOST $MISO_PROJECT $MISO_REMOTE_PATH"
case $n in
  1) printf '\033]1337;SetUserVar=deskshow=%s\007' '{show}'; exit 255 ;;
  2) read line; echo "got $line"; exit 0 ;;
  *) exec cat ;;
esac"#,
    c = count.display()
  );
  let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
  let _m = start(&home, port, &fake);
  let mut ws = connect_async(format!("ws://127.0.0.1:{port}/ws")).await.unwrap().0;

  // names are checked; "host:name" projects need no folder here
  send(&mut ws, json!({ "t": "project_add", "name": "a b", "host": "box" })).await;
  let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
  loop {
    let v = next(&mut ws, deadline).await;
    assert_ne!(v["t"], "timeout");
    if v["t"] == "error" {
      assert!(v["message"].as_str().unwrap().contains("bad remote project name"), "{v}");
      break;
    }
  }
  send(&mut ws, json!({ "t": "project_add", "name": "proj", "host": "box", "command": "claude" })).await;
  send(&mut ws, json!({ "t": "pty_open", "project": "proj", "cols": 80, "rows": 24 })).await;

  let mut out = (String::new(), 0);
  output_until(&mut ws, &mut out, "attempt 1: box proj ~/projects/proj").await;
  output_until(&mut ws, &mut out, "lost the connection to box (exit 255)").await;
  assert!(!out.0.contains("claude"), "the command isn't typed into a remote terminal: {}", out.0);
  // the show escape opened a tab
  let tabs = get(port, "/tabs?project=proj").unwrap().1;
  assert_eq!(tabs["tabs"][0]["url"], "http://localhost:3000/", "{tabs}");

  // reconnects by itself after the backoff
  output_until(&mut ws, &mut out, "attempt 2").await;
  send(&mut ws, json!({ "t": "pty_write", "project": "proj", "data": "hi\r" })).await;
  output_until(&mut ws, &mut out, "got hi").await;
  // a clean end waits for a key
  output_until(&mut ws, &mut out, "the session on box ended").await;
  tokio::time::sleep(Duration::from_millis(300)).await;
  assert_eq!(std::fs::read_to_string(&count).unwrap().trim(), "2");
  send(&mut ws, json!({ "t": "pty_write", "project": "proj", "data": "x" })).await;
  output_until(&mut ws, &mut out, "attempt 3").await;

  // ctrl-C while waiting closes the terminal
  send(&mut ws, json!({ "t": "pty_write", "project": "proj", "data": "\x04" })).await; // EOF to cat: clean end
  output_until(&mut ws, &mut out, "ended; any key").await;
  send(&mut ws, json!({ "t": "pty_write", "project": "proj", "data": "\x03" })).await;
  let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
  loop {
    let t = next(&mut ws, deadline).await["t"].clone();
    assert_ne!(t, "timeout", "the terminal didn't end on ctrl-C");
    if t == "pty_exit" {
      break;
    }
  }
}

#[test]
fn remote_listing_uses_the_hosts_list_command() {
  let home = scratch("list");
  std::fs::write(
    home.join("hosts.json"),
    json!({ "box": { "list": "printf 'huddle.sock\\n/h/projects/ftr/.git\\n/h/huddle/.git\\n'" } }).to_string(),
  )
  .unwrap();
  let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
  let _m = start(&home, port, "true");
  let (st, v) = get(port, "/remote?host=box").unwrap();
  assert_eq!(st, 200, "{v}");
  assert_eq!(v["projects"], json!(["ftr", "huddle"]));
  assert_eq!(v["chats"], json!(["huddle"]));
}

/// A plain ssh destination: `ssh -t <host> <attach script>`. A fake `ssh` on PATH runs
/// the script here with sh; with no dtach or tmux it says so and runs the command.
#[tokio::test(flavor = "multi_thread")]
async fn ssh_host_runs_the_attach_script() {
  let home = scratch("ssh");
  let bin = scratch("ssh-bin");
  std::fs::write(
    bin.join("ssh"),
    "#!/bin/sh\nfor a; do last=$a; done\necho \"[fake ssh $*]\" | head -c 60; echo\nexec /bin/sh -c \"$last\"\n",
  )
  .unwrap();
  Command::new("chmod").arg("+x").arg(bin.join("ssh")).status().unwrap();
  let path = format!("{}:/usr/bin:/bin", bin.display());
  let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
  let _m = start_with(&home, port, &[("PATH", &path), ("SHELL", "/bin/sh")]);
  let mut ws = connect_async(format!("ws://127.0.0.1:{port}/ws")).await.unwrap().0;
  send(&mut ws, json!({ "t": "project_add", "name": "proj", "host": "someone@box", "command": "echo agent-$((40+2))" })).await;
  send(&mut ws, json!({ "t": "pty_open", "project": "proj", "cols": 80, "rows": 24 })).await;
  let mut out = (String::new(), 0);
  output_until(&mut ws, &mut out, "[fake ssh -t -o ServerAliveInterval").await;
  output_until(&mut ws, &mut out, "no dtach or tmux here").await;
  output_until(&mut ws, &mut out, "agent-42").await;
}
