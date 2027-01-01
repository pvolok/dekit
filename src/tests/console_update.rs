//! Updating dekit from its console, on a real terminal: `U` after a build
//! or a release, the runner switched live, and the console going on in
//! the new dekit, in the same process.

#![cfg(unix)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::{fs::MetadataExt, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lib::term::{Size, screen::Screen};

mod common;
use common::{DEKIT, INSTALLER, TestRunner, wait_until, write_release};

const SIZE: Size = Size {
  width: 100,
  height: 30,
};

/// A dekit at a path of its own, which another can be put at.
struct Dekit {
  runner: TestRunner,
  exe: PathBuf,
}

impl Dekit {
  fn new(name: &str) -> Self {
    let runner = TestRunner::new(name);
    let exe = runner.own_dekit();
    runner.yaml(
      "tasks:\n  alpha:\n    cmd: [sleep, '600']\n    autostart: true\n  \
       bravo:\n    cmd: [sh, -c, 'echo pid $$; exec sleep 600']\n    \
       autostart: true\n",
    );
    Dekit { runner, exe }
  }

  /// As a build does: a new file, with a time of its own.
  fn build(&self) {
    let new = self.exe.with_extension("new");
    std::fs::copy(DEKIT, &new).unwrap();
    let file = File::options().write(true).open(&new).unwrap();
    file.set_modified(std::time::SystemTime::now()).unwrap();
    std::fs::rename(&new, &self.exe).unwrap();
  }

  /// One that runs as dekit, but takes no runner over.
  fn build_that_refuses(&self) {
    let script = format!(
      "#!/bin/sh\n[ \"$1 $2\" = 'runner resume' ] && {{ echo too old >&2; \
       exit 1; }}\nexec '{DEKIT}' \"$@\"\n"
    );
    replace(&self.exe, &script);
  }

  /// One that checks the snapshot of a runner as dekit does, then goes on
  /// with one that names a socket it never had.
  fn build_that_dies(&self) {
    let script = format!(
      "#!/bin/sh\ncase \"$*\" in\n*--check*) ;;\n'runner resume'*)\n\
       sed 's/\"listener_fd\":[0-9]*/\"listener_fd\":999/' \"$4\" \
       >\"$4.new\"\nmv \"$4.new\" \"$4\" ;;\nesac\nexec '{DEKIT}' \"$@\"\n"
    );
    replace(&self.exe, &script);
  }

  /// Another project, with a task `zulu`, its runner started by `exe`.
  fn start_other(&self, exe: &Path) {
    let other = self.runner.work.path.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let yaml = "tasks: {zulu: {cmd: [sleep, '600'], autostart: true}}\n";
    std::fs::write(other.join("dekit.yaml"), yaml).unwrap();
    let up = self.command_of(exe).arg("up").arg(&other).output().unwrap();
    assert!(up.status.success(), "{up:?}");
  }

  fn command(&self) -> Command {
    self.command_of(&self.exe)
  }

  fn command_of(&self, exe: &Path) -> Command {
    let mut command = self.runner.raw_cmd_of(exe);
    command
      .current_dir(&self.runner.work.path)
      .env_remove("DEKIT_RUNNER_ROOT")
      .env("TERM", "xterm-256color");
    command
  }

  /// A console that goes on from `message`, which the one before leaves
  /// for the process it was.
  fn reopen(&self, message: serde_json::Value) -> Console {
    let own = self.command();
    let mut command = Command::new("sh");
    command.current_dir(own.get_current_dir().unwrap());
    for (name, value) in own.get_envs() {
      match value {
        Some(value) => command.env(name, value),
        None => command.env_remove(name),
      };
    }
    let run = "DEKIT_REOPEN=\"{\\\"pid\\\":$$,${0#?}\" exec \"$1\"";
    command
      .args(["-c", run])
      .arg(message.to_string())
      .arg(&self.exe);
    Console::start(command)
  }

  fn json(&self, args: &[&str]) -> serde_json::Value {
    let out = self.command().arg("--json").args(args).output().unwrap();
    serde_json::from_slice(&out.stdout).unwrap()
  }

  fn status(&self) -> serde_json::Value {
    self.json(&["runner", "status"])
  }

  fn task_pid(&self) -> Option<u32> {
    self.runner.printed_pid("bravo")
  }

