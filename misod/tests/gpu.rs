//! The GPU rules (misod/src/gpu.rs), driven over the HTTP API on a scratch MISO_HOME
//! and a free port, with a stub taint check (MISO_GPU_CMD) and a fake boot time.

use serde_json::{json, Value};
use std::{
  io::{Read, Write},
  net::TcpStream,
  path::{Path, PathBuf},
  process::{Child, Command, Stdio},
  time::{Duration, Instant},
};

struct Misod(Child);

impl Drop for Misod {
  fn drop(&mut self) {
    let _ = self.0.kill();
    let _ = self.0.wait();
  }
}

fn start(home: &Path, port: u16, boot: u64) -> Misod {
  let child = Command::new(env!("CARGO_BIN_EXE_misod"))
    .env("MISO_HOME", home)
    .env("MISO_PORT", port.to_string())
    .env("MISO_FALLBACK_HOST", "")
    .env("MISO_UPDATE", "")
    .env("MISO_GPU_CMD", home.join("gpu-stub"))
    .env("MISO_GPU_POLL", "0.1")
    .env("MISO_BOOT_TIME", boot.to_string())
    .stderr(Stdio::null())
    .spawn()
    .unwrap();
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

fn ok(port: u16, path: &str) -> Value {
  let (st, v) = get(port, path).unwrap();
  assert_eq!(st, 200, "{path}: {v}");
  v
}

fn refused(port: u16, path: &str) -> String {
  let (st, v) = get(port, path).unwrap();
  assert_eq!(st, 400, "{path}: {v}");
  v["error"].as_str().unwrap().to_string()
}

fn project(port: u16, name: &str) -> Value {
  ok(port, "/state")["projects"].as_array().unwrap().iter().find(|p| p["name"] == name).unwrap().clone()
}

/// [(paused, held)] for a project's tabs
fn tabs(port: u16, name: &str) -> Vec<(bool, bool)> {
  project(port, name)["tabs"]
    .as_array()
    .unwrap()
    .iter()
    .map(|t| (t["paused"].as_bool().unwrap(), t["held"].as_bool().unwrap()))
    .collect()
}

fn holder(port: u16) -> Value {
  ok(port, "/gpu")["holder"].clone()
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
  let t0 = Instant::now();
  while !f() {
    assert!(t0.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
    std::thread::sleep(Duration::from_millis(50));
  }
}

fn set_taint(home: &Path, tainted: bool) {
  let v = json!({
    "tainted": tainted,
    "reasons": if tainted { vec!["GPU progress timeout reset"] } else { vec![] },
    "recoveries": if tainted { 1 } else { 0 }, "resets": 0, "since": null,
  });
  std::fs::write(home.join("gpu.json"), v.to_string()).unwrap();
}

fn scratch(name: &str) -> PathBuf {
  let d = std::env::temp_dir().join(format!("misod-test-{name}-{}", std::process::id()));
  let _ = std::fs::remove_dir_all(&d);
  std::fs::create_dir_all(&d).unwrap();
  d
}

fn free_port() -> u16 {
  std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

#[test]
fn gpu_rules() {
  let home = scratch("gpu");
  let stub = home.join("gpu-stub");
  std::fs::write(&stub, format!("#!/bin/sh\ncat '{}'\n", home.join("gpu.json").display())).unwrap();
  #[cfg(unix)]
  std::fs::set_permissions(&stub, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
  set_taint(&home, false);
  // tabs 1 and 3 are heavy; the rest aren't (an old project `heavy` is ignored)
  let tab = |id: u64, heavy: bool| json!({ "id": id, "url": format!("https://example.com/{id}"), "title": "", "loading": false, "heavy": heavy });
  let proj = |name: &str, tabs: Vec<Value>, active: Option<u64>| {
    json!({ "name": name, "path": "/", "heavy": true, "status": "idle", "tabs": tabs, "active_tab": active })
  };
  std::fs::write(
    home.join("state.json"),
    json!({
      "active": "b",
      "next_id": 10,
      "gpu": { "holder": "b" },
      "projects": [
        proj("a", vec![tab(1, true), tab(2, false)], Some(1)),
        proj("b", vec![tab(3, true)], Some(3)),
        proj("mgr", vec![tab(4, false)], Some(4)),
        proj("c", vec![], None),
      ],
    })
    .to_string(),
  )
  .unwrap();
  let port = free_port();
  let boot = 1_700_000_000;
  // the marker says we've started this boot already: no holds
  std::fs::write(home.join("booted"), format!("{boot}\n")).unwrap();
  let m = start(&home, port, boot);

  // only heavy tabs are paused: a's heavy tab (b holds the GPU), not its light one
  assert_eq!(holder(port), "b");
  assert_eq!(tabs(port, "a"), [(true, false), (false, false)]);
  assert_eq!(tabs(port, "b"), [(false, false)]);
  assert_eq!(tabs(port, "mgr"), [(false, false)]);
  wait_for("the taint check", || ok(port, "/gpu")["checked"] == true);
  let h = ok(port, "/health");
  assert_eq!(h["gpu"]["holder"], "b");
  assert_eq!(h["gpu"]["tainted"], false);

  // opening a light tab takes nothing; a heavy one takes the GPU; latest request wins
  let t = ok(port, "/open?project=a&url=example.com");
  assert_eq!((t["paused"].clone(), t["heavy"].clone()), (json!(false), json!(false)));
  assert_eq!(holder(port), "b");
  let t = ok(port, "/open?project=a&url=example.com/scene&heavy=true");
  assert_eq!(t["paused"], false);
  assert_eq!(holder(port), "a");
  assert_eq!(tabs(port, "a"), [(false, false); 4]);
  assert_eq!(tabs(port, "b"), [(true, false)]);
  ok(port, "/navigate?project=b&tab=3&url=https://example.org/");
  assert_eq!(holder(port), "b");
  assert_eq!(tabs(port, "a"), [(true, false), (false, false), (false, false), (true, false)]);
  // navigating a light tab doesn't take it
  ok(port, "/navigate?project=a&tab=2&url=https://example.org/");
  assert_eq!(holder(port), "b");
  // reload, select, and selecting a project whose selected tab is heavy take it
  ok(port, "/reload?project=a&tab=1");
  assert_eq!(holder(port), "a");
  ok(port, "/select?project=b&tab=3");
  assert_eq!(holder(port), "b");
  ok(port, "/select?project=a&tab=2"); // light
  assert_eq!(holder(port), "b");
  ok(port, "/select?project=a&tab=1");
  ok(port, "/project?name=b");
  assert_eq!(holder(port), "b");
  ok(port, "/project?name=a");
  assert_eq!(holder(port), "a");
  // a project without pages doesn't take it, nor one with only light tabs
  ok(port, "/project?name=c");
  ok(port, "/project?name=mgr");
  assert_eq!(holder(port), "a");
  // resume
  ok(port, "/resume?project=b&tab=3");
  assert_eq!(holder(port), "b");

  // heavy is a tab's: set it, and a tab no longer heavy is never paused
  ok(port, "/tab_set?project=a&tab=1&heavy=false");
  assert_eq!(tabs(port, "a")[0], (false, false));
  assert_eq!(holder(port), "b");
  ok(port, "/tab_set?project=mgr&tab=4&heavy=true"); // newly heavy: takes the GPU
  assert_eq!(holder(port), "mgr");
  assert_eq!(tabs(port, "b"), [(true, false)]);
  ok(port, "/tab_set?project=mgr&tab=4&heavy=false"); // mgr has no heavy tab now: nobody holds it
  assert_eq!(holder(port), Value::Null);
  ok(port, "/resume?project=b&tab=3");
  ok(port, "/tab_set?project=a&tab=1&heavy=true");
  assert_eq!(holder(port), "a");
  ok(port, "/resume?project=b&tab=3");
  assert!(refused(port, "/tab_set?project=a&tab=1&heavy=maybe").contains("heavy"));
  assert!(refused(port, "/project_set?name=a&heavy=true").contains("tab_set"));
  ok(port, "/project_set?name=c&command=claude");
  assert_eq!(project(port, "c")["command"], "claude");
  ok(port, "/project_set?name=c&command=");
  assert_eq!(project(port, "c")["command"], Value::Null);
  let g = ok(port, "/gpu");
  let b = g["heavy"].as_array().unwrap().iter().find(|p| p["name"] == "b").unwrap().clone();
  assert_eq!(b["live"], 1);
  assert!(g["heavy"].as_array().unwrap().iter().all(|p| p["name"] != "mgr"));

  // tainted: every heavy page paused, loading one refused (with how to clear it)
  set_taint(&home, true);
  wait_for("the taint", || ok(port, "/gpu")["tainted"] == true);
  assert_eq!(holder(port), Value::Null);
  assert_eq!(tabs(port, "b"), [(true, false)]);
  assert_eq!(tabs(port, "a")[1], (false, false)); // light tabs carry on
  let e = refused(port, "/open?project=a&url=example.com&heavy=true");
  assert!(e.contains("tainted") && e.contains("miso gpu clear") && e.contains("progress timeout"), "{e}");
  refused(port, "/navigate?project=b&tab=3&url=example.com");
  refused(port, "/reload?project=b&tab=3");
  refused(port, "/resume?project=b&tab=3");
  ok(port, "/project?name=b"); // selecting is fine; its heavy pages just stay paused
  assert!(tabs(port, "b")[0].0);
  ok(port, "/open?project=a&url=example.com"); // light tabs open as usual
  assert_eq!(ok(port, "/gpu")["reasons"][0], "GPU progress timeout reset");
  // cleared: nothing comes back by itself; a request takes the GPU again
  set_taint(&home, false);
  wait_for("the taint to clear", || ok(port, "/gpu")["tainted"] == false);
  assert_eq!(holder(port), Value::Null);
  assert!(tabs(port, "b")[0].0);
  ok(port, "/resume?project=b&tab=3");
  assert_eq!(holder(port), "b");

  // a broken check keeps the last answer
  set_taint(&home, true);
  wait_for("the taint", || ok(port, "/gpu")["tainted"] == true);
  std::fs::remove_file(home.join("gpu.json")).unwrap();
  std::thread::sleep(Duration::from_millis(400));
  assert_eq!(ok(port, "/gpu")["tainted"], true);
  set_taint(&home, false);
  wait_for("the taint to clear", || ok(port, "/gpu")["tainted"] == false);
  ok(port, "/resume?project=b&tab=3");

  // a restart in the same boot: no holds, the holder is kept
  std::thread::sleep(Duration::from_millis(200));
  drop(m);
  let m = start(&home, port, boot + 1);
  assert_eq!(holder(port), "b");
  assert_eq!(tabs(port, "a")[0], (true, false));
  assert_eq!(tabs(port, "b"), [(false, false)]);
  drop(m);

  // the first start after a boot: every heavy tab held, light ones not; nobody holds it
  let _m = start(&home, port, boot + 3600);
  assert_eq!(holder(port), Value::Null);
  let a = tabs(port, "a");
  assert_eq!((a[0].1, a[1].1, a[3].1), (true, false, true));
  assert!(tabs(port, "b").iter().all(|t| t.1));
  assert!(tabs(port, "mgr").iter().all(|t| *t == (false, false)));
  assert_eq!(std::fs::read_to_string(home.join("booted")).unwrap().trim(), (boot + 3600).to_string());
  // selecting a held tab (or a project whose selected tab is held) doesn't load it
  ok(port, "/select?project=b&tab=3");
  ok(port, "/project?name=b");
  assert_eq!(holder(port), Value::Null);
  assert_eq!(tabs(port, "b"), [(true, true)]);
  // the agent loading a page releases that tab only; Ash's resume releases one too
  ok(port, "/navigate?project=a&tab=1&url=https://example.com/again");
  assert_eq!(holder(port), "a");
  let a = tabs(port, "a");
  assert_eq!(a[0], (false, false));
  assert_eq!(a[3], (false, true));
  let last = project(port, "a")["tabs"][3]["id"].as_u64().unwrap();
  ok(port, &format!("/resume?project=a&tab={last}"));
  assert_eq!(tabs(port, "a")[3], (false, false));
  // a new heavy tab is never held
  ok(port, "/open?project=b&url=example.com&heavy=true");
  assert_eq!(tabs(port, "b"), [(false, true), (false, false)]);
  assert!(tabs(port, "a").iter().all(|t| !t.1));
}
