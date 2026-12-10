# misod: the session daemon, and the contract between it, the app and agents

Status: the contract every piece of miso is built against. Change it only deliberately,
and update this file in the same commit.

## Shape

- **misod** (a separate binary in this workspace, crate `misod/`): owns everything that must
  outlive the window. Projects and tabs (the state), each project's pseudo-terminal
  (portable-pty) and its scrollback, the agent statuses, and the GPU rules. Serves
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
| `MISO_GPU_CMD` | `~/projects/mgr/miso/miso` if it exists | the taint check, run as `<cmd> gpu --json`; empty: no taint check |
| `MISO_GPU_POLL` | `10` | seconds between taint checks |
| `MISO_BOOT_TIME` | the system's (`kern.boottime`, `/proc/stat` btime) | boot time in epoch seconds, for boot holds; empty: no boot holds |
| `MISO_UPDATE` | `claude install` | run once (`$SHELL -l -c`) when misod starts, before any local agent; empty: none |
| `SHELL` | the user's | the shell misod starts in each terminal |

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
`MISO_API=http://127.0.0.1:$MISO_PORT`, `TERM=xterm-256color`, `COLORTERM=truecolor`,
and, when it starts with a restart prompt, `MISO_PROMPT` (below).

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
      "command": "claude --dangerously-skip-permissions",
      "status": "idle",
      "tabs": [ { "id": 3, "url": "http://localhost:8700/", "title": "mgr", "loading": false,
                  "paused": false, "held": false, "heavy": false } ],
      "active_tab": 3
    }
  ],
  "gpu": { "holder": "ftr", "tainted": false, "reasons": [], "recoveries": 0, "resets": 0,
           "since": null, "checked": true }
}
```

- `host`: null for local; for a remote project, a host name (see "Remote projects").
  Adding a project by bare name with no `~/projects/<name>` here uses the mini's project of
  that name if it has one, as the iTerm2 miso does (`MISO_FALLBACK_HOST`, default `mini`;
  empty turns it off).
- `command`: typed into a new local terminal once it starts (null: just the shell; a
  remote project's runs on the host). A new project gets
  `claude --dangerously-skip-permissions` unless `project_add` gives one (`""`: none). Changing it (`project_set`) takes effect the next time the
  terminal starts. A plain `claude …` command continues the project's last
  conversation when there is one (`claude --continue … || claude …`).
- Tab `heavy`: GPU-heavy (see GPU rules); false unless whoever opens the tab says so
  (`/open?heavy=true`, `tab_new` `heavy`) or it's set later (`/tab_set`, `tab_set`; Ash
  right-clicks a tab). Projects have no `heavy` of their own (an old one is ignored).
- `browser`: true (and present) only on the general-purpose browser tab set: a project
  with tabs and no terminal, for miscellaneous browsing. misod keeps exactly one: it adds
  it at start if there's none (named `web`, else `browser` or `internet` if taken; path
  the home folder, no command), keeps it last (`project_add` inserts before it), and
  refuses `pty_open` and `project_close` for it. Otherwise it's a project like any
  other: `/open?project=web&url=…`, the GPU rules, `project_set`.
- `status`: `working` | `waiting` | `idle` | `unknown`, reported by the agent's Claude Code
  hook (`hooks/miso-status`, below). `unknown` when misod starts (no terminal survives
  it) and when the project's terminal ends.
- Tab `paused`, `held` and `gpu`: see GPU rules.
- `ui`: the interface's settings, set with `set_ui`. `font_size`: the terminals' text
  size (default 13; ⌥⌘+/⌥⌘-/⌥⌘0). misod stores the object without looking inside it.
- Unknown fields are preserved (`#[serde(flatten)] extra`), so a newer piece can add
  fields without an older one dropping them.

## HTTP API (agents, scripts, the dashboard)

All GET, JSON replies, errors as `{"error": "..."}` with status 400. `project` defaults
to the selected project; `tab` defaults to that project's selected tab.

