//! What an agent's terminal output says about it, as iTerm2 reads it: Claude Code sets
//! the terminal title with a spinner while it works (`◐ task`) and `✳ task` when it
//! stops, reports progress with OSC 9;4, and rings the bell or posts a notification
//! (OSC 9 / OSC 777) when it wants Ash. This works for any project, remote ones
//! included (their output comes through ssh), and alongside the Claude Code hook.

#[derive(Debug, PartialEq)]
pub enum Signal {
  Working,
  Idle,
  Waiting,
}

const MAX_OSC: usize = 4096;

#[derive(Default)]
enum Mode {
  #[default]
  Ground,
  Esc,
  Csi,
  Osc,
  OscEsc,
}

/// Reads terminal output a chunk at a time (sequences may span chunks).
#[derive(Default)]
pub struct Scanner {
  mode: Mode,
  osc: Vec<u8>,
}

impl Scanner {
  pub fn feed(&mut self, chunk: &[u8]) -> Vec<Signal> {
    let mut out = vec![];
    for &b in chunk {
      self.mode = match std::mem::take(&mut self.mode) {
        Mode::Ground => match b {
          0x1b => Mode::Esc,
          0x07 => {
            out.push(Signal::Waiting);
            Mode::Ground
          }
          _ => Mode::Ground,
        },
        Mode::Esc => after_esc(b, &mut self.osc),
        Mode::Csi => match b {
          0x40..=0x7e => Mode::Ground,
          0x1b => Mode::Esc,
          _ => Mode::Csi,
        },
        Mode::Osc => match b {
          0x07 => {
            out.extend(osc_signal(&self.osc));
            Mode::Ground
          }
          0x1b => Mode::OscEsc,
          _ => {
            if self.osc.len() < MAX_OSC {
              self.osc.push(b);
            }
            Mode::Osc
          }
        },
        Mode::OscEsc => {
          if b == b'\\' {
            out.extend(osc_signal(&self.osc));
            Mode::Ground
          } else {
            // not a terminator: drop the OSC; this ESC starts another sequence
            after_esc(b, &mut self.osc)
          }
        }
      };
    }
    out
  }
}

fn after_esc(b: u8, osc: &mut Vec<u8>) -> Mode {
  match b {
    b'[' => Mode::Csi,
    b']' => {
      osc.clear();
      Mode::Osc
    }
    0x1b => Mode::Esc,
    _ => Mode::Ground,
  }
}

fn osc_signal(osc: &[u8]) -> Option<Signal> {
  let s = String::from_utf8_lossy(osc);
  let (code, rest) = s.split_once(';')?;
  match code {
    "0" | "2" => title_signal(rest),
    "9" => match rest.strip_prefix("4;") {
      // progress: 1 (value), 3 (indeterminate) while busy; 0 clears (the title says
      // what follows); 2 error, 4 paused: nothing
      Some(p) => matches!(p.split(';').next(), Some("1" | "3")).then_some(Signal::Working),
      None => Some(notification(rest)),
    },
    "777" => rest.strip_prefix("notify;").map(notification),
    // Claude Code's own state report: state=working | done[:msg=…]
    "7501" => {
      let state = rest.split(':').find_map(|f| f.strip_prefix("state="))?;
      match state {
        "working" => Some(Signal::Working),
        "done" | "idle" => Some(Signal::Idle),
        s if ["wait", "input", "permission", "attention", "question", "blocked"].iter().any(|w| s.contains(w)) => Some(Signal::Waiting),
        _ => None,
      }
    }
    _ => None,
  }
}

/// A notification wants Ash, except Claude Code's reminder that it has been idle a
/// while ("Claude is waiting for your input"), which is no question.
fn notification(text: &str) -> Signal {
  if text.contains("waiting for your input") {
    Signal::Idle
  } else {
    Signal::Waiting
  }
}

/// Claude Code's title: a spinner character while it works, ✳ when it has stopped.
fn title_signal(title: &str) -> Option<Signal> {
  let c = title.chars().next()?;
  match c {
    '✳' => Some(Signal::Idle),
    '◐' | '◓' | '◑' | '◒' | '·' | '✢' | '✶' | '✻' | '✽' | '\u{2801}'..='\u{28ff}' => Some(Signal::Working),
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn reads_titles_progress_and_bells() {
    let out = "\x1b[1mhi\x1b[0m\x1b]0;◐ Task\x07text\x1b]0;◑ Task\x07\x1b]9;4;3;\x07\x1b]9;4;0;\x07\x1b]0;✳ Task\x1b\\\
               \x1b]0;plain title\x07\x07\x1b]9;Claude needs you\x07\x1b]777;notify;Claude;hi\x07\x1b]8;;http://x\x07link\x1b]8;;\x07";
    let want = vec![
      Signal::Working,
      Signal::Working,
      Signal::Working,
      Signal::Idle,
      Signal::Waiting,
      Signal::Waiting,
      Signal::Waiting,
    ];
    let out = out.as_bytes();
    for cut in 0..out.len() {
      let mut s = Scanner::default();
      let mut got = s.feed(&out[..cut]);
      got.extend(s.feed(&out[cut..]));
      assert_eq!(got, want, "cut at {cut}");
    }
  }

  #[test]
  fn the_idle_reminder_and_claude_codes_state_report() {
    let mut s = Scanner::default();
    assert_eq!(s.feed(b"\x1b]9;Claude is waiting for your input\x07"), vec![Signal::Idle]);
    assert_eq!(s.feed(b"\x1b]777;notify;Claude Code;Claude is waiting for your input\x07"), vec![Signal::Idle]);
    assert_eq!(s.feed(b"\x1b]9;Claude needs your permission to use Bash\x07"), vec![Signal::Waiting]);
    assert_eq!(s.feed(b"\x1b]7501;state=working:app=claude-code\x07"), vec![Signal::Working]);
    assert_eq!(s.feed(b"\x1b]7501;state=done:app=claude-code:msg=aGk=\x07"), vec![Signal::Idle]);
    assert_eq!(s.feed(b"\x1b]7501;?\x07"), vec![]);
  }

  #[test]
  fn a_bell_inside_an_osc_is_its_end_not_a_bell() {
    let mut s = Scanner::default();
    assert_eq!(s.feed(b"\x1b]0;title\x07"), vec![]);
    assert_eq!(s.feed(b"\x1b]0;\x1b[31m\x07"), vec![Signal::Waiting]); // OSC cut short by ESC [
  }
}
