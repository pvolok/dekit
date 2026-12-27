//! `dekit down` stops the runner, which saves its tasks and screens. The
//! next runner start brings them back idle with the current config's
//! commands and starts nothing; `dekit up` starts the ones that were
//! started and the autostart set. A task that is not started keeps its
//! saved screen; a start resets the screen as every start does.

#![cfg(unix)]

mod common;

use std::time::{Duration, Instant};

use common::{
  DEKIT, TestRunner, TmpDir, stderr_of as stderr, task_line, wait_until,
};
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

/// A save names no descriptor of the runner that wrote it: the next one
/// binds the task a socket of its own.
#[test]
fn an_sd_notify_task_comes_back() {
  // The socket's path has to fit in a socket address.
  let path = format!("/tmp/dk-sdn-{}", std::process::id()).into();
  let runner = TestRunner {
    work: TmpDir::new("sdnw"),
    runtime: TmpDir { path },
  };
  runner.yaml(
    "tasks:\n  told:\n    cmd: [sleep, '60']\n    ready: {sd_notify: true}\n    \
     autostart: true\n",
  );
  for _ in 0..2 {
    runner.ok(&["up"]);
    wait_until("told runs", || {
      task_line(&runner, "told").contains("running")
    });
    runner.ok(&["down"]);
  }
}

/// A runner that never came up leaves the next start what it had: the
/// config, or what the last quit saved.
#[test]
fn a_failed_start_saves_nothing() {
  let runner = TestRunner::new("dfail");
  let broken = "tasks:\n  a: {cmd: [sleep, '60'], deps: [zz]}\n";
  runner.yaml(broken);
  assert!(!runner.run(&["up"]).status.success());
  runner.yaml("tasks:\n  a: {cmd: [sleep, '60']}\n");
  runner.ok(&["up"]);
  assert!(!task_line(&runner, "a").is_empty());

  runner.ok(&["spawn", "mine", "--", "sleep", "60"]);
  runner.ok(&["down"]);
  let on_init = "on_init: {command: add, target: a, spec: {cmd: x}}\n";
  runner.yaml(&format!("{on_init}tasks:\n  a: {{cmd: [sleep, '60']}}\n"));
  assert!(!runner.run(&["up"]).status.success());
  runner.yaml("tasks:\n  a: {cmd: [sleep, '60']}\n");
  runner.ok(&["up"]);
  assert!(!task_line(&runner, "mine").is_empty());

  // The last thing that can fail: the runner's record cannot be written.
  runner.ok(&["down"]);
  let records = || {
    let files =
      std::fs::read_dir(runner.runtime.path.join("run/dekit")).unwrap();
    let files = files.map(|file| file.unwrap().path());
    files.filter(|path| path.extension().is_some_and(|ext| ext == "json"))
  };
  runner.ok(&["up"]);
  let record = records().next().expect("a running runner's record");
  runner.ok(&["down"]);
  std::fs::create_dir(&record).unwrap();
  assert!(!runner.run(&["up"]).status.success());
  std::fs::remove_dir(&record).unwrap();
  runner.ok(&["up"]);
  assert!(!task_line(&runner, "mine").is_empty());
}

/// A save this dekit can't read is put aside once the runner is up, and
/// the runner's own save does not touch it. A start that fails leaves it,
/// so that the next one tells of it.
#[test]
fn an_unreadable_save_is_put_aside() {
  let runner = TestRunner::new("dold");
  runner.yaml("tasks:\n  a: {cmd: [sleep, '60']}\n");
  runner.ok(&["up"]);
  runner.ok(&["down"]);
  let [save] = &runner.saved_files()[..] else {
    panic!("one save");
  };
  let saved = runner.data_dir().join("saved");
  std::fs::write(saved.join(save), "not a save").unwrap();

  runner.yaml("tasks:\n  a: {cmd: [sleep, '60'], deps: [zz]}\n");
  assert!(!runner.run(&["up"]).status.success());
  assert_eq!(runner.saved_files(), [save.as_str()]);
  runner.yaml("tasks:\n  a: {cmd: [sleep, '60']}\n");

  let started: serde_json::Value =
    serde_json::from_str(&runner.ok(&["--json", "runner", "start"])).unwrap();
  let warning = started["warnings"][0].as_str().unwrap();
  assert!(warning.contains("can't read the saved tasks"), "{warning}");
  let aside = format!("{save}.old");
  wait_until("the old save to go", || {
    runner.saved_files() == [aside.as_str()]
  });
  runner.ok(&["down"]);
  assert_eq!(runner.saved_files().len(), 2);
  let kept = std::fs::read_to_string(saved.join(aside)).unwrap();
  assert_eq!(kept, "not a save");
}

/// What tasks print as they are stopped is in their logs once the runner
/// is gone.
#[test]
fn down_leaves_the_logs_whole() {
  let runner = TestRunner::new("dlogs");
  let script = "last() { seq 3000; exit; }\ntrap last TERM\necho up\n\
    while :; do sleep 0.1; done\n";
  std::fs::write(runner.work.path.join("t.sh"), script).unwrap();
  let mut yaml = "tasks:\n".to_string();
  for i in 0..5 {
    yaml += &format!(
      "  t{i}: {{cmd: [sh, t.sh], autostart: true, ready: {{log: up}}, \
       log: {{file: t{i}.log}}}}\n"
    );
  }
  runner.yaml(&yaml);
  runner.ok(&["up", "--wait"]);
  runner.ok(&["down"]);
  for i in 0..5 {
    let path = runner.work.path.join(format!("t{i}.log"));
    let log = std::fs::read_to_string(path).unwrap();
    assert_eq!(log.lines().last(), Some("3000"), "t{i}");
  }
}

