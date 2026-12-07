// Prevents an extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// CEF relaunches this binary as its helper processes (renderer, GPU...); the
// attribute sends those off before Tauri starts.
#[tauri_runtime_cef::cef_entry_point]
fn main() {
  miso_lib::run();
}
