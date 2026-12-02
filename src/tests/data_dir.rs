//! `DEKIT_DATA_DIR` names dekit's data dir in place of the one under
//! `XDG_DATA_HOME` or `LOCALAPPDATA`.

#![cfg(unix)]

mod common;
use common::{TestRunner, stderr_of, task_line, wait_until};

#[test]
fn down_saves_into_the_named_data_dir() {
  let runner = TestRunner::new("dd");
  let data = runner.runtime.path.join("named");
  let run = |args: &[&str]| {
    let out = runner
      .cmd(args)
      .env("DEKIT_DATA_DIR", &data)
      .output()
      .unwrap();
    assert!(out.status.success(), "{args:?}: {}", stderr_of(&out));
  };
  runner.yaml(
    "tasks:\n  api:\n    cmd: [sh, -c, 'sleep 60']\n    autostart: true\n",
  );
  run(&["up"]);
  wait_until("api ready", || task_line(&runner, "api").contains("ready"));
  run(&["down"]);

  let saved = std::fs::read_dir(data.join("saved")).unwrap().count();
  assert_eq!(saved, 1, "the runner saved into DEKIT_DATA_DIR");
  assert!(
    !runner.data_dir().join("saved").exists(),
    "and not into XDG_DATA_HOME"
  );
}

#[test]
fn a_relative_data_dir_is_refused() {
  let runner = TestRunner::new("ddrel");
  runner.yaml("tasks:\n  api:\n    cmd: [sh, -c, 'sleep 60']\n");
  let out = runner
    .cmd(&["runner", "start"])
    .env("DEKIT_DATA_DIR", "relative/data")
    .output()
    .unwrap();
  let err = stderr_of(&out);
  assert!(!out.status.success(), "started: {err}");
  assert!(
    err.contains("DEKIT_DATA_DIR must be an absolute path: relative/data"),
    "{err}"
  );
}
