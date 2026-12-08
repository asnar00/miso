//! HTTP API (agents, scripts, the dashboard) and the WebSocket `/ws` (the app's
//! interface). See design/misod.md for the contract.

use crate::daemon::{Daemon, Event};
use crate::state::Frame;
use axum::{
  extract::{
    ws::{Message, WebSocket, WebSocketUpgrade},
    Query, State as AxState,
  },
  http::{HeaderMap, StatusCode, Uri},
  response::{IntoResponse, Response},
  routing::get,
  Json, Router,
};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
  collections::HashMap,
  sync::Arc,
};
use tokio::sync::broadcast::error::RecvError;

type D = Arc<Daemon>;
const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

pub fn router(d: D) -> Router {
  Router::new().route("/ws", get(ws)).fallback(get(http)).with_state(d)
}

/// Web pages can reach 127.0.0.1 too (any site open in any browser), and a WebSocket
/// here can type into a terminal. Browsers always say where a request comes from, so a
/// request with an Origin (from a web page) must carry `token=` with the contents of
/// `$MISO_HOME/token`, which only local processes can read; the app passes it to the
/// interface. Requests with no Origin (curl, scripts, agents) need no token.
fn allowed(d: &D, headers: &HeaderMap, q: &HashMap<String, String>) -> bool {
  headers.get("origin").is_none() || q.get("token").is_some_and(|t| *t == d.token)
}

fn forbidden(headers: &HeaderMap) -> Response {
  eprintln!("misod: refused a request from origin {:?} (no valid token)", headers.get("origin"));
  (StatusCode::FORBIDDEN, Json(json!({ "error": "a request from a web page needs miso's token" }))).into_response()
}

// ---------------------------------------------------------------- HTTP