  /// The pid of the task once it runs, as another process than `was`.
  fn new_task_pid(&self, was: Option<u32>) -> u32 {
    let mut pid = None;
    wait_until("the task's pid", || {
      pid = self.task_pid();
      pid.is_some() && pid != was
    });
    pid.unwrap()
  }
}

impl Drop for Dekit {
  // The runners of other projects too, which outlive a failed test.
  fn drop(&mut self) {
    let dekit = || self.command_of(Path::new(DEKIT));
    let list = dekit().args(["--json", "runner", "list"]).output();
    let list = list.map(|out| out.stdout).unwrap_or_default();
    let list: Vec<serde_json::Value> =
      serde_json::from_slice(&list).unwrap_or_default();
    for root in list.iter().filter_map(|runner| runner["root"].as_str()) {
      let _ = dekit().args(["-C", root, "runner", "stop"]).output();
    }
  }
}

/// A console on a terminal, and what the terminal shows.
struct Console {
  child: Child,
  terminal: File,
  screen: Arc<Mutex<Screen>>,
}

impl Console {
  fn open(dekit: &Dekit) -> Self {
    Self::start(dekit.command())
  }

  fn start(mut command: Command) -> Self {
    let (terminal, console) = open_pty();
    let side = || Stdio::from(console.try_clone().unwrap());
    command.stdin(side()).stdout(side()).stderr(side());
    unsafe {
      command.pre_exec(|| {
        if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
          return Err(std::io::Error::last_os_error());
        }
        Ok(())
      });
    }
    let child = command.spawn().unwrap();
    let screen = Arc::new(Mutex::new(Screen::new(SIZE, 0)));
    let (mut output, shown) = (terminal.try_clone().unwrap(), screen.clone());
    std::thread::spawn(move || {
      let mut buf = [0; 8192];
      while let Ok(n @ 1..) = output.read(&mut buf) {
        shown.lock().unwrap().process(&buf[..n]);
      }
    });
    Console {
      child,
      terminal,
      screen,
    }
  }

  fn text(&self) -> String {
    let frame = self.screen.lock().unwrap().frame();
    (0..SIZE.height)
      .map(|row| frame.row_text(row, 0, SIZE.width) + "\n")
      .collect()
  }

  fn shows(&self, what: &str) {
    let shown = || self.text().contains(what);
    // Long: macOS scans each new binary before it runs, one at a time.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !shown() {
      let text = self.text();
      assert!(
        std::time::Instant::now() < deadline,
        "no {what:?} in:\n{text}"
      );
      std::thread::sleep(Duration::from_millis(20));
    }
  }

  fn press(&mut self, keys: &str) {
    self.terminal.write_all(keys.as_bytes()).unwrap();
  }

  fn click(&mut self, x: u16, y: u16) {
    self.press(&format!("\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m"));
  }

  fn show_all_projects(&mut self) {
    self.press("pshow all projects");
    self.shows("/ show all projects");
    self.press("\r");
  }

  /// The task shown is the selected one.
  fn selects(&self, task: &str, output: &str) {
    self.shows(task);
    self.shows(output);
  }
}

impl Drop for Console {
  fn drop(&mut self) {
    let _ = self.child.kill();
    let _ = self.child.wait();
  }
}

fn open_pty() -> (File, OwnedFd) {
  let (mut ours, mut theirs) = (0, 0);
  let mut size = libc::winsize {
    ws_row: SIZE.height,
    ws_col: SIZE.width,
    ws_xpixel: 0,
    ws_ypixel: 0,
  };
  let opened = unsafe {
    libc::openpty(
      &mut ours,
      &mut theirs,
      std::ptr::null_mut(),
      std::ptr::null_mut(),
      &mut size,
    )
  };
  assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
  // The console must not hold our end open.
  unsafe { libc::fcntl(ours, libc::F_SETFD, libc::FD_CLOEXEC) };
  unsafe { (File::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs)) }
}