| Endpoint | Does |
| --- | --- |
| `/state` | the whole state |
| `/tabs?project=P` | `{project, active_tab, tabs}` |
| `/open?project=P&url=U&heavy=true` | new tab, selected; returns the tab. `heavy` (default false) marks it GPU-heavy: use it for WebGPU/WebGL-heavy pages |
| `/tab_set?project=P&tab=ID&heavy=true\|false` | mark a tab GPU-heavy or not (newly heavy, its project takes the GPU) |
| `/navigate?project=P&tab=ID&url=U` | load U in the tab (also recorded in the tab's `url`, so a window started later opens it there) |
| `/select?project=P&tab=ID` | select a tab |
| `/close?project=P&tab=ID` | close a tab |
| `/reload?project=P&tab=ID` | reload |
| `/project?name=P` | select a project |
| `/status?project=P&status=S` | set an agent status (step 4's hook calls this) |
| `/project_set?name=P&command=C&host=H` | change a project's settings; each field optional but at least one needed (`heavy=` is refused: it's a tab's now), an empty `command`/`host` clears it (applies to the next terminal); `name` defaults like `project` |
| `/resume?project=P&tab=ID` | load a paused or held tab again (its project takes the GPU) |
| `/gpu` | `{holder, tainted, reasons, recoveries, resets, since, checked, heavy: [{name, live, paused, held}]}` (projects with heavy tabs; counts of their heavy tabs) |
| `/remote?host=H` | the projects on a remote host: `{host, projects, chats}` (`chats`: those with a live dtach session); runs ssh, so it can take seconds (gives up after 15) |
| `/health` | `{"ok": true, "pid": N, "version": "...", "gpu": {"holder", "tainted"}}` |

## GPU rules

Ported from the iTerm2 miso (`~/projects/mgr/CLAUDE.md`): WebGPU pages have hung the
GPU and crashed the Mac (`ftr/design/reboot-hunt.md`). misod enforces them in state;
the app just doesn't make webviews for tabs that aren't live.

- **Heavy tabs.** A tab is GPU-heavy only when it's marked (`heavy`, above). Tabs that
  aren't heavy are never paused or held, whatever project they're in.
- **One live GPU project.** At most one project's heavy tabs are live: `gpu.holder`.
  Every other project's heavy tabs are `paused` (derived after every change: paused =
  heavy and its project isn't the holder). Latest request wins: for a heavy tab,
  `/open`, `/navigate`, `/reload` (and `tab_new`, `tab_action`
  navigate/back/forward/reload), `/resume`/`tab_resume`, selecting it (`/select`,
  `tab_select`), selecting its project while it's the selected tab (`/project`,
  `project_select`), and marking it heavy (`/tab_set`, `tab_set`) all make its project
  the holder, unless it's held. The holder's hidden heavy tabs stay live. A holder left
  with no heavy tab holds nothing.
- **Taint.** misod runs `$MISO_GPU_CMD gpu --json` every `MISO_GPU_POLL` seconds and
  copies `tainted`, `reasons`, `recoveries`, `resets`, `since` into `gpu` (`checked`:
  it answered at least once; if it stops answering the last answer stands). While
  tainted nobody holds the GPU, every heavy tab is paused, and the requests above that
  load a heavy page are refused with an error saying why and that
  `miso gpu clear` lifts it (selecting is allowed; the page stays paused). When the
  taint clears nothing reloads by itself.
- **Boot holds.** On misod's first start since the machine booted (boot time vs the
  one remembered in `$MISO_HOME/booted`, ±5 s), every heavy tab gets `held: true` and
  nobody holds the GPU. A held tab has no page until its agent loads one in it
  (`/navigate`, `/reload`) or Ash resumes it; selecting it doesn't. New tabs are never
  held. So a page that crashed the Mac can't reload itself.
