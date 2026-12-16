//! End-to-end tests for CLI polish: color controls, consistent output
//! formatting, `--json` parity, help/error ergonomics, typo suggestions, and
//! static + dynamic shell completions.

#![cfg(unix)]

mod common;
use common::{DEKIT, TestRunner, stderr_of};

#[test]
fn color_flags_and_no_color_control_ansi_output() {
  let runner = TestRunner::new("cp1");
  runner.yaml(
    "tasks:\n  db:\n    cmd: [sleep, '60']\n  services/api:\n    cmd: [sleep, '60']\n",
  );
  runner.start_runner();

  // Piped output is plain by default (no ANSI escapes).
  let plain = runner.ok(&["ls"]);
  assert!(!plain.contains('\x1b'), "{plain:?}");
  // Columns are aligned with spaces rather than raw tabs.
  assert!(!plain.contains('\t'), "{plain:?}");
  assert!(plain.contains("db            idle"), "{plain:?}");
  assert!(plain.contains("services/api  idle"), "{plain:?}");

  // `--color=always` forces ANSI even when piped.
  let colored = runner.ok(&["--color=always", "ls"]);
  assert!(colored.contains("\x1b["), "{colored:?}");

  // `--color=never` suppresses ANSI even with CLICOLOR_FORCE=1.
  let out = runner
    .cmd(&["--color=never", "ls"])
    .env("CLICOLOR_FORCE", "1")
    .output()
    .unwrap();
  assert!(out.status.success(), "{}", stderr_of(&out));
  let text = String::from_utf8_lossy(&out.stdout);
  assert!(!text.contains('\x1b'), "{text:?}");

  // `NO_COLOR=1` suppresses ANSI in auto mode even if CLICOLOR_FORCE=1 is set.
  let out = runner
    .cmd(&["ls"])
    .env("NO_COLOR", "1")
    .env("CLICOLOR_FORCE", "1")
    .output()
    .unwrap();
  assert!(out.status.success(), "{}", stderr_of(&out));
  let text = String::from_utf8_lossy(&out.stdout);
  assert!(!text.contains('\x1b'), "{text:?}");

  // A blank final row counts even when ANSI styles are stripped.
  runner.ok(&["start", "db", "--wait"]);
  let screen = runner.ok(&["--color=never", "screen", "db"]);
  let colored = runner.ok(&["--color=always", "screen", "db"]);
  assert_eq!(screen.lines().count(), colored.lines().count());

  runner.stop();
}

#[test]
fn json_parity_across_commands_and_errors() {
  let runner = TestRunner::new("cp2");
  runner.yaml("tasks:\n  api:\n    cmd: [sleep, '60']\n");

  let started: serde_json::Value =
    serde_json::from_str(&runner.ok(&["--json", "runner", "start"])).unwrap();
  assert_eq!(started["started"], true, "{started}");
  assert_eq!(started["already_running"], false, "{started}");
  assert!(started["pid"].is_u64(), "{started}");

  let again: serde_json::Value =
    serde_json::from_str(&runner.ok(&["--json", "runner", "start"])).unwrap();
  assert_eq!(again["started"], false, "{again}");
  assert_eq!(again["already_running"], true, "{again}");

  let cleaned: serde_json::Value =
    serde_json::from_str(&runner.ok(&["--json", "runner", "clean"])).unwrap();
  assert!(cleaned["removed"].is_u64(), "{cleaned}");

  let set_def: serde_json::Value = serde_json::from_str(&runner.ok(&[
    "--json",
    "kernel",
    "set-default",
    DEKIT,
  ]))
  .unwrap();
  assert!(set_def["default"].is_string(), "{set_def}");
  let default_kernel = runner.data_dir().join("default-kernel");
  assert!(default_kernel.is_file());

  let cleared: serde_json::Value =
    serde_json::from_str(&runner.ok(&["--json", "kernel", "clear-default"]))
      .unwrap();
  assert_eq!(cleared["cleared"], true, "{cleared}");
  assert!(!default_kernel.exists());

  // Structured JSON errors on stderr when `--json` is passed.
  let err_out = runner.run(&["--json", "why", "apii"]);
  assert_eq!(err_out.status.code(), Some(1));
  assert!(err_out.stdout.is_empty(), "{:?}", err_out.stdout);
  let err_json: serde_json::Value =
    serde_json::from_str(&stderr_of(&err_out)).unwrap();
  assert!(
    err_json["error"].as_str().unwrap().contains("apii"),
    "{err_json}"
  );
  assert_eq!(err_json["code"], "no_match", "{err_json}");
  assert!(
    err_json["hints"]
      .as_array()
      .unwrap()
      .iter()
      .any(|h| h.as_str().unwrap().contains("`api`")),
    "{err_json}"
  );

  runner.stop();
}

