# miso

A native, cross-platform app (Rust, Tauri 3 with its Chromium runtime, CEF) that replaces
the iTerm2-hosted miso in `~/projects/mgr/miso/`. One window: projects in tabs along the
top; for the selected project, its agent's terminal on the left and Chromium browser tabs
on the right, with a draggable split. Design notes: the "Miso as a native app" doc.

Why Chromium: on 2026-12-06 ftr's heaviest WebGPU scene hung the GPU through WebKit in
2–27 s (5 of 5 runs) but ran clean for 305 s in Chrome (ftr/design/reboot-hunt.md, part 4).

## Layout

- `src-tauri/src/lib.rs`: everything on the Rust side. The window has one webview for the
  interface (`ui`, the whole window) and one child webview per browser tab, positioned
  over the interface's `#browser` area (the interface reports its rect). Terminals are
  pseudo-terminals (portable-pty) running the user's shell in the project's folder.
- `src-tauri/src/main.rs`: entry point; `#[cef_entry_point]` routes CEF's helper processes.
- `ui/`: the interface, plain HTML/JS (no build step); xterm.js vendored in `ui/vendor/`.

## Agent-facing

- `~/.miso/state.json`: projects, each with `tabs` (`id`, `url`, `title`, `loading`) and
  `active_tab`, plus `active` (selected project), `split`, `window`. Rewritten on every change.
- HTTP API on 127.0.0.1:8720: `/state`, `/tabs?project=P`, `/open?project=P&url=U`,
  `/navigate?project=P&tab=ID&url=U` (tab defaults to the selected one), `/select`, `/close`,
  `/project?name=P`. `project` defaults to the selected project.
- Each terminal's environment has `MISO_PROJECT`, `MISO_STATE` and `MISO_API`, e.g.
  `curl "$MISO_API/open?project=$MISO_PROJECT&url=http://localhost:3000"`.

## Building

Needs Rust, CMake and Ninja (`brew install cmake ninja`), and the Tauri 3 CLI
(`cargo install tauri-cli --version 3.0.0-alpha.6 --locked`). The first build downloads
the CEF distribution (~1 GB) into `~/Library/Caches/tauri-cef`.

- `cargo tauri dev` (from `src-tauri/`): build, bundle and run. On macOS CEF only runs
  from inside an .app bundle, so plain `cargo run` won't work there.
- `cargo tauri build`: release bundle in `src-tauri/target/release/bundle/`.

Tauri 3 and its CEF runtime are alpha: pin versions, expect API changes.
