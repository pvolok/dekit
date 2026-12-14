//! `dekit down` stops the runner, which saves its tasks and screens. The
//! next runner start brings them back idle with the current config's
//! commands and starts nothing; `dekit up` starts the ones that were
//! started and the autostart set. A task that is not started keeps its
//! saved screen; a start resets the screen as every start does.

#![cfg(unix)]

mod common;

use std::time::{Duration, Instant};

use common::{DEKIT, TestRunner, stderr_of as stderr, task_line, wait_until};
use rustix::process::{Pid, Signal, kill_process};

impl TestRunner {
  fn saved_files(&self) -> Vec<String> {
    std::fs::read_dir(self.data_dir().join("saved"))
      .into_iter()
      .flatten()
      .filter_map(|entry| entry.ok())
      .map(|entry| entry.file_name().to_string_lossy().into_owned())
      .collect()
  }
}

#[test]
fn down_then_up_restores_the_tasks() {
  let runner = TestRunner::new("dn");
  runner.yaml(
    "tasks:\n  alpha:\n    cmd: [sh, -c, 'echo before; sleep 60']\n    autostart: true\n  \
     beta:\n    cmd: [sh, -c, 'echo beta; sleep 60']\n  \
     gamma:\n    cmd: [sh, -c, 'echo gamma; sleep 60']\n    autostart: true\n",
  );
  runner.ok(&["up"]);
  wait_until("alpha ready", || {
    task_line(&runner, "alpha").contains("ready")
  });
  // An autostart task stopped before the down: `up` starts it again.
  wait_until("gamma ready", || {
    task_line(&runner, "gamma").contains("ready")
  });
  runner.ok(&["stop", "gamma"]);
  wait_until("alpha output", || {
    runner.ok(&["screen", "alpha"]).contains("before")
  });
  // Started by hand: it was running, so it comes back running.
  runner.ok(&["start", "beta"]);
  wait_until("beta ready", || {
    task_line(&runner, "beta").contains("ready")
  });
  // An ad hoc task, stopped before the down: it comes back idle with
  // its screen.
  runner.ok(&["spawn", "adhoc", "--", "sh", "-c", "echo adhoc; sleep 60"]);
  wait_until("adhoc output", || {
    runner.ok(&["screen", "adhoc"]).contains("adhoc")
  });
  runner.ok(&["stop", "adhoc"]);
  wait_until("adhoc stopped", || {
    !task_line(&runner, "adhoc").contains("ready")
  });

  let out = runner.run(&["down"]);
  assert!(out.status.success(), "down: {}", stderr(&out));
  assert!(
    String::from_utf8_lossy(&out.stdout).contains("Runner stopped"),
    "{out:?}"
  );
  let status: serde_json::Value =
    serde_json::from_str(&runner.ok(&["--json", "runner", "status"])).unwrap();
  assert_eq!(status["status"], "absent", "{status}");
  assert_eq!(runner.saved_files().len(), 1);
  // Already down: not an error.
  let again: serde_json::Value =
    serde_json::from_str(&runner.ok(&["--json", "down"])).unwrap();
  assert_eq!(again["stopped"], false, "{again}");

  // Edited while the runner was stopped: the tasks come back as they
  // were saved, and a reload takes the edit.
  runner.yaml(
    "tasks:\n  alpha:\n    cmd: [sh, -c, 'echo after; sleep 60']\n    autostart: true\n  \
     beta:\n    cmd: [sh, -c, 'echo beta; sleep 60']\n  \
     gamma:\n    cmd: [sh, -c, 'echo gamma; sleep 60']\n    autostart: true\n",
  );
  // A start by anything but `up` restores the tasks idle with their
  // screens and starts nothing.
  runner.start_runner();
  std::thread::sleep(Duration::from_millis(300));
  for task in ["alpha", "beta", "gamma", "adhoc"] {
    let line = task_line(&runner, task);
    assert!(line.contains("idle"), "{line}");
  }
  assert!(runner.ok(&["screen", "alpha"]).contains("before"));
  assert!(runner.ok(&["why", "beta"]).contains("`dekit up` starts it"));
  assert!(
    !runner
      .ok(&["why", "gamma"])
      .contains("`dekit up` starts it")
  );
  assert!(runner.saved_files().is_empty());
  // A live restart is the same session: it keeps what `up` will start.
  let out = runner.run(&["runner", "restart"]);
  assert!(out.status.success(), "restart: {}", stderr(&out));

  runner.ok(&["up"]);
  wait_until("alpha ready again", || {
    task_line(&runner, "alpha").contains("ready")
  });
  let plan = runner.ok(&["reload"]);
  assert!(plan.contains("~ alpha  cmd"), "{plan}");
  assert!(!runner.ok(&["screen", "alpha"]).contains("after"));
  runner.ok(&["reload", "--yes"]);
  assert!(runner.ok(&["reload"]).contains("Nothing new"));
  runner.ok(&["restart", "alpha"]);
  wait_until("alpha new output", || {
    runner.ok(&["screen", "alpha"]).contains("after")
  });
  wait_until("beta ready again", || {
    task_line(&runner, "beta").contains("ready")
  });
  wait_until("gamma ready again", || {
    task_line(&runner, "gamma").contains("ready")
  });
  let adhoc = task_line(&runner, "adhoc");
  assert!(adhoc.contains("idle"), "{adhoc}");
  assert!(runner.ok(&["screen", "adhoc"]).contains("adhoc"));
  // The restore happens once: stopped now, beta stays stopped.
  runner.ok(&["stop", "beta"]);
  wait_until("beta stopped", || {
    task_line(&runner, "beta").contains("idle")
  });
  runner.ok(&["up"]);
  std::thread::sleep(Duration::from_millis(300));
  let beta = task_line(&runner, "beta");
  assert!(beta.contains("idle"), "{beta}");

  runner.stop();
}

