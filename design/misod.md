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
| `MISO_HOME` | `~/.miso` | state.json, logs, misod's pid file |
| `MISO_PORT` | `8720` | misod listens on 127.0.0.1:`MISO_PORT` (HTTP API and `/ws`) |

Tests and parallel development use their own `MISO_HOME` and `MISO_PORT` (never the
defaults, which belong to the copy Ash is using). The app passes both on to the misod it
starts, and gives the interface the port through a Tauri command `config()`.

Every terminal misod starts gets `MISO_PROJECT=<name>`, `MISO_STATE=$MISO_HOME/state.json`,
`MISO_API=http://127.0.0.1:$MISO_PORT`, `TERM=xterm-256color`, `COLORTERM=truecolor`.

## State (`$MISO_HOME/state.json`, rewritten atomically on every change)

```json
{
  "api": "http://127.0.0.1:8720",
  "active": "mgr",
  "split": 0.45,
  "window": { "x": 100, "y": 50, "w": 1400, "h": 900 },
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
| `/navigate?project=P&tab=ID&url=U` | load U in the tab |
| `/select?project=P&tab=ID` | select a tab |
| `/close?project=P&tab=ID` | close a tab |
| `/reload?project=P&tab=ID` | reload |
| `/project?name=P` | select a project |
| `/status?project=P&status=S` | set an agent status (step 4's hook calls this) |
| `/health` | `{"ok": true, "pid": N, "version": "..."}` |

## WebSocket `/ws` (the app's interface)

JSON text frames, each with a `t` field. On connect misod sends `state`.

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

Errors come back as `{"t": "error", "message": "..."}`.

## App side (Tauri commands the interface calls)

- `config()` → `{port, home}`.
- `webviews_sync(tabs: [{id, url}], visible: id | null)`: create missing webviews, close
  ones not listed, show only `visible`.
- `webview_action(id, op, url?)`: navigate/back/forward/reload/devtools.
- `set_browser_bounds(x, y, w, h)`: where the content pane is.
- Page loads and title changes are emitted to the interface as `tab-page`
  `{id, url?, title?, loading?}`; the interface forwards them to misod as `tab_update`.
  Window moves and resizes are emitted as `window-frame` and forwarded as `set_window`.

## Rules for anyone working on miso

- iTerm2 has live agents: never restart iTerm2 or touch its sessions.
- Never use the default `MISO_HOME`/`MISO_PORT` in tests; never kill the miso Ash is running.
- Don't load GPU-heavy pages (ftr, unseen) in tests; ftr owns GPU testing.
- `~/projects/mgr` is a public repo: no addresses, usernames or other private details.
