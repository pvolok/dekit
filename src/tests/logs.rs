//! `dekit logs`: the lines tasks printed, merged, and followed with `-f`.

#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::sync::mpsc;
use std::time::Duration;

mod common;
use common::{TestRunner, stderr_of, wait_until};

const TASKS: &str = r#"tasks:
  web:
    cmd: [sh, -c, 'echo web one; echo web two; sleep 60']
    autostart: true
  job:
    cmd: [sh, -c, 'echo working; exit 3']
    type: job
  bar:
    cmd: [printf, "frame 1\\rframe 2\\r\\033[Kdone\\nhalf a line"]
    type: job
"#;

fn logs(runner: &TestRunner, args: &[&str]) -> String {
  runner.ok(&[&["logs"], args].concat())
}

/// Up, once web has printed its lines: ready only says it started.
fn up(runner: &TestRunner) {
  runner.ok(&["up", "--wait"]);
  wait_until("web's lines", || logs(runner, &["web"]).contains("web two"));
}

#[test]
fn logs_merge_the_tasks_lines_after_their_names() {
  let runner = TestRunner::new("lm");
  runner.yaml(TASKS);
  up(&runner);
  runner.ok(&["start", "job"]);
  runner.ok(&["start", "bar"]);
  wait_until("the job's exit", || {
    logs(&runner, &["job"]).contains("exited")
  });
  wait_until("bar's exit", || logs(&runner, &["bar"]).contains("exited"));

  let web = logs(&runner, &["web"]);
  assert_eq!(web, "web | --- started\nweb | web one\nweb | web two\n");

  // The real exit, after the last line; padded to the widest name.
  let job = logs(&runner, &["job", "web"]);
  assert!(
    job.contains("job | working\njob | --- exited (code 3)\n"),
    "{job}"
  );

  // A `\r` redraw is one line, as it ended; a last line with no newline
  // is logged at the exit.
  let bar = logs(&runner, &["bar", "--no-prefix"]);
  assert_eq!(bar, "--- started\ndone\nhalf a line\n--- exited (code 0)\n");

  let last = logs(&runner, &["-n", "2"]);
  assert_eq!(last.lines().count(), 2, "{last}");
  assert_eq!(logs(&runner, &["web", "--since", "1h"]), web);

  let out = runner.run(&["logs", "nope"]);
  assert_eq!(out.status.code(), Some(1));
  assert!(stderr_of(&out).contains("no task matches 'nope'"));
  runner.stop();
}

#[test]
fn json_is_one_record_per_line() {
  let runner = TestRunner::new("lj");
  runner.yaml(TASKS);
  up(&runner);
  let out = logs(&runner, &["--json", "web"]);
  let records: Vec<serde_json::Value> = out
    .lines()
    .map(|line| serde_json::from_str(line).unwrap())
    .collect();
  assert_eq!(records.len(), 3, "{out}");
  assert_eq!(records[0]["kind"], "started");
  assert_eq!(records[1]["kind"], "line");
  assert_eq!(records[1]["task"], "web");
  assert_eq!(records[1]["text"], "web one");
  assert!(records[1]["seq"].as_u64() > records[0]["seq"].as_u64());
  assert!(records[1]["time_ms"].is_u64());
  runner.stop();
}

/// `dekit logs` with `args`, and its stdout's lines as they come.
fn follow(
  runner: &TestRunner,
  args: &[&str],
) -> (std::process::Child, impl Fn() -> String) {
  let mut child = runner.spawn(&[&["logs", "-f"], args].concat());
  let stdout = child.stdout.take().unwrap();
  let (tx, rx) = mpsc::channel();
  std::thread::spawn(move || {
    for line in BufReader::new(stdout).lines() {
      if tx.send(line.unwrap()).is_err() {
        break;
      }
    }
  });
  let next = move || rx.recv_timeout(Duration::from_secs(10)).unwrap();
  (child, next)
}