/// The title marks local edits. With all projects shown, a click on a
/// collapsed project's dot shows its own changes on disk.
#[test]
fn config_marks_follow_their_projects() {
  let dekit = Dekit::new("cumk");
  let mut console = Console::open(&dekit);
  console.shows("bravo");
  dekit.runner.ok(&["spawn", "local", "--", "true"]);
  console.shows(" Tasks ● ");
  console.click(9, 2);
  console.shows("added here");
  console.press("\r");

  dekit.start_other(&dekit.exe);
  let file = dekit.runner.work.path.join("other/dekit.yaml");
  std::fs::write(&file, "tasks: {}\n").unwrap();
  console.show_all_projects();
  console.shows("Projects (2)");
  console.shows("other ● ");
  console.shows("local");
  let text = console.text();
  let header = text.lines().next().unwrap();
  assert!(
    !header.contains("project") && !header.contains("changed"),
    "{text}"
  );
  let row = text
    .lines()
    .position(|line| line.contains("other ●"))
    .unwrap();
  console.click(9, row as u16 + 1);
  console.shows("gone from the config");
  console.press("\x1b");

  wait_until("the changes dialog to close", || {
    !console.text().contains("gone from the config")
  });
  std::fs::write(file, "tasks: [\n").unwrap();
  console.shows("other × ");
  console.click(9, row as u16 + 1);
  console.shows("Config error");
}

/// Quitting stops the project in focus, and leaves the console for good:
/// the project in another tab keeps running.
#[test]
fn a_quit_closes_the_console_with_its_other_tabs() {
  let dekit = Dekit::new("cqt");
  let mut console = Console::open(&dekit);
  console.shows("bravo");
  dekit.start_other(&dekit.exe);
  console.press("\x01bc\x01s");
  console.shows("● other");
  console.press("other\r");
  console.shows("2 other zulu");
  console.press("q");
  console.shows("stop this runner without saving");
  console.press("x");
  wait_until("the console to close", || {
    console.child.try_wait().unwrap().is_some()
  });
  let status = |root: &str| dekit.json(&["-C", root, "runner", "status"]);
  wait_until("the project to stop", || !status("other")["pid"].is_u64());
  assert!(status(".")["pid"].is_u64());
}

#[test]
fn losing_the_active_runner_dismisses_its_quit_dialog() {
  let dekit = Dekit::new("ctq");
  let mut console = Console::open(&dekit);
  console.shows("bravo");
  dekit.start_other(&dekit.exe);
  console.press("\x01bc\x01s");
  console.shows("● other");
  console.press("other\r");
  console.shows("2 other zulu");
  console.press("q");
  console.shows("stop this runner without saving");
  let stop = dekit
    .command()
    .args(["-C", "other", "runner", "stop"])
    .output()
    .unwrap();
  assert!(stop.status.success(), "{stop:?}");
  console.shows("bravo");
  assert!(
    !console.text().contains("stop this runner without saving"),
    "quit dialog still visible after switch to first tab\n{}",
    console.text()
  );
}

#[test]
fn a_partial_shortcut_cannot_follow_a_lost_runner() {
  let dekit = Dekit::new("ctl");
  let mut console = Console::open(&dekit);
  console.shows("bravo");
  let pid = dekit.new_task_pid(None);
  dekit.start_other(&dekit.exe);
  console.press("j\x01l\x01bc\x01s");
  console.shows("● other");
  console.press("other\r");
  console.shows("2 other zulu");
  console.press("\x01t");
  console.shows("Kill");
  let stop = dekit
    .command()
    .args(["-C", "other", "runner", "stop"])
    .output()
    .unwrap();
  assert!(stop.status.success(), "{stop:?}");
  console.shows("Press Esc to continue");
  console.press("x\x01tx");
  console.press("\x1b");
  wait_until("resume on the surviving tab", || {
    !console.text().contains("Press Esc to continue")
  });
  console.press("\x01h\x01bc");
  console.shows("bravo │ 2");
  assert_eq!(dekit.task_pid(), Some(pid));
}

#[test]
fn losing_the_only_other_tab_during_a_move_pauses_terminal_input() {
  let dekit = Dekit::new("ctv");
  let mut console = Console::open(&dekit);
  console.shows("bravo");
  dekit.start_other(&dekit.exe);
  console.press("j\x01l\x01bc\x01s");
  console.shows("● other");
  console.press("other\r");
  console.shows("2 other zulu");
  console.press("\x011\x01bmj");
  console.shows("MOVE");
  let stop = dekit
    .command()
    .args(["-C", "other", "runner", "stop"])
    .output()
    .unwrap();
  assert!(stop.status.success(), "{stop:?}");
  console.shows("Press Esc to continue");
  console.press("hjkl\r\x01bc\x1b");
  wait_until("resume after the interrupted move", || {
    !console.text().contains("Press Esc to continue")
  });
  assert!(!console.text().contains("│ 2 "));
  console.press("\x01bc");
  console.shows("bravo │ 2");
}