#[test]
fn typo_suggestions_and_help_ergonomics() {
  let runner = TestRunner::new("cp3");
  runner.yaml(
    "tasks:\n  services/api:\n    cmd: [sleep, '60']\n    tags: [backend]\n  services/web:\n    cmd: [sleep, '60']\n",
  );
  runner.start_runner();

  // Unknown top-level command suggests the closest subcommand.
  let out = runner.run(&["statr"]);
  assert_eq!(out.status.code(), Some(2));
  let err = stderr_of(&out);
  assert!(err.contains("error: unknown command `statr`"), "{err}");
  assert!(err.contains("hint: did you mean `start`?"), "{err}");

  // Unsupported file path gives a file-oriented message instead of command typo.
  let out = runner.run(&["script.py"]);
  assert_eq!(out.status.code(), Some(2));
  let err = stderr_of(&out);
  assert!(err.contains("error: unsupported file `script.py`"), "{err}");

  // Bare subcommand groups print formatted subcommand help.
  for group in ["runner", "project", "kernel"] {
    let out = runner.run(&[group]);
    let combined = format!(
      "{}{}",
      String::from_utf8_lossy(&out.stdout),
      stderr_of(&out)
    );
    assert!(combined.contains("Usage:"), "{group}: {combined}");
    assert!(combined.contains("Commands:"), "{group}: {combined}");
  }

  // Subcommand `--help` points to `dekit help <cmd>`.
  let help = runner.ok(&["ls", "--help"]);
  assert!(
    help.contains("Run `dekit help ls` for full documentation and examples."),
    "{help}"
  );

  // Target typo suggestions on `why` (last segment match & edit distance).
  let out = runner.run(&["why", "api"]);
  assert_eq!(out.status.code(), Some(1));
  let err = stderr_of(&out);
  assert!(err.contains("hint: did you mean `services/api`?"), "{err}");

  // Target typo suggestions on `logs` for a misspelled `+tag`.
  let out = runner.run(&["logs", "+backnd"]);
  assert_eq!(out.status.code(), Some(1));
  let err = stderr_of(&out);
  assert!(err.contains("hint: did you mean `+backend`?"), "{err}");

  // Zero-match verb (`start`) emits a `did you mean` hint on stderr.
  let out = runner.run(&["start", "web"]);
  assert!(out.status.success(), "{}", stderr_of(&out));
  let err = stderr_of(&out);
  assert!(err.contains("hint: did you mean `services/web`?"), "{err}");

  runner.stop();
}

fn complete(runner: &TestRunner, prev: &[&str], current: &str) -> String {
  let mut cmd = runner.raw_cmd();
  cmd
    .current_dir(&runner.runtime.path)
    .env_remove("DEKIT_RUNNER_ROOT")
    .env_remove("DEKIT_RUNNER_KIND")
    .arg("__complete")
    .arg(prev.len().to_string())
    .args(prev);
  // Some shells drop an empty current word.
  if !current.is_empty() {
    cmd.arg(current);
  }
  let out = cmd.output().unwrap();
  assert!(out.status.success(), "{}", stderr_of(&out));
  String::from_utf8(out.stdout).unwrap()
}

#[test]
fn static_and_dynamic_completions() {
  let runner = TestRunner::new("cp4");
  runner.yaml(
    "tasks:\n  services/api:\n    cmd: [sleep, '60']\n    tags: [backend]\n  services/web:\n    cmd: [sleep, '60']\n    tags: [frontend]\n",
  );
  runner.start_runner();

  // Shell completion scripts emit cleanly for all supported shells.
  for (shell, marker) in [
    ("bash", "_dekit_completions"),
    ("zsh", "#compdef dekit"),
    ("fish", "__dekit_complete"),
    ("powershell", "Register-ArgumentCompleter"),
  ] {
    let script = runner.ok(&["completions", shell]);
    assert!(script.contains(marker), "{shell}: {script}");
  }

  let root = runner.work.path.to_str().unwrap();
  let text = complete(&runner, &["-C", root, "restart"], "");
  assert!(text.contains("services/api\tidle"), "{text}");
  assert!(text.contains("services/web\tidle"), "{text}");
  assert!(text.contains("services/**\tfolder tasks"), "{text}");
  assert!(text.contains("+backend\ttag"), "{text}");
  assert!(text.contains("+frontend\ttag"), "{text}");
  assert!(!text.contains("+dynamic"), "{text}");

  // The working directory has no project. Each log target must still
  // name the same runner, including targets after the first one.
  let api = format!("{root}::services/api");
  let text = complete(&runner, &["logs", &api], "");
  assert!(text.contains(&format!("{root}::services/web\t")), "{text}");
  let text = complete(&runner, &["logs", &api], "services/w");
  assert_eq!(text, format!("{root}::services/web\tidle\n"));

  runner.stop();
}

#[test]
fn completions_and_hints_use_the_selected_space_and_effective_tags() {
  let runner = TestRunner::new("cp5");
  runner.yaml("tasks:\n  api:\n    cmd: [sleep, '60']\n    autostart: true\n");
  runner.start_runner();
  runner.ok(&[
    "spawn",
    "@workers/jobs/build",
    "--tag",
    "ci",
    "--",
    "sleep",
    "60",
  ]);
  let root = runner.work.path.to_str().unwrap();
  let args = ["-C", root, "restart"];
  let text = complete(&runner, &args, "+");
  assert!(text.contains("+autostart\ttag"), "{text}");
  assert!(!text.contains("+dynamic"), "{text}");

  for space in ["@workers/", "@*/"] {
    let text = complete(&runner, &args, space);
    for value in ["jobs/build", "jobs/**", "+ci", "+dynamic"] {
      assert!(text.contains(&format!("{space}{value}\t")), "{text}");
    }
  }
  let text = complete(&runner, &args, "@workers/+");
  assert!(!text.contains("autostart"), "{text}");
  let err = stderr_of(&runner.run(&["logs", "@workers/+dynami"]));
  assert!(err.contains("`@workers/+dynamic`"), "{err}");
  let deps = complete(
    &runner,
    &["-C", root, "spawn", "test", "--dep"],
    "@workers/",
  );
  assert_eq!(deps.split_whitespace().next(), Some("@workers/jobs/build"));
  assert_eq!(deps.lines().count(), 1);
  runner.ok(&["spawn", "adhoc", "--", "sleep", "60"]);
  let tags = complete(&runner, &["-C", root, "spawn", "test", "--tag"], "");
  assert!(tags.is_empty(), "{tags}");

  runner.stop();
}