async fn http(
  AxState(d): AxState<D>,
  headers: HeaderMap,
  uri: Uri,
  Query(q): Query<HashMap<String, String>>,
) -> Response {
  if !allowed(&d, &headers, &q) {
    return forbidden(&headers);
  }
  if uri.path() == "/remote" {
    // runs ssh: off the async workers
    let Some(host) = q.get("host").cloned() else {
      return (StatusCode::BAD_REQUEST, Json(json!({ "error": "host needed" }))).into_response();
    };
    let home = d.config.home.clone();
    let r = tokio::task::spawn_blocking(move || {
      crate::remote::list(&home, &host, std::time::Duration::from_secs(15))
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    return match r {
      Ok(v) => Json(v).into_response(),
      Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    };
  }
  match api(&d, uri.path(), &q) {
    Ok(v) => Json(v).into_response(),
    Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
  }
}

fn api(d: &D, path: &str, q: &HashMap<String, String>) -> Result<Value, String> {
  let project = || -> Result<String, String> {
    q.get("project").cloned().or_else(|| d.state().active).ok_or("no project".into())
  };
  let tab_id = |p: &str| -> Result<u64, String> {
    match q.get("tab") {
      Some(t) => t.parse().map_err(|_| format!("bad tab {t:?}")),
      None => d.state().project(p)?.active_tab.ok_or(format!("no tab selected in {p}")),
    }
  };
  let need = |k: &str| q.get(k).map(String::as_str).ok_or(format!("{k} needed"));
  let flag = |k: &str| -> Result<Option<bool>, String> {
    match q.get(k).map(String::as_str) {
      None => Ok(None),
      Some("true" | "1" | "yes") => Ok(Some(true)),
      Some("false" | "0" | "no") => Ok(Some(false)),
      Some(v) => Err(format!("{k} must be true or false, not {v:?}")),
    }
  };
  let ok = json!({ "ok": true });
  match path {
    "/" | "/state" => Ok(serde_json::to_value(d.state()).unwrap()),
    "/health" => {
      let st = d.state();
      let g = st.gpu.unwrap_or_default();
      Ok(json!({
        "ok": true, "pid": std::process::id(), "version": env!("CARGO_PKG_VERSION"),
        "gpu": { "holder": g.holder, "tainted": g.tainted },
      }))
    }
    "/gpu" => Ok(crate::gpu::summary(&d.state())),
    "/tabs" => {
      let p = project()?;
      let st = d.state();
      let pr = st.project(&p)?;
      Ok(json!({ "project": pr.name, "active_tab": pr.active_tab, "tabs": pr.tabs }))
    }
    "/open" => Ok(serde_json::to_value(d.tab_open(&project()?, need("url")?, flag("heavy")?.unwrap_or(false))?).unwrap()),
    "/tab_set" => {
      let p = project()?;
      d.tab_set(tab_id(&p)?, flag("heavy")?.ok_or("heavy=true|false needed")?)?;
      Ok(ok)
    }
    "/navigate" => {
      let p = project()?;
      d.tab_action(tab_id(&p)?, "navigate", Some(need("url")?))?;
      Ok(ok)
    }
    "/select" => {
      let p = project()?;
      d.tab_select(&p, tab_id(&p)?)?;
      Ok(ok)
    }
    "/close" => {
      let p = project()?;
      d.tab_close(&p, tab_id(&p)?)?;
      Ok(ok)
    }
    "/reload" => {
      let p = project()?;
      d.tab_action(tab_id(&p)?, "reload", None)?;
      Ok(ok)
    }
    "/resume" => {
      let p = project()?;
      d.tab_resume(tab_id(&p)?)?;
      Ok(ok)
    }
    "/project_set" => {
      if q.contains_key("heavy") {
        return Err("heavy is a tab's now: /tab_set?id=N&heavy=true|false, or /open?heavy=true".into());
      }
      if !["command", "host"].iter().any(|k| q.contains_key(*k)) {
        return Err("nothing to set (command=, host=)".into());
      }
      let o = |k: &str| q.get(k).map(String::as_str);
      // name: the given project, else the selected one
      d.project_set(&q.get("name").cloned().map_or_else(project, Ok)?, o("command"), o("host"))?;
      Ok(ok)
    }
    "/project" => {
      d.project_select(need("name")?)?;
      Ok(ok)
    }
    "/status" => {
      d.set_status(&project()?, need("status")?)?;
      Ok(ok)
    }
    _ => Err(format!("unknown endpoint {path}")),
  }
}

// ---------------------------------------------------------------- WebSocket

async fn ws(
  AxState(d): AxState<D>,
  headers: HeaderMap,
  Query(q): Query<HashMap<String, String>>,
  up: WebSocketUpgrade,
) -> Response {
  if !allowed(&d, &headers, &q) {
    return forbidden(&headers);
  }
  up.max_message_size(16 << 20).on_upgrade(move |socket| connection(d, socket))
}

fn state_msg(d: &D) -> Message {
  Message::Text(json!({ "t": "state", "state": d.state() }).to_string().into())
}

/// One interface. It hears every state change and every `cmd`; terminal output only
/// for the projects it has opened with `pty_open`, from where its replay ended.
async fn connection(d: D, socket: WebSocket) {
  let (mut tx, mut rx) = socket.split();
  let mut events = d.events.subscribe();
  // project -> output offset the interface has seen up to
  let mut attached: HashMap<Arc<str>, u64> = HashMap::new();
  if tx.send(state_msg(&d)).await.is_err() {
    return;
  }
  loop {
    tokio::select! {
      ev = events.recv() => {
        let msg = match ev {
          Ok(Event::State) => state_msg(&d),
          Ok(Event::Pty { project, end, data }) => {
            let Some(seen) = attached.get_mut(&project) else { continue };
            if end <= *seen { continue }
            // part of this chunk may already be in the replay
            let skip = (data.len() as u64).saturating_sub(end - *seen) as usize;
            *seen = end;
            let data = B64.encode(&data[skip..]);
            Message::Text(json!({ "t": "pty", "project": &*project, "data": data }).to_string().into())
          }
          Ok(Event::PtyExit { project }) => {
            if attached.remove(&project).is_none() { continue }
            Message::Text(json!({ "t": "pty_exit", "project": &*project }).to_string().into())
          }
          Ok(Event::Cmd { op, tab, url }) => {
            Message::Text(json!({ "t": "cmd", "op": op, "tab": tab, "url": url }).to_string().into())
          }
          // Too far behind to catch up exactly: drop the connection; the interface
          // reconnects and replays.
          Err(RecvError::Lagged(n)) => {
            eprintln!("misod: a connection fell {n} events behind; closing it");
            break;
          }
          Err(RecvError::Closed) => break,
        };
        if tx.send(msg).await.is_err() { break }
      }
      msg = rx.next() => {
        let text = match msg {
          Some(Ok(Message::Text(t))) => t,
          Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
          Some(Ok(_)) => continue,
        };
        let reply = match serde_json::from_str::<Value>(&text) {
          Ok(m) => handle(&d, &m, &mut attached).unwrap_or_else(|e| {
            Some(json!({ "t": "error", "op": m.get("t"), "message": e }))
          }),
          Err(e) => Some(json!({ "t": "error", "message": format!("bad message: {e}") })),
        };
        if let Some(r) = reply {
          if tx.send(Message::Text(r.to_string().into())).await.is_err() { break }
        }
      }
    }
  }
}

fn handle(d: &D, m: &Value, attached: &mut HashMap<Arc<str>, u64>) -> Result<Option<Value>, String> {
  let s = |k: &str| m.get(k).and_then(Value::as_str).ok_or(format!("{k} needed"));
  let opt = |k: &str| m.get(k).and_then(Value::as_str);
  let n = |k: &str| m.get(k).and_then(Value::as_u64).ok_or(format!("{k} needed"));
  let size = |k: &str| n(k).map(|v| v.min(u16::MAX as u64) as u16);
  match s("t")? {
    "pty_open" => {
      let project = s("project")?;
      let (buf, end) = d.pty_open(project, size("cols")?, size("rows")?)?;
      attached.insert(project.into(), end);
      Ok(Some(json!({ "t": "pty_replay", "project": project, "data": B64.encode(buf) })))
    }
    "pty_write" => d.pty_write(s("project")?, s("data")?.as_bytes()).map(|_| None),
    "pty_resize" => {
      d.pty_resize(s("project")?, size("cols")?, size("rows")?);
      Ok(None)
    }
    "project_add" => {
      let select = m.get("select").and_then(Value::as_bool).unwrap_or(false);
      d.project_add(s("name")?, opt("path"), opt("host"), opt("command"), select).map(|_| None)
    },
    "project_set" => {
      if m.get("heavy").is_some() {
        return Err("heavy is a tab's now: tab_set".into());
      }
      if !["command", "host"].iter().any(|k| m.get(*k).is_some()) {
        return Err("nothing to set (command, host)".into());
      }
      // command and host: a string, or null/"" to clear (no command: just the shell)
      let text = |k: &str| -> Result<Option<&str>, String> {
        match m.get(k) {
          None => Ok(None),
          Some(Value::Null) => Ok(Some("")),
          Some(v) => v.as_str().map(Some).ok_or(format!("{k} must be a string or null")),
        }
      };
      d.project_set(s("name")?, text("command")?, text("host")?).map(|_| None)
    }
    "project_select" => d.project_select(s("name")?).map(|_| None),
    "project_close" => d.project_close(s("name")?).map(|_| None),
    "tab_resume" => d.tab_resume(n("id")?).map(|_| None),
    "project_move" => d.project_move(s("name")?, n("to")? as usize).map(|_| None),
    "tab_new" => d.tab_open(s("project")?, s("url")?, m.get("heavy").and_then(Value::as_bool).unwrap_or(false)).map(|_| None),
    "tab_set" => d.tab_set(n("id")?, m.get("heavy").and_then(Value::as_bool).ok_or("heavy (bool) needed")?).map(|_| None),
    "tab_select" => d.tab_select(s("project")?, n("id")?).map(|_| None),
    "tab_close" => d.tab_close(s("project")?, n("id")?).map(|_| None),
    "tab_move" => d.tab_move(s("project")?, n("id")?, n("to")? as usize).map(|_| None),
    "tab_action" => d.tab_action(n("id")?, s("op")?, opt("url")).map(|_| None),
    "tab_update" => {
      let o = |k: &str| opt(k).map(String::from);
      d.tab_update(n("id")?, o("url"), o("title"), m.get("loading").and_then(Value::as_bool)).map(|_| None)
    }
    "set_split" => d.set_split(m.get("split").and_then(Value::as_f64).ok_or("split needed")?).map(|_| None),
    "set_ui" => d.set_ui(m.get("ui").and_then(Value::as_object).ok_or("ui needed")?).map(|_| None),
    "set_window" => {
      let f: Frame = serde_json::from_value(m.get("window").cloned().ok_or("window needed")?)
        .map_err(|e| format!("bad window: {e}"))?;
      d.set_window(f).map(|_| None)
    }
    t => Err(format!("unknown message type {t:?}")),
  }
}