#[test]
fn clicking_a_tab_keeps_the_release_out_of_its_terminal() {
  let dekit = Dekit::new("ctm");
  dekit.runner.yaml(
    r#"tasks:
  mouse:
    cmd:
      - sh
      - -c
      - |
        stty raw -echo
        printf '\033[?1000h\033[?1006hREADY'
        first=$(dd bs=1 count=1 2>/dev/null)
        if [ "$first" = t ]; then echo FIRST_KEY; else echo EXTRA_INPUT; fi
        sleep 600
    autostart: true
"#,
  );
  let mut console = Console::open(&dekit);
  console.shows("READY");
  console.press("\x01l\x01bc");
  console.shows("mouse │ 2 ");
  console.click(11, 1);
  // A key after the click must be the first byte the program sees.
  console.press("t");
  wait_until("the first byte of input", || {
    let text = console.text();
    assert!(!text.contains("EXTRA_INPUT"), "{text}");
    text.contains("FIRST_KEY")
  });
}

/// Exercise the real key decoder, screen attachment, header clicks and
/// last-tab detach against the same running task throughout.
#[test]
fn tabs_share_tasks_and_keep_their_own_views() {
  let dekit = Dekit::new("ctb");
  let mut console = Console::open(&dekit);
  console.shows("bravo");
  let pid = dekit.new_task_pid(None);
  let output = format!("pid {pid}");
  let name = dekit
    .runner
    .work
    .path
    .file_name()
    .unwrap()
    .to_str()
    .unwrap();
  console.press("\x01t2");
  console.shows(&output);
  console.press("\x01bc");
  console.shows(&format!("1 {name} bravo │ 2 {name} bravo"));
  console.press("k");
  console.shows(&format!("2 {name} alpha"));
  console.press("\x011");
  console.shows(&output);
  console.press("\x01op");
  console.shows("Projects (1)");
  let header = console.text();
  let line = header.lines().next().unwrap();
  let plus = line[..line.rfind('+').unwrap()].chars().count();
  console.click(plus as u16 + 1, 1);
  console.shows(&format!("3 {name} alpha"));
  console.shows(" Tasks ");
  console.press("j");
  console.shows(&format!("3 {name} bravo"));
  console.press("\x01bx");
  console.shows("Projects (1)");
  console.press("\x01bC");
  console.shows(&format!("3 {name} alpha"));
  console.shows(" Tasks ");
  console.press("\x01bb");
  console.shows("Projects (1)");
  console.shows(&output);
  console.press("\x01bml");
  console.shows(" MOVE ");
  console.shows(&format!("2 {name} bravo"));
  console.press("j\r");
  console.shows(" Tasks ");
  console.press("\x01bx");
  console.shows("Projects (1)");
  console.press("\x01bu");
  console.shows(&format!("3 {name} alpha"));
  console.shows(" Tasks ");
  let header = console.text();
  let label = format!("2 {name} bravo");
  let line = header.lines().next().unwrap();
  let col = line[..line.find(&label).unwrap()].chars().count();
  console.click(col as u16 + 1, 1);
  console.shows("Projects (1)");
  console.shows(&output);
  console.press("\x01bx\x01bx\x01bx");
  wait_until("last tab to detach", || {
    console.child.try_wait().unwrap().is_some()
  });
  assert_eq!(dekit.task_pid(), Some(pid));
}

/// Switching a copy to another project leaves the first tab subscribed.
/// Undo restores the project and screen even when it was the only tab
/// showing that project.
#[test]
fn projects_are_independent_across_tabs() {
  let dekit = Dekit::new("ctp");
  let mut console = Console::open(&dekit);
  console.shows("bravo");
  let pid = dekit.new_task_pid(None);
  let output = format!("pid {pid}");
  console.press("j");
  console.shows(&output);
  dekit.start_other(&dekit.exe);
  console.press("\x01bc\x01s");
  console.shows("● other");
  console.press("other\r");
  console.shows("2 other zulu");
  assert!(!console.text().contains("alpha"));
  dekit.runner.ok(&["spawn", "background", "--", "true"]);
  console.press("\x01bx");
  console.shows("background");
  console.shows(&output);
  console.press("\x01bu");
  console.shows("2 other zulu");
  console.press("A");
  console.shows("Projects (2)");
  // Closing this view drops the only watch on "other". Undo should
  // find it again and restore the task beneath its project row.
  console.press("\x01bx");
  console.shows(" Tasks ");
  console.shows(&output);
  console.press("\x01bu");
  console.shows("Projects (2)");
  console.shows("2 other zulu");
  console.press("\x01bb");
  console.shows(" Tasks ");
  console.shows(&output);
  assert_eq!(dekit.task_pid(), Some(pid));
}

