//! One-shot restart prompts. After a restart, mgr writes a prompt for each project to
//! `$MISO_HOME/prompts/<project>` and then touches `$MISO_HOME/prompts/ready`. When
//! misod starts a project's terminal it passes that prompt to the agent, once, and
//! deletes the file, so an old prompt is never replayed. The rules match mgr's
//! `miso/claude-start` (the iTerm2 equivalent); see design/misod.md.

use std::{
  path::Path,
  time::{Duration, SystemTime},
};

/// A prompt older than this is stale.
pub const MAX_AGE: Duration = Duration::from_secs(30 * 60);
/// Just after a boot, a terminal waits (up to WAIT) for mgr's boot agent to write
/// this boot's prompts.
pub const JUST_BOOTED: Duration = Duration::from_secs(10 * 60);
pub const WAIT: Duration = Duration::from_secs(90);

/// When the machine booted (None if we can't tell: then only the age and `ready`
/// rules apply).
pub fn boot_time() -> Option<SystemTime> {
  #[cfg(target_os = "macos")]
  {
    // "{ sec = 1765000000, usec = 123 } Sun Dec  7 ..."
    let out = std::process::Command::new("/usr/sbin/sysctl").args(["-n", "kern.boottime"]).output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout);
    let sec: u64 = s.split("sec = ").nth(1)?.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()?;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(sec))
  }
  #[cfg(target_os = "linux")]
  {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let sec: u64 = stat.lines().find_map(|l| l.strip_prefix("btime "))?.trim().parse().ok()?;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(sec))
  }
  #[cfg(not(any(target_os = "macos", target_os = "linux")))]
  {
    None
  }
}

