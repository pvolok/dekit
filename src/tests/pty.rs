//! `pty: false`: the task writes to pipes. Its log holds exactly the bytes
//! it wrote, and its screen still shows them line by line.

#![cfg(unix)]

mod common;
use common::{TestRunner, task_line, wait_until};

#[test]
fn a_task_without_a_pty_logs_its_own_bytes() {
  let runner = TestRunner::new("np");
  runner.yaml(
    "tasks:\n  api:\n    type: job\n    pty: false\n    \
     cmd: [sh, -c, 'if [ -t 1 ]; then echo tty; else echo no-tty; fi; \
     printf \"\\033[32mgreen\\033[0m\\n\"; echo err >&2']\n    \
     log: {file: api.log}\n",
  );
  runner.start_runner();
  runner.ok(&["start", "api"]);
  wait_until("api done", || task_line(&runner, "api").contains("done"));

  let log = std::fs::read(runner.work.path.join("api.log")).unwrap();
  assert_eq!(
    String::from_utf8_lossy(&log),
    "no-tty\n\x1b[32mgreen\x1b[0m\nerr\n",
    "the log is the program's bytes, no terminal in between"
  );
  // The screen got its `\r`s: every line starts in the first column.
  let screen = strip_csi(&runner.ok(&["screen", "api"]));
  for line in ["no-tty", "green", "err"] {
    assert!(
      screen.lines().any(|l| l == line),
      "{line:?} not alone on its line:\n{screen}"
    );
  }

  runner.stop();
}

/// The screen as text: `dekit screen` prints its colours as CSI sequences.
fn strip_csi(text: &str) -> String {
  let mut out = String::new();
  let mut chars = text.chars();
  while let Some(c) = chars.next() {
    if c == '\x1b' && chars.clone().next() == Some('[') {
      chars.next();
      for c in chars.by_ref() {
        if ('@'..='~').contains(&c) {
          break;
        }
      }
    } else {
      out.push(c);
    }
  }
  out
}