/// The development loop: a build with the version it had, then `U` and
/// Enter. The task and the console's process go on, and the console comes
/// back on the task it had selected.
#[test]
fn a_build_is_taken_by_the_runner_and_the_console() {
  let dekit = Dekit::new("cub");
  let mut console = Console::open(&dekit);
  console.shows("bravo");
  let (task, before) = (dekit.new_task_pid(None), dekit.status());
  console.press("j");
  console.selects("bravo", &format!("pid {task}"));

  // Nothing is new yet.
  console.press("U");
  console.shows("Nothing to update.");
  console.press("\r");

  dekit.build();
  assert_eq!(dekit.status()["restart_required"], true);
  console.press("U");
  console.shows("new build, just now");
  console.press("\r");
  console.shows("Updated to a new build");
  // The same process, on the task it had.
  assert!(console.child.try_wait().unwrap().is_none());
  console.selects("bravo", &format!("pid {task}"));

  let after = dekit.status();
  assert_eq!(after["restart_required"], false, "{after}");
  assert_eq!(after["pid"], before["pid"]);
  assert_ne!(after["stamp"], before["stamp"]);
  assert_eq!(dekit.task_pid(), Some(task));
  // Both are on the new build now.
  console.press("U");
  console.shows("Nothing to update.");
  console.press("\r");

  // Showing every project, it does so again in the next build.
  console.show_all_projects();
  console.shows("Projects (1)");
  console.shows(&format!("pid {task}"));
  dekit.build();
  console.press("U");
  console.shows("new build, just now");
  console.press("\r");
  console.shows("Updated to a new build");
  console.shows("Projects (1)");
  console.shows(&format!("pid {task}"));
}

/// A process that stands still while this is held.
struct Frozen(u64);

impl Frozen {
  fn new(pid: u64) -> Self {
    unsafe { libc::kill(pid as i32, libc::SIGSTOP) };
    Frozen(pid)
  }
}

impl Drop for Frozen {
  fn drop(&mut self) {
    unsafe { libc::kill(self.0 as i32, libc::SIGCONT) };
  }
}

/// The project that was in focus can't be reached by the new console: it
/// waits for it as for any other, with the other tabs there to go to.
#[test]
fn a_reopened_console_does_not_hang_on_the_tab_in_focus() {
  let dekit = Dekit::new("cuh");
  dekit.start_other(&dekit.exe);
  let up = dekit.command().arg("up").output().unwrap();
  assert!(up.status.success(), "{up:?}");
  let root = |path: &Path| path.canonicalize().unwrap().display().to_string();
  let work = &dekit.runner.work.path;
  let tab = |root: String| serde_json::json!({"at": {"runner": {"kind": "project", "root": root}}});
  let reopen = |active: usize, tabs: &[serde_json::Value]| {
    dekit.reopen(serde_json::json!({"active": active, "tabs": tabs}))
  };

  let silent = Frozen::new(dekit.status()["pid"].as_u64().unwrap());
  let tabs = [tab(root(work)), tab(root(&work.join("other")))];
  let mut console = reopen(0, &tabs);
  console.shows("Connecting…");
  console.press("\x012");
  console.shows("zulu");
  drop(silent);
  console.press("\x011");
  console.shows("bravo");
  drop(console);

  // One that is not running gives its place up at once.
  let gone = tab("/none/gone".to_string());
  let mut console = reopen(1, &[tabs[1].clone(), gone.clone()]);
  console.shows("Press Esc to continue");
  console.press("\x1b");
  console.shows("zulu");
  drop(console);
  let console = reopen(0, &[gone]);
  console.shows("No project is open.");
}