#[test]
fn follow_goes_on_across_a_restart_until_ctrl_c() {
  let runner = TestRunner::new("lf");
  runner.yaml(TASKS);
  up(&runner);
  let (mut child, next) = follow(&runner, &["web", "-n", "1"]);
  assert_eq!(next(), "web | web two");

  runner.ok(&["restart", "web", "--wait"]);
  assert!(next().starts_with("web | --- exited"));
  assert_eq!(next(), "web | --- started");
  assert_eq!(next(), "web | web one");
  assert_eq!(next(), "web | web two");

  unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
  let status = child.wait().unwrap();
  assert!(status.success(), "{status}");
  runner.stop();
}

#[test]
fn follow_ends_with_an_error_when_the_runner_stops() {
  let runner = TestRunner::new("ls");
  runner.yaml(TASKS);
  up(&runner);
  let (child, next) = follow(&runner, &["web", "-n", "1"]);
  // The backlog is in: it follows.
  assert_eq!(next(), "web | web two");
  runner.stop();
  let out = child.wait_with_output().unwrap();
  assert_eq!(out.status.code(), Some(1));
  assert!(stderr_of(&out).contains("(quit)"), "{}", stderr_of(&out));
}

/// A run logs to the file its own definition names, or to none: not to the
/// one of the run before.
#[test]
fn a_log_taken_out_is_written_no_more() {
  let runner = TestRunner::new("lgout");
  let yaml = |log: &str| {
    let cmd = "[sh, -c, 'echo hello; sleep 60']";
    runner.yaml(&format!("tasks:\n  a:\n    cmd: {cmd}\n{log}"));
  };
  yaml("    log: {file: a.log}\n");
  runner.start_runner();
  runner.ok(&["start", "a"]);
  let file = runner.work.path.join("a.log");
  let logged = || std::fs::read_to_string(&file).unwrap_or_default();
  wait_until("the log", || logged().contains("hello"));
  yaml("");
  runner.ok(&["reload", "--yes"]);
  runner.ok(&["restart", "a"]);
  wait_until("the second run", || {
    logs(&runner, &["a"]).matches("hello").count() == 2
  });
  assert_eq!(logged().matches("hello").count(), 1);
}

/// Every start opens the log again: one removed or that could not be made
/// is there from the next run on.
#[test]
fn a_restart_opens_the_log_again() {
  let runner = TestRunner::new("lgre");
  runner.yaml(
    "tasks:\n  a:\n    cmd: [sh, -c, 'echo hello; sleep 60']\n    \
     log: {file: logs/a.log, mode: truncate}\n",
  );
  // A file where the log's directory has to go.
  let dir = runner.work.path.join("logs");
  std::fs::write(&dir, "").unwrap();
  runner.start_runner();
  runner.ok(&["start", "a"]);
  wait_until("the first run", || logs(&runner, &["a"]).contains("hello"));
  std::fs::remove_file(&dir).unwrap();
  let file = dir.join("a.log");
  let hellos = |count: usize| {
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    text.matches("hello").count() == count
  };
  runner.ok(&["restart", "a"]);
  wait_until("the log", || hellos(1));
  // Runs of one runner follow one another in it.
  runner.ok(&["restart", "a"]);
  wait_until("the next run's", || hellos(2));
  std::fs::remove_file(&file).unwrap();
  runner.ok(&["restart", "a"]);
  wait_until("the log made anew", || hellos(1));
}

/// A log that takes nothing holds up only what goes to it: a run that logs
/// elsewhere is free of it.
#[test]
fn a_stuck_log_is_left_behind() {
  let runner = TestRunner::new("lgst");
  let fifo = runner.work.path.join("pipe");
  let made = std::process::Command::new("mkfifo").arg(&fifo).status();
  assert!(made.unwrap().success());
  let yaml = |log: &str| {
    runner.yaml(&format!(
      "tasks:\n  a: {{cmd: [seq, '200000'], type: job, log: {{file: {log}}}}}\n"
    ));
  };
  yaml("pipe");
  runner.start_runner();
  runner.ok(&["start", "a"]);
  wait_until("the first run", || !logs(&runner, &["a"]).is_empty());
  yaml("real.log");
  runner.ok(&["reload", "--yes"]);
  // The program is gone soon, whatever its log does.
  let killed = std::time::Instant::now();
  runner.ok(&["kill", "--wait", "a"]);
  assert!(killed.elapsed() < Duration::from_secs(6));
  runner.ok(&["start", "a"]);
  let file = runner.work.path.join("real.log");
  wait_until("the log", || {
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    text.lines().last() == Some("200000")
  });
}