const YAML: &str = "tasks:\n  alpha:\n    cmd: [sh, -c, 'echo alpha; sleep 60']\n    autostart: true\n  \
   beta:\n    cmd: [sh, -c, 'echo beta; sleep 60']\n";

#[test]
fn runner_stop_does_not_save() {
  let runner = TestRunner::new("rs");
  runner.yaml(YAML);
  runner.ok(&["up"]);
  runner.ok(&["start", "beta"]);
  runner.ok(&["spawn", "adhoc", "--", "sh", "-c", "sleep 60"]);
  wait_until("beta ready", || {
    task_line(&runner, "beta").contains("ready")
  });

  let out = runner.ok(&["runner", "stop"]);
  assert!(out.contains("not saved"), "{out}");
  assert!(runner.saved_files().is_empty());

  // Fresh from dekit.yaml: no ad hoc task, and beta is not started.
  runner.ok(&["up"]);
  wait_until("alpha ready", || {
    task_line(&runner, "alpha").contains("ready")
  });
  assert_eq!(task_line(&runner, "adhoc"), "");
  let beta = task_line(&runner, "beta");
  assert!(beta.contains("idle"), "{beta}");

  runner.stop();
}

#[test]
fn runner_stop_removes_the_save_of_a_stopped_runner() {
  let runner = TestRunner::new("rr");
  runner.yaml(YAML);
  runner.ok(&["up"]);
  runner.ok(&["spawn", "adhoc", "--", "sh", "-c", "sleep 60"]);

  // `down` takes the runner as an argument too.
  let out = std::process::Command::new(DEKIT)
    .args(["down", runner.work.path.to_str().unwrap()])
    .current_dir(&runner.runtime.path)
    .env("XDG_RUNTIME_DIR", runner.runtime.path.join("run"))
    .env("XDG_CONFIG_HOME", runner.runtime.path.join("config"))
    .env("XDG_DATA_HOME", runner.runtime.path.join("data"))
    .output()
    .unwrap();
  assert!(out.status.success(), "down: {}", stderr(&out));
  assert_eq!(runner.saved_files().len(), 1);

  let removed: serde_json::Value =
    serde_json::from_str(&runner.ok(&["--json", "runner", "stop"])).unwrap();
  assert_eq!(removed["stopped"], false, "{removed}");
  assert_eq!(removed["removed_saved"], true, "{removed}");
  assert!(runner.saved_files().is_empty());
  // Nothing left to stop or remove.
  assert!(!runner.run(&["runner", "stop"]).status.success());

  runner.ok(&["up"]);
  wait_until("alpha ready", || {
    task_line(&runner, "alpha").contains("ready")
  });
  assert_eq!(task_line(&runner, "adhoc"), "");

  runner.stop();
}

fn shutdown_during_stall(runner: &TestRunner, args: &[&str]) {
  let status: serde_json::Value =
    serde_json::from_str(&runner.ok(&["--json", "runner", "status"])).unwrap();
  let pid = Pid::from_raw(status["pid"].as_i64().unwrap() as i32).unwrap();
  kill_process(pid, Signal::STOP).unwrap();
  let resume = scopeguard::guard(pid, |pid| {
    let _ = kill_process(pid, Signal::CONT);
  });

  // Keep the runner paused past the old 2s timeout for the quit RPC.
  let started = Instant::now();
  let child = runner.spawn(args);
  std::thread::sleep(Duration::from_millis(2500));
  drop(resume);

  let out = child.wait_with_output().unwrap();
  let elapsed = started.elapsed();
  let err = stderr(&out);
  assert!(out.status.success(), "{args:?} failed: {err}");
  assert!(!err.contains("killed pid"), "{args:?} force-killed: {err}");
  assert!(
    elapsed < Duration::from_secs(15),
    "{args:?} took {elapsed:?}: {err}"
  );
  let status: serde_json::Value =
    serde_json::from_str(&runner.ok(&["--json", "runner", "status"])).unwrap();
  assert_eq!(status["status"], "absent", "{status}");
}

#[test]
fn runner_stop_survives_a_stall() {
  let runner = TestRunner::new("st");
  runner.yaml(YAML);
  runner.ok(&["up"]);
  wait_until("alpha ready", || {
    task_line(&runner, "alpha").contains("ready")
  });

  shutdown_during_stall(&runner, &["runner", "stop"]);
  assert!(runner.saved_files().is_empty());
}

#[test]
fn down_survives_a_stall_and_saves() {
  let runner = TestRunner::new("ds");
  runner.yaml(YAML);
  runner.ok(&["up"]);
  wait_until("alpha output", || {
    runner.ok(&["screen", "alpha"]).contains("alpha")
  });

  shutdown_during_stall(&runner, &["down"]);
  assert_eq!(runner.saved_files().len(), 1);
}