/// A stop reaches a program however soon after its start it comes: the
/// child may not lead its process group yet.
#[tokio::test]
async fn a_stop_right_after_a_start_is_not_lost() {
  use lib::protocol::{CtlMsg, Request};

  let runner = TestRunner::new("dsoon");
  let mut yaml = "tasks:\n".to_string();
  for i in 0..12 {
    yaml += &format!("  t{i}: {{cmd: [sleep, '60']}}\n");
  }
  runner.yaml(&yaml);
  runner.start_runner();
  let (mut sender, mut receiver) = common::connect(&runner).await;
  for (i, verb) in ["stop", "kill"].repeat(6).into_iter().enumerate() {
    // One request, so that the two are carried out in this order.
    let commands = serde_json::json!([
      {"command": "start", "target": "**"},
      {"command": verb, "target": "**"},
    ]);
    let request = Request {
      id: i as u64 + 1,
      method: "command".to_string(),
      params: serde_json::json!({"command": "batch", "commands": commands}),
    };
    sender.send_ctl(CtlMsg::Request(request)).await.unwrap();
    match receiver.recv_ctl().await.unwrap() {
      CtlMsg::Response(response) => assert!(response.error.is_none()),
      msg => panic!("expected a response, got {msg:?}"),
    }
    let stopped = Instant::now();
    wait_until(verb, || {
      let tasks: serde_json::Value =
        serde_json::from_str(&runner.ok(&["ls", "--json"])).unwrap();
      let tasks = tasks["tasks"].as_array().unwrap();
      assert_eq!(tasks.len(), 12);
      // Each was started, and has ended.
      let ended = |task: &serde_json::Value| {
        task["state"] == "idle" && task["last"]["run"] == i + 1
      };
      tasks.iter().all(ended)
    });
    assert!(stopped.elapsed().as_secs() < 5, "{verb} was lost");
  }
}

/// A second quit waits for nothing, and leaves nothing behind either: not
/// what a program that is gone already left running.
#[tokio::test]
async fn a_second_quit_kills_what_is_left() {
  use lib::protocol::{CtlMsg, Request};

  let runner = TestRunner::new("dtwo");
  let script = "trap '' HUP TERM\n(while :; do sleep 1; done) &\n\
    echo $! > left\ntrap - TERM\nexec sleep 100\n";
  std::fs::write(runner.work.path.join("t.sh"), script).unwrap();
  runner.yaml("tasks:\n  a: {cmd: [sh, t.sh], pty: false, autostart: true}\n");
  runner.ok(&["up"]);
  let left = || {
    let pid = std::fs::read_to_string(runner.work.path.join("left"));
    pid.ok().and_then(|pid| pid.trim().parse::<i32>().ok())
  };
  wait_until("the program", || left().is_some());
  let left = left().unwrap();
  let runs = || unsafe { libc::kill(left, 0) == 0 };
  let _left = scopeguard::guard((), |()| {
    if runs() {
      unsafe { libc::kill(left, libc::SIGKILL) };
    }
  });

  // The runner takes no new client once it quits.
  let (mut sender, _receiver) = common::connect(&runner).await;
  let mut quit = async |id| {
    let request = Request {
      id,
      method: "command".to_string(),
      params: serde_json::json!({"command": "quit"}),
    };
    sender.send_ctl(CtlMsg::Request(request)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1000)).await;
  };
  quit(1).await;
  assert!(runs(), "it ignores the stop");
  quit(2).await;
  wait_until("the rest to end", || !runs());
}

/// A project's folder can be deleted under its runner, which is still
/// told by it, here through a symlink, until it stops.
#[test]
fn down_stops_a_runner_whose_folder_is_gone() {
  let runner = TestRunner::new("dg");
  let (real, link) =
    (runner.work.path.join("real"), runner.work.path.join("link"));
  std::fs::create_dir_all(real.join("project")).unwrap();
  std::os::unix::fs::symlink(&real, &link).unwrap();
  let project = link.join("project");
  let run = |args: &[&str]| {
    let out = runner.raw_cmd().args(args).arg(&project).output();
    out.unwrap()
  };
  std::fs::write(
    project.join("dekit.yaml"),
    "tasks: {alpha: {cmd: [sleep, '600'], autostart: true}}\n",
  )
  .unwrap();
  let up = run(&["up"]);
  assert!(up.status.success(), "{}", stderr(&up));
  std::fs::remove_dir_all(real.join("project")).unwrap();

  let status = run(&["--json", "runner", "status"]);
  let status: serde_json::Value =
    serde_json::from_slice(&status.stdout).unwrap();
  assert_eq!(status["status"], "running", "{status}");
  let down = run(&["--json", "down"]);
  let down: serde_json::Value = serde_json::from_slice(&down.stdout).unwrap();
  assert_eq!(down["stopped"], true, "{down}");
  // It is no runner's folder any more.
  let again = run(&["down"]);
  assert!(stderr(&again).contains("invalid runner root"), "{again:?}");
}