- **The app**: a tab is live when neither `paused` nor `held`. Only live tabs are passed
  to `webviews_sync` (closing the webview is the pause; resuming makes a new one at the
  tab's `url`). If the selected tab isn't live the content pane shows a placeholder:
  who has the GPU (click: `tab_resume`), the hold (click: `tab_resume`), or the taint
  and `miso gpu clear` (not clickable). Refusals of `tab_new`/`tab_action`/`tab_resume`
  are shown briefly in the top bar.

## Remote projects (`misod/src/remote.rs`)

A project with `host` set runs on another machine. Added from the + popup as
`host:name` or `host:path` (`mini:unseen`, `me@box:~/src/x`); its name may only use
letters, digits, `.`, `_`, `-`; `path` defaults to `~/projects/<name>` on the host.

Its terminal runs `misod connect <host> <connect command>` instead of a local shell, and
`command` is not typed into it (the remote session starts its own agent, once). `misod
connect` runs the connect command with `sh -c`; when it ends it prints a dim
`[miso: ...]` line in the terminal and runs it again: after a backoff (1 s, doubling to
30 s, reset by a connection that lasted a minute) if it failed (a dropped ssh exits 255),
or after a key press if it ended cleanly (the remote session was closed on purpose). Any
key skips the wait; ctrl-C or ctrl-D in the wait ends the terminal (`pty_exit`). The
remote session itself (dtach/tmux on the host) keeps the agent running across drops.

The connect command for a host, first match wins:

1. `MISO_CONNECT` in misod's environment: used for every remote project (tests).
2. `$MISO_HOME/hosts.json`: `{"<host>": {"connect": "<sh command>", "list": "<sh command>"}}`.
3. host `mini`, when `~/.local/bin/mini` exists: `~/.local/bin/mini --chat <name>` (that
   script holds the address, reconnects on its own after drops, and attaches with
   `deskattach <name>` on the mini: dtach, claude started once). Zero config.
4. otherwise `host` is an ssh destination (`user@machine`, or a `~/.ssh/config` alias):
   `ssh -t` with keepalives, running on the host, in its login shell: cd to `path` (else
   `~/<name>`, else home), then `dtach -A ~/.dtach/<name>.sock -E -r winch` (else
   `tmux new-session -A -s miso-<name>`, else, with a warning, a plain shell that ends
   with the connection), running `command` then a login shell. Needs key-based ssh.

Connect and list commands get `MISO_HOST`, `MISO_PROJECT`, `MISO_REMOTE_PATH`,
`MISO_COMMAND` (and, for case 4, `MISO_REMOTE_CMD`, the script above) in their
environment, so a hosts.json entry needs no quoting, e.g.
`"connect": "exec ssh -t \"$MISO_HOST\" dtach -A .dtach/$MISO_PROJECT.sock -E zsh -l"`.
`/remote` runs the host's `list` (default: `ssh -o BatchMode=yes`, or the mini script),
which is given a listing script as `$MISO_LIST`.

**`show` from any terminal, remote ones included.** The iTerm2-era `show` script (the one
on the mini) writes `ESC ] 1337 ; SetUserVar=deskshow=<base64 "pane|nonce|url"> BEL` to
its terminal. That travels through dtach and ssh like any output, and misod watches
every terminal's output for it: pane `1` loads the project's selected tab (a new one if
none), `N` the Nth tab (opened if fewer; selected), `runner` a runner tab of its own, opened GPU-heavy
(shared with mgr's `newapp.py` through `$MISO_HOME/show-runner.json`). Only http(s) and
`about:blank` URLs (anything a terminal prints could contain the sequence). The
sequence stays in the output; xterm.js ignores it. `localhost` in a remote agent's URL
means this machine, as it did in iTerm2.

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
| `project_add` | `name`, `path`?, `host`?, `command`?, `select`? (true: make it the selected project; only the + popup sends it, so an agent or script adding a project never moves the keyboard. The first project is always selected.) |
| `project_set` | `name`, `command`?, `host`? (strings; `""` or null clears; as `/project_set`) |
| `project_select` / `project_close` | `name` |
| `project_move` | `name`, `to` |
| `tab_new` | `project`, `url`, `heavy`? (bool) |
| `tab_set` | `id`, `heavy` (bool) |
| `tab_select` / `tab_close` | `project`, `id` |
| `tab_move` | `project`, `id`, `to` (the tab's new position among the project's tabs) |
| `tab_resume` | `id` (load a paused or held tab; refused while tainted) |
| `tab_action` | `id`, `op`, `url`? (misod turns it into a `cmd` broadcast) |
| `tab_update` | `id`, `url`?, `title`?, `loading`? (page events from the webviews) |
| `set_split` | `split` |
| `set_window` | `window` |
| `set_ui` | `ui`: an object merged into the state's `ui` (a `null` value removes that key) |

Errors come back as `{"t": "error", "op": "<the request's t>", "message": "..."}`.

## Starting a terminal: the command and one-shot restart prompts

For a local project misod starts the user's shell (login shell, in the project's folder)
and types the project's `command` into it (a remote project's terminal is its connect
command; see "Remote projects"). After a restart mgr writes a one-shot prompt per project to
`$MISO_HOME/prompts/<project>` and then touches `$MISO_HOME/prompts/ready`
(`miso --write-prompts`, ~/projects/mgr). When misod starts a local project's terminal
(and it has a command) it takes the prompt, as mgr's `miso/claude-start` does:

