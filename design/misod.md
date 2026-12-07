# misod: the session daemon, and the contract between it, the app and agents

Status: the contract every piece of miso is built against. Change it only deliberately,
and update this file in the same commit.

## Shape

- **misod** (a separate binary in this workspace, crate `misod/`): owns everything that must
  outlive the window. Projects and tabs (the state), each project's pseudo-terminal
  (portable-pty) and its scrollback, the agent statuses, and later the GPU rules. Serves
  the HTTP API for agents and a WebSocket for the app's interface. No Tauri, no CEF.
  Rust, tokio + axum. Started at login by launchd (`org.mgr.misod`) on macOS; the app
  also starts it, detached, if it isn't answering (so it works on Linux/Windows too).
- **miso app** (`src-tauri/`): the window. Draws the interface (`ui/`) and owns the
  Chromium webviews, one per browser tab. Holds no state of its own: it renders misod's
  state and reports page events back. Quitting, crashing or rebuilding it never stops
  an agent; on restart it reattaches and replays scrollback.
- **agents**: read `$MISO_HOME/state.json`, call the HTTP API (`$MISO_API`).

Source of truth is misod. The app reconciles: for each tab in state there is a webview;
webviews with no tab are closed; the selected project's selected tab is shown.

## Configuration (environment)

| Variable | Default | Meaning |
| --- | --- | --- |
| `MISO_HOME` | `~/.miso` | state.json, `misod.log`, `misod.pid`, `token`; when set explicitly, also the app's Chromium profile (`cef/`) |
| `MISO_PORT` | `8720` | misod listens on 127.0.0.1:`MISO_PORT` (HTTP API and `/ws`) |

Tests and parallel development use their own `MISO_HOME` and `MISO_PORT` (never the
defaults, which belong to the copy Ash is using). The app passes both on to the misod it
starts, and gives the interface the port (and token) through a Tauri command `config()`.
A copy run with its own `MISO_HOME` also gets its own Chromium profile in `$MISO_HOME/cef`:
sharing the default one would hand the launch to the running copy (Chromium's process
singleton).

The misod the app starts is detached: its own session, and forked twice so it is not
the app's child (`cargo tauri dev` kills the app's whole process tree by parent pid
when it rebuilds). Its stderr goes to `$MISO_HOME/misod.log`. The app finds the binary
next to its own executable (in a bundle, `miso.app/Contents/MacOS/misod`), then in the
workspace's `target/{debug,release}`, then on PATH. `cargo tauri dev` / `cargo tauri build`
build it first (`beforeDevCommand` / `beforeBuildCommand`); `src-tauri/build.rs` copies it
to `src-tauri/binaries/misod-<target triple>`, which `bundle.externalBin` ships in the app.

Every terminal misod starts gets `MISO_PROJECT=<name>`, `MISO_STATE=$MISO_HOME/state.json`,
`MISO_API=http://127.0.0.1:$MISO_PORT`, `TERM=xterm-256color`, `COLORTERM=truecolor`.

## State (`$MISO_HOME/state.json`, rewritten atomically on every change)

```json
{
  "api": "http://127.0.0.1:8720",
  "active": "mgr",
  "split": 0.45,
  "window": { "x": 100, "y": 50, "w": 1400, "h": 900 },
  "ui": { "font_size": 13 },
  "next_id": 7,
  "projects": [
    {
      "name": "mgr",
      "path": "/Users/ash/projects/mgr",
      "host": null,
      "command": "claude",
      "heavy": false,
      "status": "idle",
      "tabs": [ { "id": 3, "url": "http://localhost:8700/", "title": "mgr", "loading": false } ],
      "active_tab": 3
    }
  ]
}
```

- `host`: null for local; an ssh destination for a remote project (step 7).
- `command`: typed into a new terminal once it starts (null: just the shell).
- `heavy`: GPU-heavy (step 5). `status`: `working` | `waiting` | `idle` | `unknown` (step 4).
- `ui`: the interface's settings, set with `set_ui`. `font_size`: the terminals' text
  size (default 13; ⌘+/⌘-/⌘0). misod stores the object without looking inside it.
- Unknown fields are preserved (`#[serde(flatten)] extra`), so a newer piece can add
  fields without an older one dropping them.

## HTTP API (agents, scripts, the dashboard)

All GET, JSON replies, errors as `{"error": "..."}` with status 400. `project` defaults
to the selected project; `tab` defaults to that project's selected tab.

