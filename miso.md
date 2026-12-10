# miso: handover (2026-12-08)

Until now miso was built from the **mgr** project's Claude conversation, along with the
subagents it launched. This note hands the work to the miso project's own agent.
`CLAUDE.md` covers the layout and the build; `design/misod.md` is the contract. Read both
before changing anything.

## Where things stand

miso is in daily use. Ash moved off the iTerm2 miso on 2026-12-07/08.

- **What Ash runs:** `/Applications/miso.app`, the release build. misod is bundled inside
  it, port 8720, state in `~/.miso`.
- **Projects in the app:** mgr, msg, ftr (local); huddle, unseen (on the mini, through
  `~/.local/bin/mini --chat`); and miso itself. Each project's agent lives in a misod
  terminal.
- **Restart recovery:** `~/.miso/boot` exists, so after a crash mgr's boot agent
  (`~/projects/mgr/restart/onboot.sh`) starts misod and opens the app.
  `~/projects/mgr/miso/newapp.py` writes the restart prompts to `~/.miso/prompts/`.
- **launchd:** `org.mgr.misod` is **not** installed. misod is started by the app, detached.
- **Status hook:** `hooks/miso-status` is installed in `~/.claude/settings.json`, so
  project tabs show working/waiting dots.
- **Start command:** a plain `claude` command starts as `claude --continue || claude`.

History, in commits:
1. the trial;
2. the daemon split;
3. waves B1 to B4: start commands, prompts and statuses; GPU rules; remote projects;
   shortcuts, find, links, popups as tabs, downloads, permissions and the bundle;
4. bare project names fall back to the mini;
5. `select` on `project_add`.

## Rules that matter most

- **Never restart, kill or replace misod without asking Ash first.** It ends every miso
  terminal, and every agent in them, including yours.
  - Rebuilding and reopening only the window is harmless.
  - A changed misod takes effect only when misod restarts. So a misod change is "ready"
    once it's committed and tested, and "deployed" only when Ash says when.
- **Deploying a new window** (after `cargo tauri build` in `src-tauri/`):
  - quit the running app by killing its pid (`osascript … quit` didn't work);
  - `ditto` `target/release/bundle/macos/miso.app` to `/Applications/miso.app`;
  - `open` it.
  - If misod also has to restart, do it only with Ash's go-ahead: kill the process on
    8720 before opening.
- **Tests and dev copies always use a scratch `MISO_HOME` and another `MISO_PORT`.**
  - 8720 and `~/.miso` belong to Ash's copy.
  - msg is on 8710, the dashboard on 8700, and earlier test runs used 8730–8754.
  - A dev window steals focus, so tell Ash before you start one.
- **iTerm2 may still have live agents in it:** never restart iTerm2 or touch its sessions.
- **GPU:**
  - ftr owns GPU testing. Don't load GPU-heavy pages (ftr, unseen, nøøb.org WebGPU
    scenes) in tests.
  - Stay hands-off while a project has a live `.mgr/run.json` / `run.log` heartbeat.
- **Private details:** never put addresses, usernames or passwords in the repo. The mini's
  address lives only in `~/.local/bin/mini`.
- **mgr's code that talks to miso** is `~/projects/mgr/miso/newapp.py`, `show`,
  `miso.py`, `gpuguard.py`, `restart/onboot.sh` and `dash/server.py`.
  - It belongs to mgr, a public repo.
  - Change the misod API only deliberately: update `design/misod.md` in the same commit,
    and tell mgr if its side needs to follow.

## Ash's design decisions

- Chromium (CEF), not WebKit; Rust; native and cross-platform (Linux/Windows eventually);
  not Electron.
- Layout: projects in tabs along the top; the agent's terminal on the left; the
  **content pane** (Ash's name for the right-hand pane) with multiple Chromium tabs on
  the right. The boundaries are draggable and persistent.
- Longer term, the left pane becomes our own layout over a hidden terminal, local or
  remote. That gives us fonts, images, and filtering out detail Ash doesn't need.
- UI principle: show the minimal amount of fluff, only what the current task needs.
  Example: the + button pops up a single field, and nothing is visible all the time.
- Interactions are live. For example, dragging the split resizes the content pane as you
  drag, with no white flash.
- URLs display punycode-decoded: nøøb.org, not `xn--nb-lkaa.org`.
- Adding a project never moves the selection or the keyboard, unless Ash used the +
  popup.
- The tab metadata is always available to agents: `$MISO_STATE`, `$MISO_API/tabs`.
- The left pane is the **chat view** by default (2026-12-10; deployed, and Ash: "a thing of
  absolute and total beauty"): huddle's chat.html served locally from the agent's
  transcript, in nøøb teal (#019080), past days folded into summaries, working dots with
  the current step, the switch (⇧⌘M) in the pane's top-right corner. The terminal stays
  one click away. Ash's eventual aim: the left column does all the agent interaction,
  huddles included (not built yet). Page changes go through huddle-ash (chat.html);
  miso's own CSS/JS additions are `TOGGLE` in `src-tauri/src/chat.rs`.
- Icon: a black-and-white woodcut miso bowl with `>_` in the soup (`design/icon.svg`).
  Ash called it done; don't change it unasked.

## Pending

1. **Not yet deployed: the `select` change (1057188).** It needs a misod restart, so wait
   for Ash's say-so. When it's done, each project resumes with `claude --continue`, and
   ones whose command is `claude` do it by themselves.
   Also waiting on that restart: with no prompt from mgr, a `claude` agent now continues
   with miso's resume prompt, which tells it to start its huddle listeners again
   (`prompt::RESUME`; Ash asked for it on 2026-12-09).
2. **Linux/Windows shortcuts:** Ctrl+W/F/R/T/L are taken from the shell there, which loses
   reverse search and delete-word. Ctrl+Shift for those would avoid it. Ash's call; not
   run on Linux/Windows at all yet.
3. **A possible gap in terminal replay:** after an app restart, one earlier terminal line
   was missing from the replayed scrollback (seen once by the B4 agent). Investigate in
   `misod/src/daemon.rs` (scrollback and `pty_open` replay).
4. **DevTools (⌥⌘I):** Chromium logged "disallowed by the system admin".
5. **Not verified:**
   - a hidden heavy page keeps drawing during a GPU run (needs ftr; don't test it
     yourself);
   - the look of the find box and the download note (no screenshots were possible);
   - the deny side of permissions.
6. **Retiring the iTerm2 miso:** once every project is in the app, mgr retires its iTerm2
   watcher (`org.mgr.miso-watch`). That's mgr's side; coordinate with it.
7. **Release builds:** the bundle targets are `["app"]` only; no .dmg.
8. **Possibly later:** install launchd `org.mgr.misod` (`~/projects/mgr/launchd/install.sh
   misod`) so misod restarts if it dies. Ask Ash first.

## Pointers

- Design doc (early; predates the Tauri/CEF decision):
  https://claude.ai/artifact/Q68zqgypwjitayep21BPkt
- Why Chromium: `~/projects/ftr/design/reboot-hunt.md`, part 4.
- The mgr conversation that built all this is in
  `~/.claude/projects/-Users-asnaroo-projects-mgr/`, if you ever need the history.