/// A tab waits for a project that hangs, and it is picked in another. The
/// runner is gone in the end, so it is started, as for any pick. What
/// there is to tell shows in a tab that is connecting too.
#[test]
fn a_project_is_started_though_a_tab_was_waiting_for_it() {
  let dekit = Dekit::new("cup");
  dekit.start_other(&dekit.exe);
  let up = dekit.command().arg("up").output().unwrap();
  assert!(up.status.success(), "{up:?}");
  let work = dekit.runner.work.path.canonicalize().unwrap();
  let other = work.join("other");
  let status = dekit
    .command()
    .current_dir(&other)
    .args(["--json", "runner", "status"])
    .output()
    .unwrap();
  let status: serde_json::Value =
    serde_json::from_slice(&status.stdout).unwrap();
  let pid = status["pid"].as_u64().unwrap();
  let silent = Frozen::new(pid);
  let tab = |root: &Path| serde_json::json!({"at": {"runner": {"kind": "project", "root": root}}});
  let mut console = dekit.reopen(serde_json::json!({
    "active": 1,
    "tabs": [tab(&work), tab(&other)],
    "toast": "All is new.",
  }));
  console.shows("Connecting…");
  console.shows("All is new.");
  console.press("\x011");
  console.shows("bravo");
  console.press("P");
  console.shows("● other");
  console.press("other\r");
  console.shows("Opening other…");
  unsafe { libc::kill(pid as i32, libc::SIGKILL) };
  std::mem::forget(silent);
  console.shows("zulu");
}

/// The middle tab is active, with a different selection on the same
/// project to the left and another project in the projects view to the right.
#[test]
fn an_update_reopens_tabs_in_order_on_their_own_tasks() {
  let dekit = Dekit::new("cut");
  let mut console = Console::open(&dekit);
  console.shows("bravo");
  let pid = dekit.new_task_pid(None);
  let output = format!("pid {pid}");
  let name = dekit
    .runner
    .work
    .path
    .file_name()
    .unwrap()
    .to_str()
    .unwrap();
  dekit.start_other(&dekit.exe);
  console.press("\x01bcj");
  console.shows(&output);
  console.press("\x01bc\x01s");
  console.shows("● other");
  console.press("other\r");
  console.shows("3 other zulu");
  console.press("A");
  console.shows("Projects (2)");
  console.press("\x012");
  console.shows(&output);

  dekit.build();
  console.press("U");
  console.shows("new build, just now");
  console.press("\r");
  console.shows("Updated to a new build");
  console.shows(&format!("1 {name} alpha │ 2 {name} bravo │ 3 other zulu"));
  console.shows(" Tasks ");
  console.shows(&output);
  console.press("\x013");
  console.shows("Projects (2)");
  console.shows("zulu");
  console.press("\x011j");
  console.shows(&format!("1 {name} bravo"));
  console.shows(&output);
  assert_eq!(dekit.task_pid(), Some(pid));
}

/// A runner that can't switch live is offered a restart, which the
/// console waits out even when it shows no other runner.
#[test]
fn a_runner_that_refuses_is_restarted_once_agreed() {
  // `#` is no part of a runner reference, but can be in a path.
  let dekit = Dekit::new("cu#r");
  let mut console = Console::open(&dekit);
  console.shows("bravo");
  let (task, before) = (dekit.new_task_pid(None), dekit.status());
  console.press("j");
  console.selects("bravo", &format!("pid {task}"));

  dekit.build_that_refuses();

  console.press("U");
  console.shows("new build, just now");
  console.press("\r");
  console.shows("too old");
  console.shows("restart 1 runner, stops its tasks");
  assert_eq!(
    dekit.task_pid(),
    Some(task),
    "stopped before it was agreed to"
  );
  console.press("\r");
  console.shows("Updated to a new build");
  let again = dekit.new_task_pid(Some(task));
  assert_ne!(dekit.status()["pid"], before["pid"]);
  // On the task it had, though the restart emptied the list.
  console.selects("bravo", &format!("pid {again}"));
}

/// The same in a console that has nothing new for itself, which stays.
#[test]
fn a_console_shows_a_restarted_runner_as_it_was() {
  shows_a_restarted_runner_as_it_was(Dekit::new("cus"), false);
}

#[test]
fn so_does_a_console_that_shows_all_projects() {
  shows_a_restarted_runner_as_it_was(Dekit::new("cup"), true);
}

