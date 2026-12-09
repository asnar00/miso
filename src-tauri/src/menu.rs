//! The macOS menu bar. Its key equivalents are how miso's shortcuts reach the
//! interface whichever webview has the keyboard (a page in the content pane gets
//! keys first, and Chromium consumes most of them): each shortcut item sends its id
//! to the interface as a `shortcut` event (`ui/keys.js` carries it out). The Edit
//! menu also gives Chromium the copy:/paste: actions behind ⌘C/⌘V.
//!
//! Linux and Windows get no menu bar (it would be fluff); the interface handles the
//! same shortcuts, with Ctrl, from its own keydown events.

use tauri::{
  menu::{Menu, MenuItem, PredefinedMenuItem, Submenu},
  AppHandle, Emitter, Runtime,
};

/// (id, label, accelerator); a `None` id is a separator.
const SHORTCUTS: &[(&str, &[(Option<&str>, &str, &str)])] = &[
  (
    "View",
    &[
      (Some("chat-toggle"), "Chat View / Terminal", "CmdOrCtrl+Shift+M"),
      (Some("find"), "Find in Terminal", "CmdOrCtrl+F"),
      (None, "", ""),
      (Some("zoom-in"), "Zoom In", "CmdOrCtrl+Equal"),
      (Some("zoom-in#plus"), "Zoom In", "CmdOrCtrl+Shift+Equal"), // ⌘+ on most layouts
      (Some("zoom-out"), "Zoom Out", "CmdOrCtrl+Minus"),
      (Some("zoom-reset"), "Actual Size", "CmdOrCtrl+0"),
      (None, "", ""),
      (Some("font-bigger"), "Larger Terminal Text", "CmdOrCtrl+Alt+Equal"),
      (Some("font-bigger#plus"), "Larger Terminal Text", "CmdOrCtrl+Alt+Shift+Equal"),
      (Some("font-smaller"), "Smaller Terminal Text", "CmdOrCtrl+Alt+Minus"),
      (Some("font-reset"), "Terminal Text Actual Size", "CmdOrCtrl+Alt+0"),
      (None, "", ""),
      (Some("reload"), "Reload Page", "CmdOrCtrl+R"),
      (Some("devtools"), "Developer Tools", "CmdOrCtrl+Alt+I"),
    ],
  ),
  (
    "Tab",
    &[
      (Some("tab-new"), "New Tab", "CmdOrCtrl+T"),
      (Some("location"), "Open Location", "CmdOrCtrl+L"),
      (Some("tab-close"), "Close Tab", "CmdOrCtrl+W"),
      (None, "", ""),
      (Some("tab-next"), "Next Tab", "Ctrl+Tab"),
      (Some("tab-prev"), "Previous Tab", "Ctrl+Shift+Tab"),
      (None, "", ""),
      (Some("back"), "Back", "CmdOrCtrl+BracketLeft"),
      (Some("forward"), "Forward", "CmdOrCtrl+BracketRight"),
    ],
  ),
  (
    "Project",
    &[
      (Some("project-prev"), "Previous Project", "CmdOrCtrl+Shift+BracketLeft"),
      (Some("project-next"), "Next Project", "CmdOrCtrl+Shift+BracketRight"),
      (None, "", ""),
      (Some("project-1"), "Project 1", "CmdOrCtrl+1"),
      (Some("project-2"), "Project 2", "CmdOrCtrl+2"),
      (Some("project-3"), "Project 3", "CmdOrCtrl+3"),
      (Some("project-4"), "Project 4", "CmdOrCtrl+4"),
      (Some("project-5"), "Project 5", "CmdOrCtrl+5"),
      (Some("project-6"), "Project 6", "CmdOrCtrl+6"),
      (Some("project-7"), "Project 7", "CmdOrCtrl+7"),
      (Some("project-8"), "Project 8", "CmdOrCtrl+8"),
      (Some("project-9"), "Project 9", "CmdOrCtrl+9"),
    ],
  ),
];

const PREFIX: &str = "key:";

/// Install the menu bar (macOS only) and route its shortcut items to the interface.
pub fn install<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
  if !cfg!(target_os = "macos") {
    return Ok(());
  }
  let sep = || PredefinedMenuItem::separator(app);
  let app_menu = Submenu::with_items(
    app,
    "miso",
    true,
    &[
      &PredefinedMenuItem::hide(app, None)?,
      &PredefinedMenuItem::hide_others(app, None)?,
      &PredefinedMenuItem::show_all(app, None)?,
      &sep()?,
      &PredefinedMenuItem::quit(app, None)?,
    ],
  )?;
  let edit = Submenu::with_items(
    app,
    "Edit",
    true,
    &[
      &PredefinedMenuItem::undo(app, None)?,
      &PredefinedMenuItem::redo(app, None)?,
      &sep()?,
      &PredefinedMenuItem::cut(app, None)?,
      &PredefinedMenuItem::copy(app, None)?,
      &PredefinedMenuItem::paste(app, None)?,
      &PredefinedMenuItem::select_all(app, None)?,
    ],
  )?;
  let menu = Menu::with_items(app, &[&app_menu, &edit])?;
  for (title, items) in SHORTCUTS {
    let sub = Submenu::new(app, *title, true)?;
    for (id, label, accel) in *items {
      match id {
        Some(id) => sub.append(&MenuItem::with_id(app, format!("{PREFIX}{id}"), *label, true, Some(*accel))?)?,
        None => sub.append(&sep()?)?,
      }
    }
    menu.append(&sub)?;
  }
  let window = Submenu::with_items(
    app,
    "Window",
    true,
    &[&PredefinedMenuItem::minimize(app, None)?, &PredefinedMenuItem::fullscreen(app, None)?],
  )?;
  menu.append(&window)?;
  app.set_menu(menu)?;
  app.on_menu_event(|app, e| {
    if let Some(id) = e.id().as_ref().strip_prefix(PREFIX) {
      // ids are unique; a second key for the same action is `action#name`
      let action = id.split('#').next().unwrap_or(id);
      let _ = app.emit_to("ui", "shortcut", action);
    }
  });
  Ok(())
}