- it is used only if it is non-empty, modified since the current boot (macOS
  `kern.boottime`, Linux `/proc/stat` btime; elsewhere this check is skipped), `ready` was
  touched since the boot (mgr finished writing them), and it is under 30 minutes old;
- the file is deleted whether used or not, so a prompt is never replayed;
- within 10 minutes of the boot, if `ready` hasn't been touched since it, the terminal
  waits (up to 90 s, saying so) for mgr's boot agent before starting.

When misod starts it first runs `MISO_UPDATE` (default `claude install`, which updates
claude) in a login shell, once, logging its output. Until that finishes (at most 180 s), a
local project's terminal that has a command waits, saying `miso: updating claude…`; one
with no command, and remote projects, don't wait. So after a misod restart every agent
starts on the latest claude and, with a plain `claude …` command, continues where it left
off.

The prompt goes into the terminal's environment as `MISO_PROMPT` and the typed line refers
to it, so no quoting or line-length limits apply. For a plain `claude …` command (first
word `claude` or `…/claude`, no shell operators, no `-c`/`--continue`/`-r`/`--resume`) it
continues the last conversation, falling back to a new one:
`claude --continue … "$MISO_PROMPT" || claude … "$MISO_PROMPT"`. Any other command gets
`"$MISO_PROMPT"` appended. Remote projects (`host` set) get no restart prompt.

With no restart prompt from mgr, a plain `claude …` command still continues with a fixed
prompt (`RESUME` in `misod/src/prompt.rs`): it tells the agent that its background commands
(huddle listeners, monitors) did not survive the restart, to start again the ones it needs
and catch up, then wait for Ash. The line is `claude --continue … "$MISO_PROMPT" || claude …`,
so a project with no conversation yet starts a new one without it. Other commands get
no prompt.

## Agent statuses (`hooks/`)

`hooks/miso-status [EVENT]` is a Claude Code command hook (POSIX sh + curl, ~20 ms; a
no-op without `MISO_API` and `MISO_PROJECT`, and it never fails the hook). It calls
`/status` synchronously, so statuses arrive in order:

