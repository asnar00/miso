//! Before tauri-build runs: put misod where `bundle.externalBin` expects it,
//! `binaries/misod-<target triple>`, from the workspace's target folder (misod is
//! built first by `beforeDevCommand` / `beforeBuildCommand`). tauri-build then copies
//! it next to the app's executable, and the bundler into miso.app/Contents/MacOS.

use std::path::PathBuf;

fn main() {
  let target = std::env::var("TARGET").unwrap();
  let profile = std::env::var("PROFILE").unwrap(); // "debug" or "release"
  let exe = if target.contains("windows") { ".exe" } else { "" };
  let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("..").join("target");
  let name = format!("misod{exe}");
  let candidates = [root.join(&target).join(&profile).join(&name), root.join(&profile).join(&name)];
  for c in &candidates {
    println!("cargo:rerun-if-changed={}", c.display());
  }
  let built = candidates.into_iter().find(|p| p.is_file());
  let dest_dir = PathBuf::from("binaries");
  let dest = dest_dir.join(format!("misod-{target}{exe}"));
  match built {
    Some(src) => {
      std::fs::create_dir_all(&dest_dir).unwrap();
      let _ = std::fs::remove_file(&dest);
      std::fs::copy(&src, &dest).unwrap_or_else(|e| panic!("copying {} to {}: {e}", src.display(), dest.display()));
    }
    None if dest.is_file() => {} // an older copy will do
    None => panic!("misod isn't built: run `cargo build -p misod{}` first", if profile == "release" { " --release" } else { "" }),
  }
  tauri_build::build()
}
