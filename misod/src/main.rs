//! misod: miso's session daemon. Owns what must outlive the window: the projects and
//! their tabs (the state, `$MISO_HOME/state.json`), each project's terminal and its
//! scrollback. Serves the HTTP API for agents and the WebSocket `/ws` for the app's
//! interface on 127.0.0.1:$MISO_PORT. The contract is design/misod.md.
//!
//! Environment: MISO_HOME (default ~/.miso), MISO_PORT (default 8720). Logs go to
//! stderr; whoever starts misod decides where that goes (the app sends it to
//! $MISO_HOME/misod.log).

mod daemon;
mod gpu;
mod prompt;
mod remote;
mod server;
mod signals;
mod state;

use daemon::{Config, Daemon};

fn main() {
  // `misod connect <host> <cmd>`: a remote project's terminal (see remote.rs)
  let args: Vec<String> = std::env::args().skip(1).collect();
  if args.first().map(String::as_str) == Some("connect") {
    std::process::exit(remote::connect_main(&args[1..]));
  }
  serve();
}

#[tokio::main]
async fn serve() {
  let config = Config::from_env();
  let addr = format!("127.0.0.1:{}", config.port);
  let listener = match tokio::net::TcpListener::bind(&addr).await {
    Ok(l) => l,
    Err(e) => {
      eprintln!("misod: can't listen on {addr}: {e}");
      std::process::exit(1);
    }
  };
  if let Err(e) = std::fs::create_dir_all(&config.home) {
    eprintln!("misod: can't create {}: {e}", config.home.display());
    std::process::exit(1);
  }
  let pid_file = config.home.join("misod.pid");
  let _ = std::fs::write(&pid_file, format!("{}\n", std::process::id()));
  eprintln!(
    "misod {}: pid {}, home {}, listening on {addr}",
    env!("CARGO_PKG_VERSION"),
    std::process::id(),
    config.home.display()
  );

  let d = Daemon::new(config);
  d.update_agent();
  tokio::spawn(d.clone().saver());
  tokio::spawn(gpu::poll(d.clone()));
  let app = server::router(d.clone());
  // Stop on SIGTERM/ctrl-c without waiting for WebSocket connections to end.
  tokio::spawn(async move {
    stop_signal().await;
    d.save();
    d.shutdown();
    // only remove the pid file if it's still ours
    if std::fs::read_to_string(&pid_file).is_ok_and(|s| s.trim() == std::process::id().to_string()) {
      let _ = std::fs::remove_file(&pid_file);
    }
    eprintln!("misod: stopped");
    std::process::exit(0);
  });
  if let Err(e) = axum::serve(listener, app).await {
    eprintln!("misod: server error: {e}");
    std::process::exit(1);
  }
}

async fn stop_signal() {
  #[cfg(unix)]
  {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
      _ = tokio::signal::ctrl_c() => {}
      _ = term.recv() => {}
    }
  }
  #[cfg(not(unix))]
  {
    let _ = tokio::signal::ctrl_c().await;
  }
  eprintln!("misod: stopping");
}
