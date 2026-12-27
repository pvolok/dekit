//! One isolated runner per test: its own working dir and runtime dir.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::time::{Duration, Instant};

use lib::protocol::{
  ConnReceiver, ConnSender, CtlMsg, Request, RpcRequest, client_handshake,
  ctl::{GeometryParams, InputDialect},
};
use lib::runner::socket::connect_socket;
use lib::term::{Geometry, TermEvent, key::Key};

pub const DEKIT: &str = env!("CARGO_BIN_EXE_dekit");
pub const INSTALLER: &str = concat!(
  env!("CARGO_MANIFEST_DIR"),
  "/../packaging/install/install.sh"
);

/// Unique temp dir, removed on drop.
pub struct TmpDir {
  pub path: PathBuf,
}

impl TmpDir {
  /// Keep `name` short: the runtime dir ends up inside a unix socket
  /// path, which must stay under SUN_LEN (~104 bytes).
  pub fn new(name: &str) -> Self {
    let path =
      std::env::temp_dir().join(format!("dk-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    TmpDir { path }
  }
}

impl Drop for TmpDir {
  fn drop(&mut self) {
    let _ = std::fs::remove_dir_all(&self.path);
  }
}

pub struct TestRunner {
  pub work: TmpDir,
  pub runtime: TmpDir,
}

impl TestRunner {
  pub fn new(name: &str) -> Self {
    TestRunner {
      work: TmpDir::new(&format!("{name}w")),
      runtime: TmpDir::new(&format!("{name}r")),
    }
  }

  pub fn start(name: &str) -> Self {
    let runner = TestRunner::new(name);
    runner.start_runner();
    runner
  }

  pub fn start_runner(&self) {
    let out = self.run(&["runner", "start"]);
    assert!(out.status.success(), "runner start: {out:?}");
  }

  pub fn cmd(&self, args: &[&str]) -> Command {
    let mut cmd = self.raw_cmd();
    cmd.arg("-C").arg(&self.work.path).args(args);
    cmd
  }

  /// The isolated test environment without a preselected runner.
  pub fn raw_cmd(&self) -> Command {
    self.raw_cmd_of(Path::new(DEKIT))
  }

  /// `raw_cmd`, with the dekit at `exe`.
  pub fn raw_cmd_of(&self, exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd
      .env_remove("DEKIT_DATA_DIR")
      .env("XDG_RUNTIME_DIR", self.runtime.path.join("run"))
      .env("XDG_CONFIG_HOME", self.runtime.path.join("config"))
      .env("XDG_DATA_HOME", self.runtime.path.join("data"));
    cmd
  }

  /// A copy of dekit in a directory of its own, for another to replace.
  /// Not a hard link: macOS kills some of the programs started from one.
  pub fn own_dekit(&self) -> PathBuf {
    let bin = self.work.path.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::copy(DEKIT, bin.join("dekit")).unwrap();
    std::fs::canonicalize(bin.join("dekit")).unwrap()
  }

  /// The pid the task printed as `pid N`, once it has.
  pub fn printed_pid(&self, task: &str) -> Option<u32> {
    let screen = self.ok(&["screen", task]);
    // The line being written when the screen is taken can be cut short;
    // the longest is whole.
    let pids = screen.lines().filter_map(|l| l.trim().strip_prefix("pid "));
    pids.max_by_key(|pid| pid.len())?.trim().parse().ok()
  }

  /// Where the runner's records and socket are.
  pub fn runtime_dir(&self) -> PathBuf {
    self.runtime.path.join("run/dekit")
  }

  /// Where the runner keeps what outlives it: saved tasks, recent
  /// projects.
  pub fn data_dir(&self) -> PathBuf {
    self.runtime.path.join("data/dekit")
  }

  pub fn run(&self, args: &[&str]) -> Output {
    self.cmd(args).output().unwrap()
  }

  pub fn spawn(&self, args: &[&str]) -> Child {
    self
      .cmd(args)
      .stdout(std::process::Stdio::piped())
      .stderr(std::process::Stdio::piped())
      .spawn()
      .unwrap()
  }

  pub fn stop(&self) {
    let out = self.run(&["runner", "stop"]);
    assert!(out.status.success(), "runner stop: {}", stderr_of(&out));
  }

  pub fn ok(&self, args: &[&str]) -> String {
    let out = self.run(args);
    assert!(out.status.success(), "{:?}: {}", args, stderr_of(&out));
    String::from_utf8_lossy(&out.stdout).into_owned()
  }

  pub fn yaml(&self, body: &str) {
    std::fs::write(self.work.path.join("dekit.yaml"), body).unwrap();
  }
}

/// Writes this build to `dir` as a release has it: the archive for this
/// platform and its checksum, or `sums` in place of that.
#[cfg(unix)]
pub fn write_release(dir: &Path, sums: Option<&str>) {
  use sha2::{Digest, Sha256};

  let (cpu, os) = match (std::env::consts::OS, std::env::consts::ARCH) {
    ("linux", "arm") => ("armv7", "unknown-linux-musleabihf"),
    ("macos", cpu) => (cpu, "apple-darwin"),
    (_, cpu) => (cpu, "unknown-linux-musl"),
  };
  let asset = format!("dekit-{cpu}-{os}.tar.gz");
  std::fs::create_dir_all(dir).unwrap();
  let tar = Command::new("tar")
    .arg("-czf")
    .arg(dir.join(&asset))
    .arg("-C")
    .arg(Path::new(DEKIT).parent().unwrap())
    .arg("dekit")
    .status()
    .unwrap();
  assert!(tar.success());
  let sum = match sums {
    Some(sum) => sum.to_string(),
    None => Sha256::digest(std::fs::read(dir.join(&asset)).unwrap())
      .iter()
      .map(|byte| format!("{byte:02x}"))
      .collect(),
  };
  std::fs::write(dir.join("SHA256SUMS"), format!("{sum}  {asset}\n")).unwrap();
}

pub fn wait_until(what: &str, mut check: impl FnMut() -> bool) {
  let deadline = Instant::now() + Duration::from_secs(10);
  while !check() {
    assert!(Instant::now() < deadline, "timed out waiting for {what}");
    std::thread::sleep(Duration::from_millis(50));
  }
}

/// The `ls` line of one task, empty when it is not listed.
pub fn task_line(runner: &TestRunner, task: &str) -> String {
  runner
    .ok(&["ls"])
    .lines()
    .find(|line| line.split_whitespace().any(|word| word == task))
    .map(str::to_string)
    .unwrap_or_default()
}

/// A connection to the runner, past the handshake.
pub async fn connect(runner: &TestRunner) -> (ConnSender, ConnReceiver) {
  let status = runner.ok(&["--json", "runner", "status"]);
  let status: serde_json::Value = serde_json::from_str(&status).unwrap();
  let socket = status["socket"].as_str().expect("socket path");
  let (mut sender, mut receiver) = connect_socket(socket).await.unwrap();
  client_handshake(&mut sender, &mut receiver).await.unwrap();
  (sender, receiver)
}

pub async fn attach(
  runner: &TestRunner,
  target: &str,
) -> (ConnSender, ConnReceiver) {
  attach_as(runner, target, None).await
}

/// `attach`, named `name` when one is given.
pub async fn attach_as(
  runner: &TestRunner,
  target: &str,
  name: Option<&str>,
) -> (ConnSender, ConnReceiver) {
  let (mut sender, mut receiver) = connect(runner).await;
  let (method, params) = RpcRequest::Attach {
    target: target.parse().unwrap(),
    geometry: GeometryParams::of(Geometry::cells(80, 24)),
    until_exit: false,
    caps: None,
    name: name.map(str::to_string),
    stay: name.is_some(),
  }
  .to_wire();
  sender
    .send_ctl(CtlMsg::Request(Request {
      id: 1,
      method,
      params,
    }))
    .await
    .unwrap();
  match receiver.recv_ctl().await.unwrap() {
    CtlMsg::Response(response) => assert!(response.error.is_none()),
    msg => panic!("expected attach response, got {msg:?}"),
  }
  (sender, receiver)
}

pub async fn send_key(sender: &mut ConnSender, spec: &str) {
  let key = Key::parse(spec).unwrap();
  sender
    .send_ctl(CtlMsg::Event(
      InputDialect::Named.input_event(&TermEvent::Key(key)),
    ))
    .await
    .unwrap();
}

impl Drop for TestRunner {
  // The runner is detached: after a failed assertion it would outlive the
  // test, unreachable once the runtime dir is deleted.
  fn drop(&mut self) {
    let _ = self.run(&["runner", "stop"]);
  }
}

pub fn stderr_of(out: &Output) -> String {
  String::from_utf8_lossy(&out.stderr).into_owned()
}
