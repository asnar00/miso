//! How a content-pane page's requests for more are answered: new windows, downloads
//! and permissions. Attached to every tab's webview by `attach`.
//!
//! - A link with `target=_blank`, or `window.open`, becomes a new tab in the same
//!   project (the interface asks misod for it), never a separate native window. The
//!   new page has no `window.opener`.
//! - Downloads go straight to ~/Downloads (no dialog; `name (1).ext` if taken); the
//!   interface shows a one-line note while it runs and when it's done.
//! - Permission requests (camera, microphone, notifications, clipboard, location, …)
//!   are allowed for pages served from this machine (localhost, 127.0.0.1, ::1,
//!   *.localhost) and denied silently for everything else. Chromium remembers an
//!   answer per origin in the profile. Request types Tauri has no name for
//!   (storage access, FedCM sign-in, local network access, …) are left to Chromium's
//!   default, so sign-in flows keep working.

use std::{
  path::{Path, PathBuf},
  sync::{Arc, Mutex},
};
use tauri::{
  webview::{DownloadEvent, NewWindowResponse, PermissionKind, PermissionResponse, WebviewBuilder},
  AppHandle, Emitter, Runtime, Url,
};

/// Wire a tab's webview up to the policies above.
pub fn attach<R: Runtime>(builder: WebviewBuilder<R>, app: &AppHandle<R>, id: u64) -> WebviewBuilder<R> {
  let (a1, a2) = (app.clone(), app.clone());
  // The page's URL, for the permission policy. Kept here because the handlers run on
  // CEF's UI thread, where asking the webview for its URL would wait on the event
  // loop and hang the app.
  let page = Arc::new(Mutex::new(None::<Url>));
  let page2 = page.clone();
  builder
    .on_navigation(move |url| {
      *page2.lock().unwrap() = Some(url.clone());
      true
    })
    .on_new_window(move |url, _features| {
      let _ = a1.emit_to("ui", "tab-new-window", serde_json::json!({ "id": id, "url": url.to_string() }));
      NewWindowResponse::Deny
    })
    .on_download(move |_wv, event| {
      match event {
        DownloadEvent::Requested { url, destination } => {
          let name = file_name(&url, destination);
          let dir = dirs::download_dir().unwrap_or_else(|| {
            dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp")).join("Downloads")
          });
          let _ = std::fs::create_dir_all(&dir);
          *destination = unique_path(&dir, &name);
          let name = destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(name);
          let _ = a2.emit_to("ui", "download", serde_json::json!({ "id": id, "name": name, "state": "started" }));
        }
        DownloadEvent::Finished { path, success, .. } => {
          let name = path.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned());
          let _ = a2.emit_to(
            "ui",
            "download",
            serde_json::json!({ "id": id, "name": name, "path": path, "state": if success { "done" } else { "failed" } }),
          );
        }
        _ => {}
      }
      true
    })
    .on_permission_request(move |_wv, kind| {
      if kind == PermissionKind::Other {
        return PermissionResponse::Default;
      }
      match &*page.lock().unwrap() {
        Some(u) if is_local(u) => PermissionResponse::Allow,
        _ => PermissionResponse::Deny,
      }
    })
}

/// A page served from this machine.
pub fn is_local(u: &Url) -> bool {
  match u.host_str() {
    Some(h) => {
      let h = h.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
      h == "localhost" || h.ends_with(".localhost") || h == "127.0.0.1" || h == "::1"
    }
    None => false,
  }
}

/// The name to save a download as: Chromium's suggestion, else the URL's last segment.
fn file_name(url: &Url, suggested: &Path) -> String {
  let name = suggested.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
  let name = if name.is_empty() {
    url.path_segments().and_then(|mut s| s.next_back()).unwrap_or("").to_string()
  } else {
    name
  };
  // never a path: just the last component, without separators
  let name: String = name.chars().map(|c| if c == '/' || c == '\\' { '_' } else { c }).collect();
  if name.is_empty() || name == "." || name == ".." { "download".into() } else { name }
}

/// `dir/name`, or `dir/name (1).ext`, `(2)`, … if that's taken.
fn unique_path(dir: &Path, name: &str) -> PathBuf {
  let first = dir.join(name);
  if !first.exists() {
    return first;
  }
  let (stem, ext) = match name.rfind('.') {
    Some(i) if i > 0 => (&name[..i], &name[i..]),
    _ => (name, ""),
  };
  (1..)
    .map(|n| dir.join(format!("{stem} ({n}){ext}")))
    .find(|p| !p.exists())
    .unwrap()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn local_hosts() {
    for u in ["http://localhost:3000/", "http://127.0.0.1:8700", "http://[::1]:80/", "http://app.localhost/"] {
      assert!(is_local(&u.parse().unwrap()), "{u}");
    }
    for u in ["https://example.com/", "http://localhost.example.com/", "http://127.0.0.2/", "file:///tmp/x"] {
      assert!(!is_local(&u.parse().unwrap()), "{u}");
    }
  }

  #[test]
  fn download_names() {
    let u: Url = "https://x.org/a/report.pdf?x=1".parse().unwrap();
    assert_eq!(file_name(&u, Path::new("")), "report.pdf");
    assert_eq!(file_name(&u, Path::new("given.txt")), "given.txt");
    let dir = std::env::temp_dir().join(format!("miso-dl-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    assert_eq!(unique_path(&dir, "a.txt"), dir.join("a.txt"));
    std::fs::write(dir.join("a.txt"), "").unwrap();
    assert_eq!(unique_path(&dir, "a.txt"), dir.join("a (1).txt"));
    std::fs::write(dir.join("noext"), "").unwrap();
    assert_eq!(unique_path(&dir, "noext"), dir.join("noext (1)"));
    let _ = std::fs::remove_dir_all(&dir);
  }
}