/// A log that was stuck as a run ended is the same log for the next run:
/// it goes on after the earlier ones, with `mode: truncate` too.
#[test]
fn a_log_that_was_stuck_keeps_the_earlier_runs() {
  let runner = TestRunner::new("lgtr");
  let dir = &runner.work.path;
  let pipe = dir.join("pipe");
  let made = std::process::Command::new("mkfifo").arg(&pipe).status();
  assert!(made.unwrap().success());
  // The log is a link: to a pipe nobody reads, then to a file.
  let link = dir.join("a.log");
  std::os::unix::fs::symlink(&pipe, &link).unwrap();
  runner.yaml(
    "tasks:\n  a: {cmd: [seq, '200000'], type: job, \
     log: {file: a.log, mode: truncate}}\n",
  );
  runner.start_runner();
  runner.ok(&["start", "a"]);
  wait_until("the first run", || !logs(&runner, &["a"]).is_empty());
  runner.ok(&["kill", "--wait", "a"]);

  let real = dir.join("real");
  std::fs::write(&real, "earlier\n").unwrap();
  std::fs::remove_file(&link).unwrap();
  std::os::unix::fs::symlink(&real, &link).unwrap();
  runner.ok(&["start", "a"]);
  // Reads what the first run left in the pipe, so the log goes on.
  let mut drain = std::process::Command::new("cat")
    .arg(&pipe)
    .stdout(std::process::Stdio::null())
    .spawn()
    .unwrap();
  wait_until("the second run", || {
    let text = std::fs::read_to_string(&real).unwrap_or_default();
    text.lines().last() == Some("200000")
  });
  let _ = drain.kill();
  let _ = drain.wait();
  let text = std::fs::read_to_string(&real).unwrap();
  assert!(text.starts_with("earlier\n"), "the log was truncated");
}

/// A program that waits for its stuck log gets to end by itself when it is
/// told to stop.
#[tokio::test]
async fn a_stuck_log_does_not_hold_up_a_stop() {
  let runner = TestRunner::new("lgsp");
  let dir = &runner.work.path;
  let made = std::process::Command::new("mkfifo")
    .arg(dir.join("pipe"))
    .status();
  assert!(made.unwrap().success());
  let line = "x".repeat(200);
  let script = format!(
    "end() {{ echo bye; touch ended; exit; }}\ntrap end TERM\n\
     while :; do echo {line}; done\n"
  );
  std::fs::write(dir.join("t.sh"), script).unwrap();
  runner.yaml("tasks:\n  a: {cmd: [sh, t.sh], log: {file: pipe}}\n");
  runner.start_runner();
  runner.ok(&["start", "a"]);
  // Until it says no more: the log is full.
  let count = || logs(&runner, &["-n", "1000000", "a"]).len();
  let mut last = 0;
  wait_until("the log to fill", || {
    std::thread::sleep(Duration::from_millis(300));
    let now = count();
    std::mem::replace(&mut last, now) == now && now > 0
  });
  // Also while somebody types.
  let (mut typing, _shown) = common::attach(&runner, "a").await;
  let mut stop = runner.spawn(&["stop", "--wait", "a"]);
  let stopped = tokio::time::timeout(Duration::from_secs(10), async {
    loop {
      tokio::time::sleep(Duration::from_millis(100)).await;
      match stop.try_wait().unwrap() {
        Some(status) => break status,
        None => common::send_key(&mut typing, "<x>").await,
      }
    }
  });
  assert!(stopped.await.expect("it is not stopped").success());
  assert!(dir.join("ended").exists());
}