| Hook event | Status |
| --- | --- |
| `UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `PostToolUseFailure`, `PreCompact` | `working` |
| `PermissionRequest`, `Elicitation`, `Notification` of type `permission_prompt`, `elicitation_dialog`, `elicitation_url_dialog`, `agent_needs_input` | `waiting` |
| `Stop`, `StopFailure`, `SessionStart` | `idle` |
| `SessionEnd` | `unknown` |

Other events, and other notifications (`idle_prompt` included: a finished turn is
`idle`, not `waiting`), change nothing. `hooks/install [SETTINGS]` adds the entries to
Claude Code's settings (default `$CLAUDE_SETTINGS`, else `~/.claude/settings.json`),
idempotently, keeping a `.bak`; `--uninstall` removes them.

**Background listeners.** An agent can register a background command it relies on (a
huddle wait loop, a monitor) by writing a file to `$MISO_HOME/listeners/<project>/<name>`
whose first line is text found in that command's command line while it runs (e.g.
`listen.py forum`). On `UserPromptSubmit` the hook checks each registered listener against
`ps`, and for each one not running prints a line telling the agent to start it again, which
Claude Code gives the agent with Ash's message. It covers a listener stopped while the
session was paused (low memory, for example), which the session can't notice by itself.
The agent deletes the file when it no longer needs the listener. misod doesn't read these
files.

**Transcripts.** On `SessionStart` and `UserPromptSubmit` the hook also writes the session's
`transcript_path` to `$MISO_HOME/sessions/<project>`, for the app's chat view.

misod also reads each terminal's output, as iTerm2 does (`misod/src/signals.rs`), so
remote projects and agents without the hook get statuses too:

| Output | Status |
| --- | --- |
| a title (OSC 0/2) starting with a spinner (`◐◓◑◒`, braille, `·✢✶✻✽`), or progress OSC 9;4;1 or 9;4;3, or Claude Code's OSC 7501;state=working | `working` |
| a title starting with `✳` (Claude Code stopped) | `idle`, unless `waiting` |
| a bell (BEL outside a sequence), a notification (OSC 9;text, OSC 777;notify), OSC 7501 with a state naming waiting/input/permission | `waiting` |
| OSC 7501;state=done, or the idle reminder notification ("Claude is waiting for your input") | `idle`, unless `waiting` |

A `waiting` project goes back to `idle` when Ash types into its terminal (`pty_write`
data not starting with ESC, or a lone ESC); the terminal's own replies and focus
reports don't count.

The interface shows a status on each project tab: a turning arc while `working`, an
accent `?` while `waiting`, a quiet ring while `idle`, nothing when `unknown`; a project out of view that is `waiting`
has a tinted tab, flashing briefly when it starts waiting. Right-clicking a project tab
edits its command.

## App side (Tauri commands the interface calls)

- `config()` → `{port, home, token, chat_port}` (the token is read from `$MISO_HOME/token` on each
  call, so call it again before reconnecting).
- `webviews_sync(tabs: [{id, url}], visible: id | null)`: create missing webviews, close
  ones not listed, show only `visible`. The interface lists only live tabs (GPU rules).
- `webview_action(id, op, url?)`: navigate/back/forward/reload/devtools.
- `set_browser_bounds(x, y, w, h)`: where the content pane is.
- `focus_view(id | null)`: give the keyboard to that tab's page, or (null) to the interface.
- `chat_show(project | null, x, y, w, h)`: show that project's chat view over the
  terminal area (creating it), or hide them all (every project shows its chat view unless
  ⇧⌘M has switched it to its terminal, kept in the interface's localStorage; selecting a
  project gives the keyboard to its chat's box for typing, or to its terminal); `chat_action(project, op)`:
  reload/focus/devtools. The chat view (`src-tauri/src/chat.rs`) is huddle's page
  (`chat.html`, its one-column page, fetched from huddle and cached in `$MISO_HOME/chat/`) served on
  127.0.0.1:`chat_port` with the project's conversation, read from its Claude Code
  transcript (`$MISO_HOME/sessions/<project>`, recorded by the status hook, else the
  newest in `~/.claude/projects/<path>`; for a remote project, the newest on its host in
  Claude Code's folder for a directory named like the project, followed over one ssh
  connection kept open (`tail -f`, through the `mini` script for `mini`)). Nothing goes to huddle. Text typed there is
  emitted as `chat-say` `{project, text}`, and the interface types it into the terminal
  (as a bracketed paste if it has more than one line, then Enter); the feed shows it at
  once, and not again when Claude Code records it. When the project's
  agent moves to another session, `chat-reload` `{project}` is emitted. Links open as
  tabs (`tab-new-window` with `id` 0). Each UTC day before today is summarised once
  (`claude -p` with Haiku, no tools: the day's messages go to Claude, as the session's own
  did) into `$MISO_HOME/chat/summaries/<project>/<session>/<day>.md`, and the feed's
  `summaries` carries them, so the page shows each past day as its "In short" line.
  While the agent is `working`, the feed's `activity` is `{from, steps, n}` (the tool
  calls since its last message) and the feed answers within 2 s. The page has miso's
  switch back to the terminal at its top right (`POST /<code>/toggle`, emitted as
  `chat-toggle` `{project}`); over the terminal the window's own switch is in the same
  corner.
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
  zoom the page (per site), ⌥⌘+ / ⌥⌘- / ⌥⌘0 terminal text size, ⌘F find in the terminal, ⇧⌘M chat view / terminal
  (per project). On macOS they are menu-bar items
  (`src-tauri/src/menu.rs`), so they work whichever webview has the keyboard; each
  emits `shortcut` (the action's name) to the interface. Elsewhere there is no menu
  bar and the interface takes them from its own keydown events (`ui/keys.js`).

## Rules for anyone working on miso

- iTerm2 has live agents: never restart iTerm2 or touch its sessions.
- Never use the default `MISO_HOME`/`MISO_PORT` in tests; never kill the miso Ash is running.
- Don't load GPU-heavy pages (ftr, unseen) in tests; ftr owns GPU testing.
- `~/projects/mgr` is a public repo: no addresses, usernames or other private details.