fn shows_a_restarted_runner_as_it_was(dekit: Dekit, all_projects: bool) {
  let up = dekit.command().arg("up").output().unwrap();
  assert!(up.status.success(), "{up:?}");
  // Another project, restarted beside the one selected.
  dekit.start_other(&dekit.exe);

  let mut console = Console::start(dekit.command_of(Path::new(DEKIT)));
  console.shows("bravo");
  let task = dekit.new_task_pid(None);
  console.press("j");
  console.selects("bravo", &format!("pid {task}"));
  if all_projects {
    console.show_all_projects();
    console.shows("Projects (2)");
    console.shows("other");
  }

  dekit.build_that_refuses();
  console.press("U");
  console.shows("new build, just now");
  console.press("\r");
  console.shows("restart 2 runners, stops their tasks");
  console.press("\r");
  console.shows("Updated 2 runners.");
  let again = dekit.new_task_pid(Some(task));
  console.selects("bravo", &format!("pid {again}"));
}

/// A dekit the script installed gets the release the page of the latest
/// one redirects to, from the console.
#[test]
fn a_release_is_installed_from_the_console() {
  let dekit = Dekit::new("cui");
  // Not the build the release holds.
  dekit.build();
  let data = dekit.runner.data_dir();
  std::fs::create_dir_all(&data).unwrap();
  let receipt = format!("{}\n", dekit.exe.display());
  std::fs::write(data.join("install"), receipt).unwrap();
  let releases = dekit.runner.work.path.join("releases");
  write_release(&releases.join("download/v99.0.0"), None);
  let url = serve(releases);

  let mut command = dekit.command();
  command
    .env("DEKIT_INSTALL_URL", format!("file://{INSTALLER}"))
    .env("DEKIT_RELEASES_URL", url);
  let mut console = Console::start(command);
  console.shows("bravo");
  let (task, before) = (dekit.new_task_pid(None), dekit.status());
  let inode = || std::fs::metadata(&dekit.exe).unwrap().ino();
  let installed = inode();

  // By a click on the version, at the right end of the header.
  console.click(SIZE.width - 3, 1);
  console.shows("→ 99.0.0  installs, then opens here");
  console.press("\r");
  // The release holds this very build.
  console.shows("Updated to a new build");
  assert_ne!(inode(), installed, "nothing was installed");
  let after = dekit.status();
  assert_eq!(after["pid"], before["pid"]);
  assert_ne!(after["stamp"], before["stamp"]);
  assert_eq!(dekit.task_pid(), Some(task));
}

/// Serves `releases` as GitHub does: `/latest` redirects to the page of
/// v99.0.0, the rest are files.
fn serve(releases: PathBuf) -> String {
  let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
  let url = format!("http://{}", listener.local_addr().unwrap());
  let page = format!("{url}/tag/v99.0.0");
  std::thread::spawn(move || {
    for stream in listener.incoming() {
      let mut stream = stream.unwrap();
      let mut request = Vec::new();
      let mut buf = [0; 1024];
      while !request.ends_with(b"\r\n\r\n") {
        match stream.read(&mut buf) {
          Ok(n @ 1..) => request.extend_from_slice(&buf[..n]),
          _ => break,
        }
      }
      let request = String::from_utf8_lossy(&request).into_owned();
      let path = request.split_whitespace().nth(1).unwrap_or("/");
      let (status, body) = match path {
        "/latest" => (format!("302 Found\r\nLocation: {page}"), Vec::new()),
        path => match std::fs::read(releases.join(&path[1..])) {
          Ok(body) => ("200 OK".to_string(), body),
          Err(_) => ("404 Not Found".to_string(), Vec::new()),
        },
      };
      let head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
      );
      let _ = stream.write_all(head.as_bytes());
      let _ = stream.write_all(&body);
    }
  });
  url
}

/// A project deleted under its runner, which can't be started again: it
/// is stopped, and the console goes on.
#[test]
fn a_runner_whose_folder_is_gone_is_stopped_once_agreed() {
  let dekit = Dekit::new("cug");
  let project = dekit.runner.work.path.join("deleted");
  std::fs::create_dir_all(&project).unwrap();
  std::fs::write(project.join("dekit.yaml"), "tasks: {}\n").unwrap();
  let up = dekit.command().arg("up").arg(&project).output().unwrap();
  assert!(up.status.success(), "{up:?}");
  std::fs::remove_dir_all(&project).unwrap();
  let runners = || {
    let list = dekit.json(&["runner", "list"]);
    list.as_array().unwrap().len()
  };

  let mut console = Console::open(&dekit);
  console.shows("bravo");
  assert_eq!(runners(), 2);
  dekit.build_that_refuses();
  console.press("U");
  console.shows("new build, just now");
  console.press("\r");
  console.shows("its folder is gone, so it can only stop");
  console.shows("restart 1 runner, stop 1");
  assert_eq!(runners(), 2, "stopped before it was agreed to");
  console.press("\r");
  console.shows("Updated to a new build");
  console.shows("bravo");
  assert_eq!(runners(), 1);
}