| Endpoint | Does |
| --- | --- |
| `/state` | the whole state |
| `/tabs?project=P` | `{project, active_tab, tabs}` |
| `/open?project=P&url=U` | new tab, selected; returns the tab |
| `/navigate?project=P&tab=ID&url=U` | load U in the tab (also recorded in the tab's `url`, so a window started later opens it there) |
| `/select?project=P&tab=ID` | select a tab |
| `/close?project=P&tab=ID` | close a tab |
| `/reload?project=P&tab=ID` | reload |
| `/project?name=P` | select a project |
| `/status?project=P&status=S` | set an agent status (step 4's hook calls this) |
| `/health` | `{"ok": true, "pid": N, "version": "..."}` |

## Requests from web pages (`token`)

Any web page, in any browser on the machine, can reach 127.0.0.1, and `/ws` can type
into a terminal. Browsers always send `Origin` with a page's requests, so a request
with an `Origin` header (HTTP or `/ws`) must carry `?token=T`, where T is the contents
of `$MISO_HOME/token` (made by misod on first start, mode 0600, kept across restarts);
otherwise it gets 403. Requests with no `Origin` (curl, scripts, agents) need no token.
The app's interface gets the token from `config()` (its origin isn't fixed: in
development it's a local server such as `http://127.0.0.1:1431`).

## WebSocket `/ws?token=T` (the app's interface)

JSON text frames, each with a `t` field. On connect misod sends `state`. A connection
gets `pty` and `pty_exit` only for projects it has opened with `pty_open`, starting
exactly where its `pty_replay` ended (nothing lost or repeated); it opens them again
after reconnecting. A connection that falls too far behind is closed (reconnect and
replay).

misod → interface:

| `t` | Fields | Meaning |
| --- | --- | --- |
| `state` | `state` | the whole state, after every change |
| `pty` | `project`, `data` (base64) | terminal output |
| `pty_replay` | `project`, `data` (base64) | reply to `pty_open`: the scrollback so far |
| `pty_exit` | `project` | the terminal's process ended |
| `cmd` | `op` (`navigate`/`back`/`forward`/`reload`/`devtools`), `tab`, `url`? | a webview action for the app to carry out |

interface → misod:

| `t` | Fields |
| --- | --- |
| `pty_open` | `project`, `cols`, `rows` (start the terminal if it isn't running; reply `pty_replay`) |
| `pty_write` | `project`, `data` (text) |
| `pty_resize` | `project`, `cols`, `rows` |
| `project_add` | `name`, `path`?, `host`?, `command`? |
| `project_select` / `project_close` | `name` |
| `project_move` | `name`, `to` |
| `tab_new` | `project`, `url` |
| `tab_select` / `tab_close` | `project`, `id` |
| `tab_action` | `id`, `op`, `url`? (misod turns it into a `cmd` broadcast) |
| `tab_update` | `id`, `url`?, `title`?, `loading`? (page events from the webviews) |
| `set_split` | `split` |
| `set_window` | `window` |
| `set_ui` | `ui`: an object merged into the state's `ui` (a `null` value removes that key) |

Errors come back as `{"t": "error", "op": "<the request's t>", "message": "..."}`.

## App side (Tauri commands the interface calls)

- `config()` → `{port, home, token}` (the token is read from `$MISO_HOME/token` on each
  call, so call it again before reconnecting).
- `webviews_sync(tabs: [{id, url}], visible: id | null)`: create missing webviews, close
  ones not listed, show only `visible`.
- `webview_action(id, op, url?)`: navigate/back/forward/reload/devtools.
- `set_browser_bounds(x, y, w, h)`: where the content pane is.
- `focus_view(id | null)`: give the keyboard to that tab's page, or (null) to the interface.
- Page loads and title changes are emitted to the interface as `tab-page`
  `{id, url?, title?, loading?}`; the interface forwards them to misod as `tab_update`.
  Window moves and resizes are emitted as `window-frame` and forwarded as `set_window`.
- A page asking for a new window (`target=_blank`, `window.open`) is refused, and
  `tab-new-window` `{id, url}` is emitted; the interface opens `url` as a new tab
  (`tab_new`) in the project that owns tab `id`. The new page has no `window.opener`.
- Downloads go to ~/Downloads without a dialog (`name (1).ext` if the name is taken);
  `download` `{id, name, state: started|done|failed, path?}` is emitted for the
  interface's one-line note.
- Permission requests (camera, microphone, notifications, clipboard, location, …) are
  allowed for pages on this machine (`localhost`, `*.localhost`, `127.0.0.1`, `::1`) and
  denied silently elsewhere; Chromium remembers the answer per origin. Request types
  Tauri doesn't name (storage access, FedCM, local network access, …) get Chromium's
  default, so sign-in flows keep working. (`src-tauri/src/pages.rs`.)
- Keyboard shortcuts (⌘ on macOS, Ctrl elsewhere): ⌘1–⌘9 project, ⌘⇧[ / ⌘⇧] previous/next
  project, ⌃Tab / ⌃⇧Tab next/previous content tab, ⌘W close the content tab, ⌘T new
  tab, ⌘L location, ⌘[ / ⌘] back/forward, ⌘R reload, ⌥⌘I devtools, ⌘+ / ⌘- / ⌘0
  terminal text size, ⌘F find in the terminal. On macOS they are menu-bar items
  (`src-tauri/src/menu.rs`), so they work whichever webview has the keyboard; each
  emits `shortcut` (the action's name) to the interface. Elsewhere there is no menu
  bar and the interface takes them from its own keydown events (`ui/keys.js`).

## Rules for anyone working on miso

- iTerm2 has live agents: never restart iTerm2 or touch its sessions.
- Never use the default `MISO_HOME`/`MISO_PORT` in tests; never kill the miso Ash is running.
- Don't load GPU-heavy pages (ftr, unseen) in tests; ftr owns GPU testing.
- `~/projects/mgr` is a public repo: no addresses, usernames or other private details.
