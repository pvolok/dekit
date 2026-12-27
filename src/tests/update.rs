//! `dekit update` end to end, offline: the real install script, a release
//! served from `file://` URLs, and a runner that records an older version.

#![cfg(unix)]

use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::Output;

mod common;
use common::{
  DEKIT, INSTALLER, TestRunner, stderr_of as stderr, wait_until, write_release,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A dekit installed by the script, with its own runner and a release to
/// update from.
struct Installed {
  runner: TestRunner,
  exe: PathBuf,
}

impl Installed {
  fn new(name: &str) -> Self {
    let runner = TestRunner::new(name);
    let exe = runner.own_dekit();
    let dekit = Installed { runner, exe };
    // As the script leaves it, but by a path that is not canonical.
    let receipt = dekit.runner.work.path.join("bin/../bin/dekit");
    std::fs::create_dir_all(dekit.receipt().parent().unwrap()).unwrap();
    std::fs::write(dekit.receipt(), format!("{}\n", receipt.display()))
      .unwrap();
    dekit
  }

  fn receipt(&self) -> PathBuf {
    self.runner.data_dir().join("install")
  }

  fn run(&self, args: &[&str]) -> Output {
    let mut cmd = self.runner.raw_cmd_of(&self.exe);
    cmd
      .arg("-C")
      .arg(&self.runner.work.path)
      .args(args)
      .env("DEKIT_INSTALL_URL", format!("file://{INSTALLER}"))
      .env(
        "DEKIT_RELEASES_URL",
        format!("file://{}", self.release().display()),
      );
    cmd.output().unwrap()
  }

  fn release(&self) -> PathBuf {
    self.runner.work.path.join("release")
  }

  /// Publishes this build as the latest release. `sums` replaces the real
  /// checksum.
  fn publish(&self, sums: Option<&str>) {
    write_release(&self.release().join("latest/download"), sums);
  }

  /// `runner status` as the installed dekit sees it.
  fn record(&self) -> serde_json::Value {
    let out = self.run(&["--json", "runner", "status"]);
    assert!(out.status.success(), "{}", stderr(&out));
    serde_json::from_str(&stdout(&out)).unwrap()
  }

  /// Rewrites the published record to say the runner runs an old dekit.
  fn record_old_version(&self) {
    let file = std::fs::read_dir(self.runner.runtime_dir())
      .unwrap()
      .map(|entry| entry.unwrap().path())
      .find(|path| path.extension().is_some_and(|ext| ext == "json"))
      .expect("a runner record");
    let mut record: serde_json::Value =
      serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    record["version"] = "0.0.1".into();
    std::fs::write(&file, record.to_string()).unwrap();
  }

  fn spawn_sleeper(&self) -> u32 {
    self.runner.ok(&[
      "spawn",
      "sleeper",
      "--",
      "sh",
      "-c",
      "echo pid $$; exec sleep 1000",
    ]);
    let mut pid = None;
    wait_until("the sleeper's pid", || {
      pid = self.runner.printed_pid("sleeper");
      pid.is_some()
    });
    pid.unwrap()
  }

  fn inode(&self) -> u64 {
    std::fs::metadata(&self.exe).unwrap().ino()
  }
}

fn stdout(out: &Output) -> String {
  String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn update_replaces_the_binary_and_upgrades_its_runner() {
  let dekit = Installed::new("upd");
  dekit.publish(None);
  let started = dekit.run(&["runner", "start"]);
  assert!(started.status.success(), "{}", stderr(&started));
  let child = dekit.spawn_sleeper();
  let before = dekit.record();
  assert_eq!(before["binary"], dekit.exe.to_str().unwrap());
  let inode = dekit.inode();
  assert_eq!(before["restart_required"], false);
  dekit.record_old_version();
  assert_eq!(dekit.record()["restart_required"], true);

  let out = dekit.run(&["update"]);
  assert!(out.status.success(), "{}", stderr(&out));
  let text = stdout(&out);
  assert!(text.contains(" installed to "), "{text}");
  assert!(
    text.contains(&format!("from dekit 0.0.1 to {VERSION}")),
    "{text}"
  );

  assert_ne!(dekit.inode(), inode, "the binary was not replaced");
  let after = dekit.record();
  assert_eq!(after["version"], VERSION);
  assert_eq!(after["restart_required"], false);
  assert_eq!(after["pid"], before["pid"]);
  assert_eq!(after["binary"], before["binary"]);
  let screen = dekit.runner.ok(&["screen", "sleeper"]);
  assert!(screen.contains(&format!("pid {child}")), "{screen}");
  assert!(dekit.runner.ok(&["ls"]).contains("ready"));
  let receipt = std::fs::read_to_string(dekit.receipt()).unwrap();
  assert_eq!(receipt, format!("{}\n", dekit.exe.display()));

  // Nothing is left to do the second time.
  let again = dekit.run(&["--json", "update"]);
  assert!(again.status.success(), "{}", stderr(&again));
  let results: serde_json::Value =
    serde_json::from_str(&stdout(&again)).unwrap();
  assert_eq!(results[0]["result"], "current", "{results}");
  assert_eq!(results.as_array().unwrap().len(), 1);
}

#[test]
fn update_with_a_bad_checksum_changes_nothing() {
  let dekit = Installed::new("upb");
  dekit.publish(Some(&"0".repeat(64)));
  let started = dekit.run(&["runner", "start"]);
  assert!(started.status.success(), "{}", stderr(&started));
  let before = dekit.record();
  let inode = dekit.inode();
  dekit.record_old_version();

  let out = dekit.run(&["update"]);
  assert!(!out.status.success());
  assert!(
    stderr(&out).contains("checksum mismatch"),
    "{}",
    stderr(&out)
  );

  assert_eq!(dekit.inode(), inode);
  let after = dekit.record();
  assert_eq!(after["version"], "0.0.1");
  assert_eq!(after["pid"], before["pid"]);
}

#[test]
fn update_without_a_receipt_changes_nothing() {
  let dekit = Installed::new("upr");
  dekit.publish(None);
  std::fs::remove_file(dekit.receipt()).unwrap();
  let inode = dekit.inode();

  let out = dekit.run(&["update"]);
  assert!(!out.status.success());
  assert!(
    stderr(&out).contains("not installed by the install script"),
    "{}",
    stderr(&out)
  );
  assert_eq!(dekit.inode(), inode);
}

/// A runner is not moved to another dekit while its own file is missing,
/// as in a build from scratch, and that is no failure of the update.
#[test]
fn a_runner_waits_for_its_own_binary() {
  let dekit = Installed::new("upp");
  let pinned = dekit.runner.work.path.join("pinned");
  let pin = format!("kernel: {{path: '{}'}}\ntasks: {{}}\n", pinned.display());
  dekit.runner.yaml(&pin);
  std::fs::copy(DEKIT, &pinned).unwrap();
  dekit.runner.start_runner();
  let before = dekit.record();
  let binary = std::fs::canonicalize(&pinned).unwrap();
  assert_eq!(before["binary"], binary.to_str().unwrap());

  let aside = pinned.with_extension("aside");
  std::fs::rename(&pinned, &aside).unwrap();
  let out = dekit.run(&["--json", "runner", "upgrade", "--all"]);
  assert!(out.status.success(), "{}", stderr(&out));
  let results: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
  assert_eq!(results[0]["result"], "kept", "{results}");
  assert_eq!(dekit.record()["binary"], before["binary"]);
  assert_eq!(dekit.record()["pid"], before["pid"]);

  std::fs::rename(&aside, &pinned).unwrap();
  dekit.runner.ok(&["runner", "upgrade", "--all"]);
  assert_eq!(dekit.record()["binary"], before["binary"]);
}

/// `--all`, from any dekit: each runner goes to what is at its own path,
/// and one that runs that already stays.
#[test]
fn upgrade_all_has_each_runner_follow_its_own_file() {
  let dekit = Installed::new("upk");
  dekit.runner.start_runner();
  let before = dekit.record();
  assert_eq!(before["binary"], DEKIT);
  let upgrade = || -> serde_json::Value {
    let out = dekit.run(&["--json", "runner", "upgrade", "--all"]);
    assert!(out.status.success(), "{}", stderr(&out));
    serde_json::from_str(&stdout(&out)).unwrap()
  };
  let results = upgrade();
  assert_eq!(results[0]["result"], "current", "{results}");

  dekit.record_old_version();
  let results = upgrade();
  assert_eq!(results[0]["result"], "upgraded", "{results}");
  let after = dekit.record();
  assert_eq!(after["version"], VERSION);
  assert_eq!(after["binary"], DEKIT);
  assert_eq!(after["pid"], before["pid"]);
}