fn mtime(p: &Path) -> Option<SystemTime> {
  std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// `ready` was touched this boot: this boot's prompts are all written.
fn ready_this_boot(dir: &Path, boot: Option<SystemTime>) -> bool {
  mtime(&dir.join("ready")).is_some_and(|r| boot.is_none_or(|b| r >= b))
}

/// Should a terminal starting now wait for mgr to write this boot's prompts? Only
/// within JUST_BOOTED of the boot, and only until `ready` is touched.
pub fn should_wait(dir: &Path, now: SystemTime, boot: Option<SystemTime>) -> bool {
  let Some(b) = boot else { return false };
  now.duration_since(b).is_ok_and(|up| up < JUST_BOOTED) && !ready_this_boot(dir, boot)
}

/// The project's prompt, if it is one to use now: non-empty, written this boot,
/// `ready` touched this boot (mgr finished writing them), and under MAX_AGE old.
/// The file is deleted whether it's used or not: a prompt is never replayed.
pub fn take(dir: &Path, project: &str, now: SystemTime, boot: Option<SystemTime>) -> Option<String> {
  if project.is_empty() || project.contains(['/', '\\']) || project.starts_with('.') || project == "ready" {
    return None;
  }
  let f = dir.join(project);
  let written = mtime(&f)?;
  let text = std::fs::read_to_string(&f).ok();
  if let Err(e) = std::fs::remove_file(&f) {
    eprintln!("misod: can't delete {}: {e}", f.display());
    return None; // never risk replaying it
  }
  let this_boot = boot.is_none_or(|b| written >= b);
  let fresh = now.duration_since(written).map_or(true, |age| age < MAX_AGE);
  let text = text?.trim().to_string();
  (this_boot && fresh && ready_this_boot(dir, boot) && !text.is_empty()).then_some(text)
}

/// The prompt a plain claude agent continues with when mgr wrote none for it: its
/// conversation comes back with `--continue`, but its background commands (huddle
/// listeners, monitors) don't, so it is told to start them again.
pub const RESUME: &str = "miso restarted this terminal and continued your conversation. Background commands you had running (huddle listeners, monitors, servers) did not survive the restart. Start again the ones you still need, catching up on anything you missed (for a huddle, follow \"Coming back\" in its manual). Then wait for Ash, unless something you find needs you now.";

/// The line that continues a plain claude command's last conversation with the RESUME
/// prompt (in MISO_PROMPT), or starts a new conversation without it if there is none:
/// `claude --continue … "$MISO_PROMPT" || claude …`. None for any other command.
pub fn resume_line(command: &str) -> Option<String> {
  let command = command.trim();
  let words: Vec<&str> = command.split_whitespace().collect();
  let simple = !command.contains(['|', '&', ';', '<', '>', '(', ')', '`', '$', '\n']);
  let is_claude = words.first().is_some_and(|w| w.rsplit('/').next() == Some("claude"));
  let continues = words.iter().any(|w| matches!(*w, "-c" | "--continue" | "-r" | "--resume") || w.starts_with("--resume="));
  if !(simple && is_claude && !continues) {
    return None;
  }
  let (prog, rest) = (words[0], words[1..].join(" "));
  let rest = if rest.is_empty() { String::new() } else { format!(" {rest}") };
  Some(format!("{prog} --continue{rest} \"$MISO_PROMPT\" || {prog}{rest}"))
}

/// The line typed into a new terminal to start `command`, given the prompt in the
/// environment variable MISO_PROMPT (`with_prompt`). For a plain `claude …` command
/// (no shell operators, no continue/resume flag) the prompt continues the last
/// conversation, falling back to a new one, as claude-start does:
/// `claude --continue … "$MISO_PROMPT" || claude … "$MISO_PROMPT"`.
/// Anything else gets the prompt as a last argument.
///
/// Without a prompt, a plain claude command also continues the project's last
/// conversation if there is one (`claude --continue … || claude …`), so an agent
/// picks up where it left off whenever its terminal starts.
pub fn command_line(command: &str, with_prompt: bool) -> String {
  let command = command.trim();
  const P: &str = "\"$MISO_PROMPT\"";
  let words: Vec<&str> = command.split_whitespace().collect();
  let simple = !command.contains(['|', '&', ';', '<', '>', '(', ')', '`', '$', '\n']);
  let is_claude = words.first().is_some_and(|w| w.rsplit('/').next() == Some("claude"));
  let continues = words.iter().any(|w| matches!(*w, "-c" | "--continue" | "-r" | "--resume") || w.starts_with("--resume="));
  if !with_prompt {
    if simple && is_claude && !continues {
      let (prog, rest) = (words[0], words[1..].join(" "));
      let rest = if rest.is_empty() { String::new() } else { format!(" {rest}") };
      return format!("{prog} --continue{rest} || {prog}{rest}");
    }
    return command.to_string();
  }
  if simple && is_claude && !continues {
    let (prog, rest) = (words[0], words[1..].join(" "));
    let rest = if rest.is_empty() { String::new() } else { format!("{rest} ") };
    format!("{prog} --continue {rest}{P} || {prog} {rest}{P}")
  } else {
    format!("{command} {P}")
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs::{self, File, FileTimes};

  fn dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("misod-prompt-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
  }
  fn write(p: &Path, text: &str, at: SystemTime) {
    fs::write(p, text).unwrap();
    File::options().write(true).open(p).unwrap().set_times(FileTimes::new().set_modified(at)).unwrap();
  }
  const MIN: Duration = Duration::from_secs(60);

  #[test]
  fn prompt_rules() {
    let d = dir("rules");
    let now = SystemTime::now();
    let boot = Some(now - 60 * MIN);
    // fresh, this boot, ready touched after it: used once, then gone
    write(&d.join("ready"), "", now - 2 * MIN);
    write(&d.join("a"), "  hello there \n", now - 3 * MIN);
    assert_eq!(take(&d, "a", now, boot).as_deref(), Some("hello there"));
    assert!(!d.join("a").exists());
    assert_eq!(take(&d, "a", now, boot), None);
    // too old: not used, but deleted
    write(&d.join("b"), "old", now - 31 * MIN);
    assert_eq!(take(&d, "b", now, boot), None);
    assert!(!d.join("b").exists());
    // from before this boot
    write(&d.join("c"), "last boot", now - 61 * MIN);
    assert_eq!(take(&d, "c", now, Some(now - 30 * MIN)), None);
    assert!(!d.join("c").exists());
    // empty
    write(&d.join("e"), " \n", now - MIN);
    assert_eq!(take(&d, "e", now, boot), None);
    // ready not touched this boot (or missing): mgr hasn't finished; not used
    write(&d.join("ready"), "", now - 90 * MIN);
    write(&d.join("f"), "x", now - MIN);
    assert_eq!(take(&d, "f", now, boot), None);
    fs::remove_file(d.join("ready")).unwrap();
    write(&d.join("g"), "x", now - MIN);
    assert_eq!(take(&d, "g", now, boot), None);
    // no boot time known: age and ready still apply
    write(&d.join("ready"), "", now - MIN);
    write(&d.join("h"), "x", now - MIN);
    assert_eq!(take(&d, "h", now, None).as_deref(), Some("x"));
    // names that aren't a project's file
    write(&d.join("ready"), "", now - MIN);
    assert_eq!(take(&d, "ready", now, boot), None);
    assert!(d.join("ready").exists());
    assert_eq!(take(&d, "../x", now, boot), None);
  }

  #[test]
  fn waiting_for_mgr() {
    let d = dir("wait");
    let now = SystemTime::now();
    // long since boot: never wait
    assert!(!should_wait(&d, now, Some(now - 60 * MIN)));
    assert!(!should_wait(&d, now, None));
    // just booted, no ready (or an old one): wait
    assert!(should_wait(&d, now, Some(now - MIN)));
    write(&d.join("ready"), "", now - 5 * MIN);
    assert!(should_wait(&d, now, Some(now - 2 * MIN)));
    // ready touched this boot: go
    write(&d.join("ready"), "", now - 30 * Duration::from_secs(1));
    assert!(!should_wait(&d, now, Some(now - 2 * MIN)));
  }

  #[test]
  fn command_lines() {
    assert_eq!(command_line("claude", false), "claude --continue || claude");
    assert_eq!(command_line("claude --model opus", false), "claude --continue --model opus || claude --model opus");
    assert_eq!(command_line("claude --continue", false), "claude --continue");
    assert_eq!(command_line("cat", false), "cat");
    assert_eq!(command_line(" claude ", true), r#"claude --continue "$MISO_PROMPT" || claude "$MISO_PROMPT""#);
    assert_eq!(
      command_line("claude --dangerously-skip-permissions", true),
      r#"claude --continue --dangerously-skip-permissions "$MISO_PROMPT" || claude --dangerously-skip-permissions "$MISO_PROMPT""#
    );
    assert_eq!(
      command_line("/opt/bin/claude", true),
      r#"/opt/bin/claude --continue "$MISO_PROMPT" || /opt/bin/claude "$MISO_PROMPT""#
    );
    assert_eq!(command_line("claude -c", true), r#"claude -c "$MISO_PROMPT""#);
    assert_eq!(command_line("claude --continue || claude", true), r#"claude --continue || claude "$MISO_PROMPT""#);
    assert_eq!(command_line("aider", true), r#"aider "$MISO_PROMPT""#);
  }

  #[test]
  fn resume_lines() {
    assert_eq!(resume_line(" claude ").as_deref(), Some(r#"claude --continue "$MISO_PROMPT" || claude"#));
    assert_eq!(
      resume_line("claude --model opus").as_deref(),
      Some(r#"claude --continue --model opus "$MISO_PROMPT" || claude --model opus"#)
    );
    assert_eq!(resume_line("claude --continue"), None);
    assert_eq!(resume_line("claude -r"), None);
    assert_eq!(resume_line("claude || true"), None);
    assert_eq!(resume_line("aider"), None);
  }
}