/// The only project open is the deleted one: the console outlives its
/// runner, in the new dekit too.
#[test]
fn a_console_is_updated_with_its_only_runner_stopped() {
  let dekit = Dekit::new("cuz");
  let project = dekit.runner.work.path.join("deleted");
  std::fs::create_dir_all(&project).unwrap();
  let yaml = "tasks: {zulu: {cmd: [sleep, '600'], autostart: true}}\n";
  std::fs::write(project.join("dekit.yaml"), yaml).unwrap();
  let mut command = dekit.command();
  command.arg("-C").arg(&project);
  let mut console = Console::start(command);
  console.shows("zulu");
  std::fs::remove_dir_all(&project).unwrap();

  dekit.build_that_refuses();
  console.press("U");
  console.shows("new build, just now");
  console.press("\r");
  console.shows("stop 1");
  console.press("\r");
  console.shows("Updated to a new build");
  console.shows("No project is open.");
  assert!(console.child.try_wait().unwrap().is_none());
  // And a project can be opened from there.
  dekit.start_other(Path::new(DEKIT));
  console.press("P");
  console.shows("● other");
  console.press("other\r");
  console.shows("zulu");
}

/// A runner stopped from elsewhere leaves the console with none, from
/// which the project can be opened again.
#[test]
fn a_console_outlives_its_only_runner() {
  let dekit = Dekit::new("czr");
  let mut console = Console::open(&dekit);
  console.shows("bravo");
  let stop = dekit.command().args(["runner", "stop"]).output().unwrap();
  assert!(stop.status.success(), "{stop:?}");
  console.shows("Press Esc to continue");
  console.press("\x1b");
  wait_until("the console to go on", || {
    !console.text().contains("Press Esc to continue")
  });
  console.shows("No project is open.");
  console.press("A");
  console.shows("No projects are running.");
  dekit.start_other(&dekit.exe);
  console.shows("Projects (1)");
  console.shows("other");
  console.press("q");
  console.shows("Detach");
  console.press("d");
  wait_until("the console to detach", || {
    console.child.try_wait().unwrap().is_some()
  });
}

/// A build that takes the runner over and then fails has killed its
/// tasks: the console stays to say so, and starts the runner again.
#[test]
fn a_runner_that_dies_in_the_switch_is_started_again() {
  let dekit = Dekit::new("cud");
  let mut console = Console::open(&dekit);
  console.shows("bravo");
  let task = dekit.new_task_pid(None);

  dekit.build_that_dies();

  console.press("U");
  console.shows("new build, just now");
  console.press("\r");
  console.shows("could not resume the runner");
  assert_eq!(dekit.status()["status"], "failed");
  console.press("\r");
  console.shows("Updated to a new build");
  console.shows("bravo");
  dekit.new_task_pid(Some(task));
}

/// One left as it died is not started by the new console, which has
/// another to show.
#[test]
fn a_runner_that_dies_stays_so_if_it_is_skipped() {
  let dekit = Dekit::new("cuk");
  let mut console = Console::open(&dekit);
  console.shows("bravo");
  dekit.start_other(Path::new(DEKIT));
  // The first tab needs this runner. The second can keep showing the
  // remaining projects even though its selected runner is gone.
  console.press("\x01bc");
  console.show_all_projects();
  console.shows("Projects (2)");
  console.press("\x011");
  console.shows(" Tasks ");

  dekit.build_that_dies();
  console.press("U");
  console.shows("new build, just now");
  console.press("\r");
  console.shows("could not resume the runner");
  console.press("\x1b");
  console.shows("Updated to a new build");
  console.shows("Projects (1)");
  console.shows("zulu");
  assert!(!console.text().lines().next().unwrap().contains(" │ "));
  assert_eq!(dekit.status()["status"], "failed");
}

/// Puts an executable script at `path`, as a new file.
fn replace(path: &Path, script: &str) {
  use std::os::unix::fs::PermissionsExt;
  let new = path.with_extension("new");
  std::fs::write(&new, script).unwrap();
  let mode = std::fs::Permissions::from_mode(0o755);
  std::fs::set_permissions(&new, mode).unwrap();
  std::fs::rename(&new, path).unwrap();
}
