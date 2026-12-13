//! What a runner's tasks have otherwise than the config, told by file, with
//! the values of variables kept back unless asked for.

#![cfg(unix)]

mod common;
use common::TestRunner;

#[test]
fn tasks_diff_shows_what_the_config_lacks_until_it_has_it() {
  let runner = TestRunner::new("cd");
  let config = "tasks:\n  db: {cmd: [sleep, '60']}\n  old: {cmd: [old]}\n";
  runner.yaml(config);
  runner.start_runner();
  let same = "The tasks match the config.\n";
  assert_eq!(runner.ok(&["tasks-diff"]), same);

  runner.ok(&["rm", "old"]);
  runner.ok(&["spawn", "x/y", "--env", "PW=s3cret", "--", "sleep", "60"]);
  let diff = runner.ok(&["tasks-diff"]);
  assert!(diff.contains("dekit.yaml\n  - old\n"), "{diff}");
  assert!(diff.contains("Not in the config\n  + x/y\n"), "{diff}");
  for hidden in [
    &["tasks-diff"][..],
    &["tasks-diff", "--json"],
    &["ls", "--json"],
  ] {
    assert!(!runner.ok(hidden).contains("s3cret"), "{hidden:?}");
  }
  for shown in [
    &["tasks-diff", "--env"][..],
    &["tasks-diff", "--agent"],
    &["tasks-diff", "--json", "--env"],
    &["ls", "--json", "--env"],
  ] {
    assert!(runner.ok(shown).contains("s3cret"), "{shown:?}");
  }

  let cwd = runner.ok(&["tasks-diff", "--json"]);
  let cwd: serde_json::Value = serde_json::from_str(&cwd).unwrap();
  let keys = cwd["tasks"][1]["keys"].as_array().unwrap();
  let cwd = keys.iter().find(|key| key["key"] == "cwd").unwrap();
  runner.yaml(&format!(
    "tasks:\n  db: {{cmd: [sleep, '60']}}\n  \
     x/y: {{cmd: [sleep, '60'], cwd: {}, env: {{PW: s3cret}}}}\n",
    cwd["here"]
  ));
  runner.ok(&["reload", "--yes"]);
  assert_eq!(runner.ok(&["tasks-diff"]), same);
  runner.stop();
}

#[test]
fn a_tasks_dump_put_in_the_config_is_what_runs() {
  let runner = TestRunner::new("cu");
  runner.yaml(
    "defaults: {env: {A: a}}\ntasks:\n  db: {cmd: [sleep, '60']}\n  \
     web/api: {cmd: [sleep, '61'], deps: [db], env: {PW: s3cret}}\n",
  );
  runner.start_runner();
  runner.ok(&["spawn", "x/y", "--tag", "t", "--", "sleep", "60"]);
  assert!(!runner.ok(&["tasks-dump"]).contains("s3cret"));
  let part = runner.ok(&["tasks-dump", "web/**", "--env"]);
  assert!(part.contains("  web/api:\n"), "{part}");
  assert!(part.contains("      PW: s3cret\n"), "{part}");
  assert!(!part.contains("  db:\n"), "{part}");
  assert!(!runner.run(&["tasks-dump", "nope"]).status.success());

  let dump = runner.ok(&["tasks-dump", "--env"]);
  runner.yaml(&dump);
  runner.ok(&["reload", "--yes"]);
  let same = "The tasks match the config.\n";
  assert_eq!(runner.ok(&["tasks-diff"]), same);
  assert_eq!(runner.ok(&["tasks-dump", "--env"]), dump);
  runner.stop();
}
