# miso

A native, cross-platform app (Rust, Tauri 3 with its Chromium runtime, CEF) that replaces
the iTerm2-hosted miso in `~/projects/mgr/miso/`. One window: projects in tabs along the
top; for the selected project, its agent's terminal on the left and Chromium browser tabs
on the right, with a draggable split. Design notes: the "Miso as a native app" doc.

**Read `miso.md` first**: the handover (what's deployed, what's pending, Ash's design
decisions) and the rule that matters most: never restart misod without asking Ash, since
it ends every miso terminal, yours included.

Why Chromium: on 2026-12-06 ftr's heaviest WebGPU scene hung the GPU through WebKit in
2–27 s (5 of 5 runs) but ran clean for 305 s in Chrome (ftr/design/reboot-hunt.md, part 4).

## Layout

Two processes, so agents' terminals survive the window quitting, crashing or being rebuilt.
The contract between them (state format, HTTP API, WebSocket protocol, app commands,
environment) is `design/misod.md`: change it only deliberately, in the same commit.

A cargo workspace (`Cargo.toml` at the root, `target/` at the root):

- `misod/`: the session daemon. No Tauri, no CEF; tokio + axum, portable-pty.
  `src/state.rs` (state.json, atomic writes, unknown fields kept), `src/daemon.rs`
  (projects, tabs, terminals and their 512 KB scrollback, the event broadcast),
  `src/server.rs` (HTTP API and `/ws`), `src/remote.rs` (remote projects: the connect
  command and `misod connect`'s reconnect loop, `show` escapes in terminal output, host
  listing), `src/main.rs`. `tests/daemon.rs` and `tests/remote.rs` run the binary on a
  scratch home and free port (`cargo test -p misod`; remote tests fake ssh).
- `src-tauri/`: the window, a thin client. `src/lib.rs` starts misod (detached) if it
  isn't answering, owns one Chromium webview per browser tab over the interface's
  `#browser` area, and reports page events and the window frame to the interface.
  `src/main.rs`: entry point; `#[cef_entry_point]` routes CEF's helper processes.
- `misod/src/prompt.rs`: one-shot restart prompts (`$MISO_HOME/prompts/<project>`).
- `hooks/`: `miso-status`, the Claude Code hook that reports an agent's status to misod,
  and `install` (adds it to `~/.claude/settings.json`; test with a copy:
  `hooks/install /tmp/copy.json`).
- `ui/`: the interface, plain HTML/JS (no build step); talks to misod over the
  WebSocket and reconnects if misod restarts. `main.js` (state, layout, tabs),
  `termx.js` (terminal links, find, copy/paste, text size, focus), `keys.js` (shortcuts),
  `pages.js` (new windows as tabs, download note). xterm.js 6 and its fit, search and
  web-links addons vendored in `ui/vendor/`.
- `src-tauri/src/chat.rs`: the chat view (⇧⌘M), the agent's conversation shown with
  huddle's page over the terminal, served locally from its Claude Code transcript.
- `src-tauri/src/menu.rs`: the macOS menu bar (shortcuts, Edit menu for ⌘C/⌘V);
  `src-tauri/src/pages.rs`: new windows, downloads and permissions for content pages.

## Agent-facing

- `$MISO_HOME/state.json` (default `~/.miso`): projects, each with `tabs` (`id`, `url`,
  `title`, `loading`, `paused`, `held`, `heavy`), `active_tab`, `status`, plus `active`,
  `split`, `window`, `gpu` (`holder`, `tainted`, ...), `ui`.
- HTTP API on 127.0.0.1:$MISO_PORT (default 8720): `/state`, `/tabs`, `/open`, `/navigate`,
  `/select`, `/close`, `/reload`, `/project`, `/project_set`, `/status`, `/resume`, `/gpu`,
  `/remote`, `/health` (see design/misod.md).
- GPU rules (`misod/src/gpu.rs`, ported from mgr's miso): a tab is GPU-heavy only when
  marked (`/open?heavy=true`, `/tab_set`, or Ash right-clicking it); one project's heavy
  tabs are live and other projects' heavy tabs are `paused`; a GPU taint
  (`miso gpu --json`) pauses all heavy tabs and refuses heavy loads; the first misod
  start after boot `held`s every heavy tab until it's loaded or resumed.
- Each terminal's environment has `MISO_PROJECT`, `MISO_STATE` and `MISO_API`, e.g.
  `curl "$MISO_API/open?project=$MISO_PROJECT&url=http://localhost:3000"`.

## Building and testing

Needs Rust, CMake and Ninja (`brew install cmake ninja`), and the Tauri 3 CLI
(`cargo install tauri-cli --version 3.0.0-alpha.6 --locked`).

**CEF**: on Ash's Mac, miso builds against its own CEF: the stock CEF 154.0.34 rebuilt with
H.264/AAC and `patches/cef-no-keychain.patch` (Chromium never touches the macOS keychain, so
no prompt after each rebuild and no lost logins). `scripts/build-cef` makes it (Xcode,
~40 GB, a few hours; run it detached) and installs it in tauri-runtime-cef's cache,
`~/Library/Caches/tauri-cef/154.0.34/cef_macos_aarch64` (marked by a `.miso` file; the stock
download is kept beside it as `cef_macos_aarch64.stock`), which both cargo and the bundler
read. Elsewhere the first build downloads the stock CEF (~1 GB) there: it works, but has no
proprietary codecs and brings a keychain prompt after every rebuild. Check a bundle with
`ls -l target/release/bundle/macos/miso.app/Contents/Frameworks/Chromium\ Embedded\ Framework.framework/Chromium\ Embedded\ Framework`
(miso's: 234080160 bytes; stock: 232372048).

- `cargo build -p misod` / `cargo test -p misod`: the daemon alone, no CEF needed.
- `cargo tauri dev` (from `src-tauri/`): builds misod, then builds, bundles and runs the
  app. On macOS CEF only runs from inside an .app bundle, so plain `cargo run` won't work.
  Rebuilding the app leaves misod and its terminals running. A changed misod only takes
  effect when misod restarts (`kill $(cat $MISO_HOME/misod.pid)`; the terminals end).
- Builds are signed with the local identity "miso local" (`bundle.macOS.signingIdentity`),
  so macOS's designated requirement (camera, microphone and other permissions) holds
  across rebuilds. `scripts/make-signing-cert` makes it (once per Mac). Signing can't stop
  keychain prompts (a self-signed app has no team ID, so a keychain item's partition list
  names each build); miso's CEF doesn't use the keychain at all (above).
- `cargo tauri build`: release bundle, `target/release/bundle/macos/miso.app`, with misod
  in `Contents/MacOS/` (built by `beforeBuildCommand`, copied by `src-tauri/build.rs` to
  `src-tauri/binaries/` for `bundle.externalBin`). The app looks for misod next to its
  executable first, then in `target/`, then on PATH.
- Tests and parallel copies: always set your own `MISO_HOME` and `MISO_PORT`, never the
  defaults (they belong to the copy Ash is running). With its own `MISO_HOME` the app
  also uses its own Chromium profile.

Tauri 3 and its CEF runtime are alpha: pin versions, expect API changes.
