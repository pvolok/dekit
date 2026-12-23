use std::sync::{Arc, atomic::AtomicUsize};
use std::time::Duration;

use tokio::sync::mpsc::{
  UnboundedReceiver, UnboundedSender, error::TryRecvError, unbounded_channel,
};

use super::*;
use crate::kernel::deps::Cycle;
use crate::kernel::graph::SentCmd;
use crate::kernel::kernel_message::{
  DuplicateRequest, FolderDef, FolderSettings, Heard, MoveTask, Now, Place,
  Rebase, Reload, Reloaded, SetTask, TaskDescription, TaskRegistration,
  TaskSelector, TaskUpdate, Verb, WaitEvent, WaitMark, WaitTask, WaitVerdict,
  WatchedSet,
};
use crate::kernel::orchestrator::{BACKOFF_RESET, KILL_WAIT};
use crate::kernel::phase::Node;
use crate::kernel::task::{
  Effects, ExitInfo, ReadyMode, RestartMode, RunEnd, STOP_TIMEOUT, StateReason,
  TaskKind, TaskReport, TaskState,
};
use crate::kernel::task_key::{TaskKey, TaskSpaceId};
use crate::kernel::task_path::TaskPath;

/// Records commands like `RecordingTask`; reports success the moment
/// any message arrives.
struct ExitOnNotify {
  name: &'static str,
  tx: UnboundedSender<(&'static str, RecordedCmd)>,
}

impl Task for ExitOnNotify {
  fn handle_cmd(&mut self, cmd: TaskCmd, fx: &mut Effects) {
    match cmd {
      TaskCmd::Start(_) => {
        self.tx.send((self.name, RecordedCmd::Start)).unwrap();
        fx.started();
      }
      TaskCmd::Stop => {
        self.tx.send((self.name, RecordedCmd::Stop)).unwrap();
        fx.stopped(ExitInfo::code(1));
      }
      TaskCmd::Kill => {
        self.tx.send((self.name, RecordedCmd::Kill)).unwrap();
        fx.stopped(ExitInfo::signal(9));
      }
      // Never frozen by these tests.
      TaskCmd::Freeze(_) | TaskCmd::Thaw => (),
      TaskCmd::Msg(_) => fx.stopped(ExitInfo::code(0)),
    }
  }
}

/// What a listen hears of a task or folder.
struct Notice {
  from: TaskId,
  notify: TaskNotify,
  now: Option<Now>,
  after: Option<TaskId>,
}

impl Notice {
  /// Where it is now.
  fn path(&self) -> String {
    match self.now.as_ref().expect("how it is now") {
      Now::Task(task) => task.info.path.as_ref().unwrap().to_string(),
      Now::Folder(folder) => folder.path.to_string(),
    }
  }
}

/// What a listen at `path` hears, the tasks and folders there already
/// first.
fn notices_at(pc: &TaskContext, path: TaskPath) -> UnboundedReceiver<Notice> {
  let mut heard = pc.listen(TaskKey::default_space(path));
  let (tx, rx) = unbounded_channel();
  tokio::spawn(async move {
    while let Some(heard) = heard.recv().await {
      if let Heard::Notify {
        from,
        notify,
        now,
        after,
      } = heard
        && tx
          .send(Notice {
            from,
            notify,
            now,
            after,
          })
          .is_err()
      {
        break;
      }
    }
  });
  rx
}

/// `notices_at` for the whole default space.
fn notices(pc: &TaskContext) -> UnboundedReceiver<Notice> {
  notices_at(pc, TaskPath::root())
}

fn node(kernel: &Kernel, id: TaskId) -> &Node {
  kernel.graph.node(id).unwrap()
}

/// Each state change heard in the default space, as the task stood when
/// it was told: its state, and whether it was wanted and live.
fn told_states(
  pc: &TaskContext,
) -> UnboundedReceiver<(TaskId, TaskState, bool, bool)> {
  let mut heard = pc.listen(TaskKey::default_space(TaskPath::root()));
  let (tx, rx) = unbounded_channel();
  tokio::spawn(async move {
    while let Some(heard) = heard.recv().await {
      if let Heard::Notify {
        notify: TaskNotify::StateChanged,
        now: Some(Now::Task(now)),
        ..
      } = heard
      {
        let info = now.info;
        let told = (info.id, info.state, info.wanted, info.live);
        if tx.send(told).is_err() {
          break;
        }
      }
    }
  });
  rx
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum RecordedCmd {
  Start,
  Stop,
  Kill,
}

/// Test directive delivered via `TaskMsg`, reported back through Effects.
enum Report {
  Started,
  Ready,
  Stopped(ExitInfo),
}

struct RecordingTask {
  name: &'static str,
  tx: UnboundedSender<(&'static str, RecordedCmd)>,
  ctx: TaskContext,
}

impl Task for RecordingTask {
  fn handle_cmd(&mut self, cmd: TaskCmd, fx: &mut Effects) {
    match cmd {
      TaskCmd::Start(_) => {
        self.tx.send((self.name, RecordedCmd::Start)).unwrap();
        fx.started();
      }
      TaskCmd::Stop => {
        self.tx.send((self.name, RecordedCmd::Stop)).unwrap();
        fx.stopped(ExitInfo::code(0));
      }
      TaskCmd::Kill => {
        self.tx.send((self.name, RecordedCmd::Kill)).unwrap();
        fx.stopped(ExitInfo::signal(9));
      }
      TaskCmd::Thaw => (),
      TaskCmd::Freeze(number) => self.ctx.send(KernelCommand::TaskFrozen(
        number,
        Box::new(crate::test_util::frozen()),
      )),
      TaskCmd::Msg(m) => {
        if let Ok(report) = m.downcast::<Report>() {
          match *report {
            Report::Started => fx.started(),
            Report::Ready => fx.ready(),
            Report::Stopped(info) => fx.stopped(info),
          }
        }
      }
    }
  }
}

/// Records commands like `RecordingTask` but reports starting only when
/// told: stays in Starting until then, or until commanded down.
struct SilentTask {
  name: &'static str,
  tx: UnboundedSender<(&'static str, RecordedCmd)>,
}

impl Task for SilentTask {
  fn handle_cmd(&mut self, cmd: TaskCmd, fx: &mut Effects) {
    match cmd {
      TaskCmd::Start(_) => {
        self.tx.send((self.name, RecordedCmd::Start)).unwrap();
      }
      TaskCmd::Stop => {
        self.tx.send((self.name, RecordedCmd::Stop)).unwrap();
        fx.stopped(ExitInfo::code(0));
      }
      TaskCmd::Kill => {
        self.tx.send((self.name, RecordedCmd::Kill)).unwrap();
        fx.stopped(ExitInfo::signal(9));
      }
      // Never frozen by these tests.
      TaskCmd::Freeze(_) | TaskCmd::Thaw => (),
      TaskCmd::Msg(m) => {
        if let Ok(report) = m.downcast::<Report>() {
          match *report {
            Report::Started => fx.started(),
            Report::Ready => fx.ready(),
            Report::Stopped(info) => fx.stopped(info),
          }
        }
      }
    }
  }
}

/// Records commands like `RecordingTask` but never reports stopping.
struct StubbornTask {
  name: &'static str,
  tx: UnboundedSender<(&'static str, RecordedCmd)>,
  ctx: TaskContext,
}

impl Task for StubbornTask {
  fn handle_cmd(&mut self, cmd: TaskCmd, fx: &mut Effects) {
    match cmd {
      TaskCmd::Start(_) => {
        self.tx.send((self.name, RecordedCmd::Start)).unwrap();
        fx.started();
      }
      TaskCmd::Stop => {
        self.tx.send((self.name, RecordedCmd::Stop)).unwrap();
      }
      TaskCmd::Kill => {
        self.tx.send((self.name, RecordedCmd::Kill)).unwrap();
      }
      TaskCmd::Thaw => (),
      TaskCmd::Freeze(number) => self.ctx.send(KernelCommand::TaskFrozen(
        number,
        Box::new(crate::test_util::frozen()),
      )),
      TaskCmd::Msg(_) => (),
    }
  }
}

struct Fixture {
  kernel: Option<Kernel>,
  pc: TaskContext,
  rx: UnboundedReceiver<(&'static str, RecordedCmd)>,
  tx: UnboundedSender<(&'static str, RecordedCmd)>,
}

impl Fixture {
  fn new() -> Self {
    let kernel = Kernel::new();
    let pc = kernel.context();
    let (tx, rx) = unbounded_channel();
    Self {
      kernel: Some(kernel),
      pc,
      rx,
      tx,
    }
  }

  fn add(&mut self, name: &'static str, def: TaskDef) -> TaskId {
    let tx = self.tx.clone();
    let kernel = self.kernel.as_mut().unwrap();
    kernel
      .register_task(def, move |ctx| Box::new(RecordingTask { name, tx, ctx }))
  }

  fn run(&mut self) -> tokio::task::JoinHandle<()> {
    tokio::spawn(self.kernel.take().unwrap().run())
  }

  async fn recv(&mut self) -> (&'static str, RecordedCmd) {
    tokio::time::timeout(Duration::from_secs(1), self.rx.recv())
      .await
      .expect("timed out waiting for task command")
      .expect("task command channel closed")
  }

  fn assert_no_cmd(&mut self) {
    match self.rx.try_recv() {
      Ok(cmd) => panic!("unexpected task command: {cmd:?}"),
      Err(TryRecvError::Disconnected) => {
        panic!("task command channel closed")
      }
      Err(TryRecvError::Empty) => {}
    }
  }

  /// Round-trip a query so all previously sent messages are processed.
  async fn flush(&self) {
    let rx = self.pc.list_tasks(TaskSelector::all());
    tokio::time::timeout(Duration::from_secs(1), rx)
      .await
      .expect("timed out waiting for kernel query response");
  }

  async fn quit(mut self, handle: tokio::task::JoinHandle<()>) {
    self.pc.send(KernelCommand::Quit);
    // Drain commands so recording sends don't panic on a closed channel.
    let drain =
      tokio::spawn(async move { while self.rx.recv().await.is_some() {} });
    tokio::time::timeout(Duration::from_secs(2), handle)
      .await
      .expect("timed out waiting for kernel to quit")
      .unwrap();
    drain.abort();
  }
}

/// A task at `path` whose definition says it waits for `deps`.
fn needs(path: &str, deps: &str) -> TaskDef {
  let def = crate::test_util::def(&format!("{{cmd: [x], deps: [{deps}]}}"));
  TaskDef {
    def: Some(def),
    ..path_def(path)
  }
}

fn path_def(path: &str) -> TaskDef {
  TaskDef {
    path: Some(TaskPath::new(path).unwrap()),
    def: Some(crate::test_util::def("{cmd: [x]}")),
    ..Default::default()
  }
}

#[tokio::test]
async fn start_starts_and_stop_stops() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));

  fx.quit(handle).await;
}

#[tokio::test]
async fn second_task_at_same_path_is_refused() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("x"));
  let b = fx.add("b", path_def("x"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(b), None));
  fx.flush().await;
  fx.assert_no_cmd();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.quit(handle).await;
}

#[tokio::test]
async fn registration_ack_reports_the_outcome() {
  let mut fx = Fixture::new();
  let _a = fx.add("a", path_def("x"));
  let handle = fx.run();

  let taken =
    fx.pc
      .spawn_async_with_id(fx.pc.alloc_id(), path_def("x"), |_, _| async {});
  assert!(matches!(
    taken.await,
    Ok(Err(RegisterError::PathTaken(ref key))) if key.path.as_str() == "x"
  ));

  let free =
    fx.pc
      .spawn_async_with_id(fx.pc.alloc_id(), path_def("y"), |_, _| async {});
  assert_eq!(free.await, Ok(Ok(())));

  let under = fx.pc.spawn_async_with_id(
    fx.pc.alloc_id(),
    path_def("x/a"),
    |_, _| async {},
  );
  let Ok(Err(err)) = under.await else {
    panic!("expected a refusal");
  };
  assert_eq!(
    err.to_string(),
    "a task can't have tasks under it: 'x/a' is under 'x'"
  );

  fx.quit(handle).await;
}

#[tokio::test]
async fn start_pulls_dependencies_up_in_order() {
  let mut fx = Fixture::new();
  fx.add("dep", path_def("dep"));
  let app = fx.add("app", needs("app", "dep"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  fx.quit(handle).await;
}

/// A started task held back by its deps is wanted while it waits, and
/// live while they will get ready by themselves; subscribers hear both,
/// though its state stays idle. Down a chain, every task follows a dep
/// that exits or comes back, and what is heard is how the graph settled:
/// a dep started again is never heard idle and not live on its way.
#[tokio::test]
async fn a_task_waiting_on_its_deps_is_wanted_and_live_while_they_come() {
  let mut fx = Fixture::new();
  let base = fx.add("base", checked_def("base"));
  let mid = fx.add("mid", needs("mid", "base"));
  let top = fx.add("top", needs("top", "mid"));
  let mut heard = told_states(&fx.pc);
  let handle = fx.run();
  let mut told = || std::iter::from_fn(|| heard.try_recv().ok()).collect();
  let idle = |id, live| (id, TaskState::Idle, true, live);

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(top), None));
  assert_eq!(fx.recv().await, ("base", RecordedCmd::Start));
  fx.flush().await;
  let heard: Vec<_> = told();
  assert_eq!(
    heard,
    [
      (top, TaskState::Idle, true, true),
      (mid, TaskState::Idle, true, true),
      (base, TaskState::Running, true, true),
    ]
  );

  fx.pc.send_msg(base, Report::Stopped(ExitInfo::code(1)));
  fx.flush().await;
  let heard: Vec<_> = told();
  let exited = TaskState::Exited(ExitInfo::code(1));
  assert_eq!(
    heard,
    [
      (base, exited, true, false),
      idle(mid, false),
      idle(top, false)
    ]
  );

  fx.pc.send(KernelCommand::Act(
    Verb::Start,
    TaskSelector::Id(base),
    None,
  ));
  assert_eq!(fx.recv().await, ("base", RecordedCmd::Start));
  fx.flush().await;
  let heard: Vec<_> = told();
  assert_eq!(
    heard,
    [
      (base, TaskState::Running, true, true),
      idle(mid, true),
      idle(top, true),
    ]
  );

  fx.pc.send_msg(base, Report::Ready);
  assert_eq!(fx.recv().await, ("mid", RecordedCmd::Start));

  fx.quit(handle).await;
}

/// A done job needs no more of its deps: they were for its run. Once it
/// is done, a dep nothing else needs is stopped, and a task that needs
/// the job starts without it.
#[tokio::test]
async fn a_done_job_lets_its_deps_go() {
  let mut fx = Fixture::new();
  let db = fx.add("db", path_def("db"));
  let migrate = fx.add(
    "migrate",
    TaskDef {
      kind: TaskKind::Job,
      ..needs("migrate", "db")
    },
  );
  let app = fx.add("app", needs("app", "migrate"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  assert_eq!(fx.recv().await, ("db", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("migrate", RecordedCmd::Start));
  fx.pc.send_msg(migrate, Report::Stopped(ExitInfo::code(0)));
  let mut cmds = vec![fx.recv().await, fx.recv().await];
  cmds.sort();
  assert_eq!(
    cmds,
    [("app", RecordedCmd::Start), ("db", RecordedCmd::Stop)]
  );
  fx.flush().await;
  let tasks = fx.pc.list_tasks(TaskSelector::Id(db)).await;
  assert!(!tasks[0].wanted, "nothing holds db");

  // A start of app no longer reaches past the done job: db, started on
  // its own and crashed, stays as it ended.
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(db), None));
  assert_eq!(fx.recv().await, ("db", RecordedCmd::Start));
  fx.pc.send_msg(db, Report::Stopped(ExitInfo::code(1)));
  fx.flush().await;
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  fx.flush().await;
  fx.assert_no_cmd();
  let tasks = fx.pc.list_tasks(TaskSelector::Id(db)).await;
  assert_eq!(tasks[0].state, TaskState::Exited(ExitInfo::code(1)));

  fx.quit(handle).await;
}

/// A run that ended for good lets its deps go; one the kernel will
/// start again, in backoff, keeps them.
#[tokio::test]
async fn only_a_run_that_will_go_on_keeps_its_deps() {
  let mut fx = Fixture::new();
  fx.add("db", path_def("db"));
  let cache = fx.add("cache", path_def("cache"));
  let api = fx.add("api", needs("api", "db"));
  let worker = fx.add(
    "worker",
    TaskDef {
      restart: RestartMode::OnFailure,
      ..needs("worker", "cache")
    },
  );
  let handle = fx.run();
  for id in [api, worker] {
    fx.pc
      .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(id), None));
  }
  fx.flush().await;
  while fx.rx.try_recv().is_ok() {}

  // `autorestart: never`: api's run is over, and db goes.
  fx.pc.send_msg(api, Report::Stopped(ExitInfo::code(1)));
  assert_eq!(fx.recv().await, ("db", RecordedCmd::Stop));
  // In backoff, worker will run again: cache stays.
  fx.pc.send_msg(worker, Report::Stopped(ExitInfo::code(1)));
  fx.flush().await;
  fx.assert_no_cmd();
  let tasks = fx.pc.list_tasks(TaskSelector::Id(cache)).await;
  assert!(tasks[0].wanted);

  fx.quit(handle).await;
}

#[tokio::test]
async fn registering_pinned_task_starts_it() {
  let mut fx = Fixture::new();
  fx.add(
    "a",
    TaskDef {
      pinned: true,
      ..path_def("a")
    },
  );
  let handle = fx.run();

  fx.flush().await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.quit(handle).await;
}

#[tokio::test]
async fn veto_breaks_dependents_leaf_first() {
  let mut fx = Fixture::new();
  let dep = fx.add("dep", path_def("dep"));
  let app = fx.add("app", needs("app", "dep"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  // Keeping the dep down takes the dependent down first.
  fx.pc
    .send(KernelCommand::Act(Verb::Veto, TaskSelector::Id(dep), None));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Stop));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Stop));

  // The dependent stays wanted but blocked; starting the dep again brings
  // both back.
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(dep), None));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  fx.quit(handle).await;
}

#[tokio::test]
async fn start_of_dependent_releases_vetoed_dep() {
  let mut fx = Fixture::new();
  let dep = fx.add("dep", path_def("dep"));
  let app = fx.add("app", needs("app", "dep"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  // Keep the dep down: dependent breaks first.
  fx.pc
    .send(KernelCommand::Act(Verb::Veto, TaskSelector::Id(dep), None));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Stop));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Stop));

  // Starting the dependent demands the dep: it is released and both come
  // back, dep first.
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  fx.quit(handle).await;
}

#[tokio::test]
async fn start_of_dependent_revives_exited_dep() {
  let mut fx = Fixture::new();
  let dep = fx.add("dep", path_def("dep"));
  let app = fx.add("app", needs("app", "dep"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  // The dep dies on its own (restart: Never => Exited); the dependent
  // breaks and waits.
  fx.pc.send_msg(dep, Report::Stopped(ExitInfo::code(0)));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Stop));
  fx.flush().await;
  fx.assert_no_cmd();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  fx.quit(handle).await;
}

#[tokio::test]
async fn start_of_dependent_does_not_rerun_done_job() {
  let mut fx = Fixture::new();
  let job = fx.add(
    "job",
    TaskDef {
      kind: TaskKind::Job,
      ..path_def("job")
    },
  );
  let app = fx.add("app", needs("app", "job"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  assert_eq!(fx.recv().await, ("job", RecordedCmd::Start));
  fx.pc.send_msg(job, Report::Stopped(ExitInfo::code(0)));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  // Cycling the dependent leaves the completed job alone.
  fx.pc.send(KernelCommand::Act(
    Verb::Restart,
    TaskSelector::Id(app),
    None,
  ));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Stop));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));
  fx.flush().await;
  fx.assert_no_cmd();

  fx.quit(handle).await;
}

#[tokio::test]
async fn dependent_waits_for_readiness() {
  let mut fx = Fixture::new();
  let dep = fx.add(
    "dep",
    TaskDef {
      ready: ReadyMode::Reported { timeout: None },
      ..path_def("dep")
    },
  );
  let app = fx.add("app", needs("app", "dep"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Start));
  fx.flush().await;
  fx.assert_no_cmd();

  fx.pc.send_msg(dep, Report::Ready);
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  fx.quit(handle).await;
}

#[tokio::test]
async fn job_satisfies_dependents_only_when_done() {
  let mut fx = Fixture::new();
  let job = fx.add(
    "job",
    TaskDef {
      kind: TaskKind::Job,
      ..path_def("job")
    },
  );
  let app = fx.add("app", needs("app", "job"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  assert_eq!(fx.recv().await, ("job", RecordedCmd::Start));
  fx.flush().await;
  fx.assert_no_cmd();

  // The job completing successfully unblocks the dependent and does not
  // get restarted.
  fx.pc.send_msg(job, Report::Stopped(ExitInfo::code(0)));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));
  fx.flush().await;
  fx.assert_no_cmd();

  fx.quit(handle).await;
}

#[tokio::test]
async fn crash_restarts_with_backoff() {
  let mut fx = Fixture::new();
  let a = fx.add(
    "a",
    TaskDef {
      restart: RestartMode::OnFailure,
      ..path_def("a")
    },
  );
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.pc.send_msg(a, Report::Stopped(ExitInfo::code(1)));
  // Restarted after the backoff delay.
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.quit(handle).await;
}

/// A long run resets the backoff count only if the task got ready. The
/// kernel's clock is std time, so the test moves it by hand.
#[test]
fn only_a_ready_run_resets_the_backoff() {
  let mut kernel = Kernel::new();
  let id = TaskId(1);
  kernel
    .graph
    .register(
      id,
      TaskDef {
        ready: ReadyMode::Reported { timeout: None },
        restart: RestartMode::OnFailure,
        ..path_def("a")
      },
      Box::new(|_| Box::new(crate::kernel::task::TargetTask)),
      None,
    )
    .unwrap();
  let report = |kernel: &mut Kernel, report| {
    turn(
      kernel,
      KernelCommand::Act(Verb::Start, TaskSelector::Id(id), None),
    );
    kernel.graph.orch.queue(id, report);
    kernel.graph.settle();
  };
  // Three runs that fail at once, then one that stayed up, first without
  // getting ready.
  for expected in 1..=3 {
    report(&mut kernel, TaskReport::Stopped(ExitInfo::code(1)));
    assert_eq!(node(&kernel, id).attempts, expected);
  }
  for (is_ready, attempts) in [(false, 4), (true, 1)] {
    if is_ready {
      report(&mut kernel, TaskReport::Ready);
    } else {
      turn(
        &mut kernel,
        KernelCommand::Act(Verb::Start, TaskSelector::Id(id), None),
      );
    }
    kernel.graph.orch.now += BACKOFF_RESET * 2;
    stopped(&mut kernel, id, ExitInfo::code(1));
    let task = node(&kernel, id);
    assert_eq!(task.state(), TaskState::Backoff(ExitInfo::code(1)));
    assert_eq!(task.attempts, attempts, "ready: {is_ready}");
    kernel.graph.settle();
  }
  // One that stayed up and was then stopped had not failed either.
  report(&mut kernel, TaskReport::Ready);
  kernel.graph.orch.now += BACKOFF_RESET * 2;
  let restart = KernelCommand::Act(Verb::Restart, TaskSelector::Id(id), None);
  turn(&mut kernel, restart);
  assert_eq!(node(&kernel, id).attempts, 0);
}

/// A restored Running task waits on the config's ready check, which may
/// have changed since it was saved.
#[test]
fn restored_running_task_follows_the_new_ready_check() {
  let saved = snap::Task {
    last_start_secs_ago: Some(40),
    timer_ms: Some(5000),
    ..saved_task(snap::TaskState::Running {})
  };
  let secs = Duration::from_secs;
  for (ready, state, timer) in [
    (ReadyMode::Immediate, TaskState::Ready, None),
    (
      ReadyMode::Reported { timeout: None },
      TaskState::Running,
      None,
    ),
    (
      ReadyMode::Reported {
        timeout: Some(secs(60)),
      },
      TaskState::Running,
      Some(secs(20)),
    ),
    (
      ReadyMode::Reported {
        timeout: Some(secs(30)),
      },
      TaskState::Running,
      Some(Duration::ZERO),
    ),
  ] {
    let mut kernel = Kernel::new();
    kernel
      .graph
      .register(
        TaskId(1),
        TaskDef {
          ready,
          ..path_def("a")
        },
        Box::new(|_| Box::new(crate::kernel::task::TargetTask)),
        Some(&saved),
      )
      .unwrap();
    assert_eq!(node(&kernel, TaskId(1)).state(), state, "{ready:?}");
    let timer_left = kernel.graph.orch.timer(TaskId(1)).map(|(_, left)| left);
    assert_eq!(timer_left, timer, "{ready:?}");
  }
}

/// A quit's stops take at most the heaviest chain of active deps, each
/// with its grace and the kill's wait.
#[test]
fn stop_within_is_the_heaviest_active_chain() {
  let mut kernel = Kernel::new();
  let secs = Duration::from_secs;
  for (id, deps, stop_timeout, pinned) in [
    (1, "", secs(5), true),
    (2, "t1", secs(30), true),
    // Not running: nothing to stop.
    (3, "t2", secs(60), false),
    (4, "", secs(20), true),
  ] {
    kernel
      .graph
      .register(
        TaskId(id),
        TaskDef {
          stop_timeout,
          pinned,
          ..needs(&format!("t{id}"), deps)
        },
        Box::new(|_| Box::new(crate::kernel::task::TargetTask)),
        None,
      )
      .unwrap();
  }
  kernel.graph.settle();
  // t2 then t1: 30s + 10s, then 5s + 10s.
  assert_eq!(kernel.graph.orch.stop_within(), secs(55));
}

#[tokio::test]
async fn clean_exit_does_not_restart() {
  let mut fx = Fixture::new();
  let a = fx.add(
    "a",
    TaskDef {
      restart: RestartMode::OnFailure,
      ..path_def("a")
    },
  );
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.pc.send_msg(a, Report::Stopped(ExitInfo::code(0)));
  fx.flush().await;
  fx.assert_no_cmd();

  fx.quit(handle).await;
}

#[tokio::test]
async fn always_restarts_after_a_clean_exit() {
  let mut fx = Fixture::new();
  let a = fx.add(
    "a",
    TaskDef {
      restart: RestartMode::Always,
      ..path_def("a")
    },
  );
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.pc.send_msg(a, Report::Stopped(ExitInfo::code(0)));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.quit(handle).await;
}

/// A stop dekit was asked for is never a failure, whatever the exit.
#[tokio::test(start_paused = true)]
async fn commanded_stop_never_autorestarts() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  // Exits with 1 when stopped.
  let a = fx.kernel.as_mut().unwrap().register_task(
    TaskDef {
      restart: RestartMode::Always,
      ..path_def("a")
    },
    move |_| Box::new(ExitOnNotify { name: "a", tx }),
  );
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  tokio::time::advance(Duration::from_secs(60)).await;
  fx.flush().await;
  fx.assert_no_cmd();
  assert_eq!(state_of(&fx.pc, a).await, Some(TaskState::Idle));

  fx.quit(handle).await;
}

#[tokio::test]
async fn restart_cycles_task() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.pc
    .send(KernelCommand::Act(Verb::Restart, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  // Restart on a stopped, unpinned task starts it.
  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  fx.pc
    .send(KernelCommand::Act(Verb::Restart, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.quit(handle).await;
}

#[tokio::test]
async fn stop_of_leaf_keeps_it_down_until_started() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  // Nothing wants the task once the stop unpins it.
  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  fx.flush().await;
  fx.assert_no_cmd();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.quit(handle).await;
}

#[tokio::test]
async fn quit_stops_tasks_in_reverse_dependency_order() {
  let mut fx = Fixture::new();
  fx.add("dep", path_def("dep"));
  let app = fx.add("app", needs("app", "dep"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  fx.pc.send(KernelCommand::Quit);
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Stop));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Stop));
  tokio::time::timeout(Duration::from_secs(1), handle)
    .await
    .expect("timed out waiting for kernel to quit")
    .unwrap();
}

#[test]
fn registration_with_missing_dep_is_refused() {
  let mut fx = Fixture::new();
  let mut kernel = fx.kernel.take().unwrap();
  let dep_id = fx.pc.alloc_id();
  let app_id = fx.pc.alloc_id();

  // Dep not registered: the whole registration is refused, nothing is
  // claimed.
  let tx = fx.tx.clone();
  let registered = kernel.graph.add(
    INIT_TASK_ID,
    TaskRegistration {
      task_id: app_id,
      def: needs("app", "dep"),
      factory: Box::new(move |ctx| {
        Box::new(RecordingTask {
          name: "app",
          tx,
          ctx,
        })
      }),
    },
  );
  let dep = TaskKey::default_space(TaskPath::new("dep").unwrap());
  assert_eq!(registered, Err(RegisterError::MissingDep(dep)));
  assert!(kernel.graph.node(app_id).is_none());
  assert!(
    kernel
      .graph
      .tree()
      .matching(&TaskSelector::Glob(
        SpaceSelector::default_space(),
        "app".to_string()
      ))
      .is_empty()
  );

  // Dep first, then the app registers and starts behind it.
  let tx = fx.tx.clone();
  assert!(
    kernel
      .graph
      .register(
        dep_id,
        path_def("dep"),
        Box::new(move |ctx| Box::new(RecordingTask {
          name: "dep",
          tx,
          ctx
        })),
        None,
      )
      .is_ok()
  );
  let tx = fx.tx.clone();
  assert!(
    kernel
      .graph
      .register(
        app_id,
        needs("app", "dep"),
        Box::new(move |ctx| Box::new(RecordingTask {
          name: "app",
          tx,
          ctx
        })),
        None,
      )
      .is_ok()
  );
  turn(
    &mut kernel,
    KernelCommand::Act(Verb::Start, TaskSelector::Id(app_id), None),
  );
  assert_eq!(fx.rx.try_recv().unwrap(), ("dep", RecordedCmd::Start));
  assert_eq!(fx.rx.try_recv().unwrap(), ("app", RecordedCmd::Start));
}

/// A batch is listed in the order given, and a task in it can wait for
/// one that comes later. A refused task leaves no place behind, and a task
/// that names another is listed right after it.
#[tokio::test]
async fn lists_a_batch_in_the_order_given() {
  let mut fx = Fixture::new();
  let handle = fx.run();
  let pc = fx.pc.clone();

  let (tx, mut added) = unbounded_channel();
  let mut heard = notices(&pc);
  tokio::spawn(async move {
    while let Some(notice) = heard.recv().await {
      if let TaskNotify::Added = notice.notify {
        let _ = tx.send((notice.from, notice.after));
      }
    }
  });

  let registration = |id: TaskId, def: TaskDef| {
    let tx = fx.tx.clone();
    TaskRegistration {
      task_id: id,
      def,
      factory: Box::new(move |ctx| {
        Box::new(RecordingTask {
          name: "task",
          tx,
          ctx,
        })
      }),
    }
  };
  let ids: Vec<TaskId> = (0..4).map(|_| pc.alloc_id()).collect();
  let [web, api_a, db, api_b] = ids[..] else {
    unreachable!()
  };
  let results = pc
    .register_tasks(vec![
      registration(web, needs("web", "db")).into(),
      // Its id is taken.
      registration(web, path_def("gone/x")).into(),
      registration(api_a, needs("api/a", "db")).into(),
      registration(db, path_def("db")).into(),
      registration(api_b, path_def("api/b")).into(),
    ])
    .await
    .unwrap();
  let registered: Vec<bool> = results.iter().map(Result::is_ok).collect();
  assert_eq!(registered, [true, false, true, true, true]);

  // Each task is announced with the task listed before it at that time.
  let mut announced = Vec::new();
  for _ in 0..4 {
    announced.push(added.recv().await.unwrap());
  }
  assert_eq!(
    announced,
    [
      (web, None),
      (api_a, Some(web)),
      (db, Some(api_a)),
      (api_b, Some(api_a)),
    ]
  );

  let copy = pc.alloc_id();
  let def = TaskDef {
    place: Place::After(TaskPath::new("api/a").unwrap()),
    ..path_def("api/a-2")
  };
  let ack = pc.register_task(registration(copy, def));
  assert!(ack.await.unwrap().is_ok());
  assert_eq!(added.recv().await.unwrap(), (copy, Some(api_a)));
  let last = pc.alloc_id();
  let ack = pc.register_task(registration(last, path_def("gone/y")));
  assert!(ack.await.unwrap().is_ok());
  assert_eq!(added.recv().await.unwrap(), (last, Some(db)));

  let listed = ["web", "api/a", "api/a-2", "api/b", "db", "gone/y"];
  let tasks = pc
    .list_tasks(TaskSelector::Glob(
      SpaceSelector::default_space(),
      "**".to_string(),
    ))
    .await;
  let names: Vec<String> = tasks.iter().map(|task| task.name()).collect();
  assert_eq!(names, listed);

  let snapshot = freeze(&fx).await;
  let saved: Vec<&str> = snapshot
    .tasks
    .iter()
    .filter_map(|task| task.path.as_deref())
    .collect();
  assert_eq!(saved, listed);

  fx.pc.send(KernelCommand::Thaw);
  fx.quit(handle).await;
}

async fn label_of(pc: &TaskContext, id: TaskId) -> Option<String> {
  let rx = pc.list_tasks(TaskSelector::all());
  let list = tokio::time::timeout(Duration::from_secs(1), rx)
    .await
    .expect("timed out listing tasks");
  list.into_iter().find(|t| t.id == id).and_then(|t| t.label)
}

#[tokio::test]
async fn task_label_is_stored_and_updatable() {
  let mut fx = Fixture::new();
  // The label may hold characters that aren't valid in a path (spaces).
  let id = fx.add(
    "a",
    TaskDef {
      label: Some("web server".to_string()),
      ..path_def("1")
    },
  );
  let handle = fx.run();

  assert_eq!(label_of(&fx.pc, id).await.as_deref(), Some("web server"));

  fx.pc.send(KernelCommand::SetLabel(
    TaskSelector::Id(id),
    Some("renamed".to_string()),
    None,
  ));
  assert_eq!(label_of(&fx.pc, id).await.as_deref(), Some("renamed"));

  fx.quit(handle).await;
}

async fn state_of(pc: &TaskContext, id: TaskId) -> Option<TaskState> {
  let rx = pc.list_tasks(TaskSelector::all());
  let list = tokio::time::timeout(Duration::from_secs(1), rx)
    .await
    .expect("timed out listing tasks");
  list.into_iter().find(|t| t.id == id).map(|t| t.state)
}

async fn resolve_in(
  pc: &TaskContext,
  space: TaskSpaceId,
  path: &str,
) -> Option<TaskId> {
  let rx = pc.list_tasks(TaskSelector::Glob(
    SpaceSelector::One(space),
    path.to_string(),
  ));
  let tasks = tokio::time::timeout(Duration::from_secs(1), rx)
    .await
    .expect("timed out resolving path");
  tasks.first().map(|t| t.id)
}

#[tokio::test]
async fn stale_started_report_is_ignored() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));

  // A started report that was in flight when the stop landed must not
  // resurrect the task (or stop it again).
  fx.pc.send_msg(a, Report::Started);
  fx.flush().await;
  fx.assert_no_cmd();

  // The task still starts normally when demanded again.
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.quit(handle).await;
}

#[tokio::test]
async fn kill_hard_kills_and_unpins() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  // Kill skips the graceful stop; the unpin keeps the task down.
  fx.pc
    .send(KernelCommand::Act(Verb::Kill, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Kill));
  fx.flush().await;
  fx.assert_no_cmd();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.quit(handle).await;
}

#[tokio::test]
async fn dep_crash_breaks_dependents_in_order_and_recovers() {
  let mut fx = Fixture::new();
  let c = fx.add(
    "c",
    TaskDef {
      restart: RestartMode::OnFailure,
      ..path_def("c")
    },
  );
  fx.add("b", needs("b", "c"));
  let a = fx.add("a", needs("a", "b"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("c", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("b", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  // The crash breaks dependents top-down; after the backoff retry the
  // whole chain returns bottom-up.
  fx.pc.send_msg(c, Report::Stopped(ExitInfo::code(1)));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  assert_eq!(fx.recv().await, ("b", RecordedCmd::Stop));
  assert_eq!(fx.recv().await, ("c", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("b", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.quit(handle).await;
}

#[tokio::test]
async fn veto_of_leaf_dep_tears_down_chain_in_order() {
  let mut fx = Fixture::new();
  let c = fx.add("c", path_def("c"));
  fx.add("b", needs("b", "c"));
  let a = fx.add("a", needs("a", "b"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("c", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("b", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  // Keeping the deepest dep down unwinds the chain dependents-first.
  fx.pc
    .send(KernelCommand::Act(Verb::Veto, TaskSelector::Id(c), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  assert_eq!(fx.recv().await, ("b", RecordedCmd::Stop));
  assert_eq!(fx.recv().await, ("c", RecordedCmd::Stop));

  fx.quit(handle).await;
}

#[tokio::test]
async fn stop_of_required_task_bounces_it() {
  let mut fx = Fixture::new();
  let dep = fx.add("dep", path_def("dep"));
  let app = fx.add("app", needs("app", "dep"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  // The app still wants the dep, so the stop is a bounce: the dep is
  // stopped directly, the app breaks and recovers along the way. The
  // middle two land in one reconcile pass, so their order is not defined.
  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(dep), None));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Stop));
  let mut cmds = [fx.recv().await, fx.recv().await];
  cmds.sort();
  assert_eq!(
    cmds,
    [("app", RecordedCmd::Stop), ("dep", RecordedCmd::Start)]
  );
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  fx.quit(handle).await;
}

#[tokio::test]
async fn restart_of_dep_bounces_it_and_its_dependent() {
  let mut fx = Fixture::new();
  let dep = fx.add("dep", path_def("dep"));
  let app = fx.add("app", needs("app", "dep"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  // The dep is stopped directly; the dependent breaks and recovers once
  // the dep is ready again.
  fx.pc.send(KernelCommand::Act(
    Verb::Restart,
    TaskSelector::Id(dep),
    None,
  ));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Stop));
  let mut cmds = [fx.recv().await, fx.recv().await];
  cmds.sort();
  assert_eq!(
    cmds,
    [("app", RecordedCmd::Stop), ("dep", RecordedCmd::Start)]
  );
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  fx.quit(handle).await;
}

#[tokio::test]
async fn restart_pins_like_start() {
  let mut fx = Fixture::new();
  let dep = fx.add("dep", path_def("dep"));
  let app = fx.add("app", needs("app", "dep"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  fx.pc.send(KernelCommand::Act(
    Verb::Restart,
    TaskSelector::Id(dep),
    None,
  ));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Stop));
  let mut cmds = [fx.recv().await, fx.recv().await];
  cmds.sort();
  assert_eq!(
    cmds,
    [("app", RecordedCmd::Stop), ("dep", RecordedCmd::Start)]
  );
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  // The restart pinned the dep, so it survives its dependent going away.
  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(app), None));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Stop));
  fx.flush().await;
  fx.assert_no_cmd();

  fx.quit(handle).await;
}

#[tokio::test]
async fn stop_unpins_so_revival_is_temporary() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let b = fx.add("b", needs("b", "a"));
  let handle = fx.run();

  // Pin a, then stop it: the stop also unpins.
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));

  // Starting a dependent revives a, but only while b wants it.
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(b), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("b", RecordedCmd::Start));

  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(b), None));
  assert_eq!(fx.recv().await, ("b", RecordedCmd::Stop));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));

  fx.quit(handle).await;
}

#[tokio::test]
async fn remove_of_running_task_hard_kills_it() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.pc.send(KernelCommand::Remove(TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Kill));
  assert_eq!(state_of(&fx.pc, a).await, None);

  fx.quit(handle).await;
}

#[tokio::test]
async fn dead_channel_task_is_marked_exited() {
  use super::super::task::ChannelTask;

  let mut fx = Fixture::new();
  let a = fx
    .kernel
    .as_mut()
    .unwrap()
    .register_task(path_def("a"), |_| {
      let (tx, rx) = unbounded_channel();
      drop(rx);
      Box::new(ChannelTask::new(tx))
    });
  let handle = fx.run();

  // The driving future is gone; starting must not wedge in Starting.
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  fx.flush().await;
  assert_eq!(
    state_of(&fx.pc, a).await,
    Some(TaskState::Exited(ExitInfo::error()))
  );

  fx.quit(handle).await;
}

#[tokio::test(start_paused = true)]
async fn unresponsive_task_is_killed_then_given_up() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  let a = fx
    .kernel
    .as_mut()
    .unwrap()
    .register_task(path_def("a"), move |ctx| {
      Box::new(StubbornTask { name: "a", tx, ctx })
    });
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  fx.flush().await;

  // The stop is ignored: after the grace period the kernel hard-kills.
  tokio::time::advance(STOP_TIMEOUT + Duration::from_millis(1)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Kill));
  fx.flush().await;

  // The kill is also ignored: the kernel gives up so the graph (and
  // quit) can make progress. Nothing wants the task, so it stays down.
  tokio::time::advance(KILL_WAIT + Duration::from_millis(1)).await;
  fx.flush().await;
  assert_eq!(state_of(&fx.pc, a).await, Some(TaskState::Idle));

  fx.quit(handle).await;
}

/// mprocs ends its run once the console leaves; a quit the console
/// asked for keeps its graceful stops instead of turning into an exit.
#[tokio::test(start_paused = true)]
async fn mprocs_end_of_run_leaves_a_quit_under_way() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  let kernel = fx.kernel.as_mut().unwrap();
  let quitting = kernel.quitting();
  let a = kernel.register_task(path_def("a"), move |ctx| {
    Box::new(StubbornTask { name: "a", tx, ctx })
  });
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  // The console's quit, taken before it leaves.
  fx.pc.send(KernelCommand::Quit);
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  fx.flush().await;
  crate::mprocs::mprocs::end_run(&fx.pc, &quitting);
  fx.flush().await;

  // The task keeps its whole grace period.
  tokio::time::advance(STOP_TIMEOUT - Duration::from_millis(1)).await;
  fx.flush().await;
  fx.assert_no_cmd();
  assert!(!handle.is_finished());
  tokio::time::advance(Duration::from_millis(2)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Kill));

  tokio::time::advance(KILL_WAIT + Duration::from_millis(1)).await;
  tokio::time::timeout(Duration::from_secs(1), handle)
    .await
    .expect("timed out waiting for kernel to quit")
    .unwrap();
}

/// A console that leaves without quitting still ends the run, gracefully.
#[tokio::test]
async fn mprocs_end_of_run_quits_when_nothing_has() {
  let mut fx = Fixture::new();
  let quitting = fx.kernel.as_ref().unwrap().quitting();
  let a = fx.add("a", path_def("a"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  crate::mprocs::mprocs::end_run(&fx.pc, &quitting);
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  tokio::time::timeout(Duration::from_secs(1), handle)
    .await
    .expect("timed out waiting for kernel to quit")
    .unwrap();
}

#[tokio::test]
async fn stop_while_starting_stops_it() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  let a = fx
    .kernel
    .as_mut()
    .unwrap()
    .register_task(path_def("a"), move |_| {
      Box::new(SilentTask { name: "a", tx })
    });
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  // Still Starting: the stop must reach the task, not wait for it to
  // finish starting.
  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  fx.flush().await;
  assert_eq!(state_of(&fx.pc, a).await, Some(TaskState::Idle));

  fx.quit(handle).await;
}

#[tokio::test]
async fn restart_while_starting_bounces_it() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  let a = fx
    .kernel
    .as_mut()
    .unwrap()
    .register_task(path_def("a"), move |_| {
      Box::new(SilentTask { name: "a", tx })
    });
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.pc
    .send(KernelCommand::Act(Verb::Restart, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.quit(handle).await;
}

#[tokio::test(start_paused = true)]
async fn start_during_stop_grace_survives_give_up() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  let a = fx
    .kernel
    .as_mut()
    .unwrap()
    .register_task(path_def("a"), move |ctx| {
      Box::new(StubbornTask { name: "a", tx, ctx })
    });
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));

  // Change of mind while the stop grace is running.
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  fx.flush().await;
  fx.assert_no_cmd();

  // The stop is ignored: hard kill, then give-up. The start intent
  // survives both; the task comes back instead of wedging.
  tokio::time::advance(STOP_TIMEOUT + Duration::from_millis(1)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Kill));
  tokio::time::advance(KILL_WAIT + Duration::from_millis(1)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  // Quit must wind the stubborn task down through both graces again.
  fx.pc.send(KernelCommand::Quit);
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  tokio::time::advance(STOP_TIMEOUT + Duration::from_millis(1)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Kill));
  tokio::time::advance(KILL_WAIT + Duration::from_millis(1)).await;
  tokio::time::timeout(Duration::from_secs(1), handle)
    .await
    .expect("timed out waiting for kernel to quit")
    .unwrap();
}

/// A job's success queued in the step where the reconciler would stop it
/// lands it in Done, never stopped: a step applies its effects before it
/// drives anything.
#[tokio::test]
async fn job_success_beats_stop_decided_in_same_step() {
  let mut kernel = Kernel::new();
  let (tx, mut rx) = unbounded_channel();
  let recording = |name: &'static str| {
    let tx = tx.clone();
    move |ctx| -> Box<dyn Task> { Box::new(RecordingTask { name, tx, ctx }) }
  };
  let d = kernel.register_task(path_def("d"), recording("d"));
  let j = kernel.register_task(
    TaskDef {
      kind: TaskKind::Job,
      ..needs("j", "d")
    },
    recording("j"),
  );
  let step = |kernel: &mut Kernel, command| {
    kernel.dispatch(KernelMessage {
      from: INIT_TASK_ID,
      command,
    });
    kernel.graph.settle();
  };
  step(
    &mut kernel,
    KernelCommand::Act(Verb::Start, TaskSelector::Id(j), None),
  );
  assert_eq!(rx.try_recv().unwrap(), ("d", RecordedCmd::Start));
  assert_eq!(rx.try_recv().unwrap(), ("j", RecordedCmd::Start));

  // j's success is in the step that stops its dep, which breaks j's
  // support: the success must win, and j is never told to stop.
  let done = TaskReport::Stopped(ExitInfo::code(0));
  kernel.graph.orch.queue(j, done);
  step(
    &mut kernel,
    KernelCommand::Act(Verb::Stop, TaskSelector::Id(d), None),
  );
  assert_eq!(rx.try_recv().unwrap(), ("d", RecordedCmd::Stop));
  let told: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
  assert!(
    !told.iter().any(|(name, _)| *name == "j"),
    "j was told {told:?}"
  );
  assert_eq!(node(&kernel, j).state(), TaskState::Done(ExitInfo::code(0)));
}

#[tokio::test]
async fn explain_reports_block_reason() {
  let mut fx = Fixture::new();
  fx.add(
    "dep",
    TaskDef {
      ready: ReadyMode::Reported { timeout: None },
      ..path_def("dep")
    },
  );
  fx.add("base", path_def("base"));
  let app = fx.add("app", needs("app", "dep, base"));
  for user in ["c-user", "a-user", "b-user"] {
    fx.add(user, needs(user, "app"));
  }
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  let mut started = vec![fx.recv().await, fx.recv().await];
  started.sort();
  assert_eq!(
    started,
    [("base", RecordedCmd::Start), ("dep", RecordedCmd::Start)]
  );

  let rx = fx.pc.explain(TaskSelector::Id(app));
  let mut explains = tokio::time::timeout(Duration::from_secs(1), rx)
    .await
    .unwrap();
  assert_eq!(explains.len(), 1);
  let explain = explains.pop().unwrap();
  assert_eq!(explain.name, "app");
  assert_eq!(explain.state, TaskState::Idle);
  assert!(explain.wanted);
  // Wanted but blocked: the dep has not reported ready yet.
  assert!(!explain.supported);
  assert!(explain.pinned);
  assert!(!explain.vetoed);
  // In list order: without an order, as the tasks were created.
  assert_eq!(explain.required_by, ["c-user", "a-user", "b-user"]);
  assert_eq!(explain.deps.len(), 2);
  assert_eq!(explain.deps[0].name, "dep");
  assert_eq!(explain.deps[0].state, TaskState::Running);
  assert!(explain.deps[0].wanted);
  assert!(!explain.deps[0].satisfied);
  assert_eq!(explain.deps[1].name, "base");
  assert!(explain.deps[1].satisfied);

  fx.quit(handle).await;
}

fn tagged_def(path: &str, tag: &str) -> TaskDef {
  TaskDef {
    path: Some(TaskPath::new(path).unwrap()),
    tags: vec![tag.to_string()],
    ..Default::default()
  }
}

/// The task reports, between steps, that it stopped.
fn stopped(kernel: &mut Kernel, id: TaskId, info: ExitInfo) {
  kernel.graph.orch.queue(id, TaskReport::Stopped(info));
  kernel.graph.orch.take_report();
}

/// Dispatch one command synchronously and settle, like the runtime loop.
fn turn(kernel: &mut Kernel, command: KernelCommand) {
  let _ = kernel.dispatch(KernelMessage {
    from: INIT_TASK_ID,
    command,
  });
  kernel.graph.settle();
}

fn turn_matching(
  kernel: &mut Kernel,
  make: impl FnOnce(Option<tokio::sync::oneshot::Sender<usize>>) -> KernelCommand,
) -> usize {
  let (tx, mut rx) = tokio::sync::oneshot::channel();
  turn(kernel, make(Some(tx)));
  rx.try_recv()
    .expect("ack not answered in the same dispatch")
}

fn pinned(kernel: &Kernel, id: TaskId) -> bool {
  kernel.graph.pinned(id)
}

#[test]
fn glob_selector_pins_exactly_the_matches() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let ab = fx.add("ab", path_def("ab"));
  let b = fx.add("b", path_def("b"));
  let mut kernel = fx.kernel.take().unwrap();

  let n = turn_matching(&mut kernel, |ack| {
    KernelCommand::Act(
      Verb::Start,
      TaskSelector::Glob(SpaceSelector::default_space(), "a".to_string()),
      ack,
    )
  });
  assert_eq!(n, 1);
  assert!(pinned(&kernel, a));
  assert!(!pinned(&kernel, ab));
  assert!(!pinned(&kernel, b));

  let n = turn_matching(&mut kernel, |ack| {
    KernelCommand::Act(
      Verb::Start,
      TaskSelector::Glob(SpaceSelector::default_space(), "*".to_string()),
      ack,
    )
  });
  assert_eq!(n, 3);
  assert!(pinned(&kernel, ab));
  assert!(pinned(&kernel, b));
}

#[test]
fn tag_and_all_selectors() {
  let mut fx = Fixture::new();
  let a = fx.add("a", tagged_def("a", "web"));
  let b = fx.add("b", tagged_def("b", "web"));
  let c = fx.add("c", path_def("c"));
  let mut kernel = fx.kernel.take().unwrap();

  let n = turn_matching(&mut kernel, |ack| {
    KernelCommand::Act(
      Verb::Start,
      TaskSelector::Tag(SpaceSelector::default_space(), "web".to_string()),
      ack,
    )
  });
  assert_eq!(n, 2);
  assert!(pinned(&kernel, a));
  assert!(pinned(&kernel, b));
  assert!(!pinned(&kernel, c));

  let n = turn_matching(&mut kernel, |ack| {
    KernelCommand::Act(Verb::Stop, TaskSelector::all(), ack)
  });
  assert_eq!(n, 3);
  assert!(!pinned(&kernel, a));
  assert!(!pinned(&kernel, b));

  let n = turn_matching(&mut kernel, |ack| {
    KernelCommand::Act(
      Verb::Start,
      TaskSelector::Tag(SpaceSelector::default_space(), "nope".to_string()),
      ack,
    )
  });
  assert_eq!(n, 0);
  assert!(!pinned(&kernel, a));
}

#[test]
fn id_selector_matches_only_a_live_task() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let never_registered = fx.pc.alloc_id();
  let mut kernel = fx.kernel.take().unwrap();

  let n = turn_matching(&mut kernel, |ack| {
    KernelCommand::Act(Verb::Start, TaskSelector::Id(a), ack)
  });
  assert_eq!(n, 1);
  assert!(pinned(&kernel, a));

  turn(
    &mut kernel,
    KernelCommand::Remove(TaskSelector::Id(a), None),
  );
  let n = turn_matching(&mut kernel, |ack| {
    KernelCommand::Act(Verb::Start, TaskSelector::Id(a), ack)
  });
  assert_eq!(n, 0);
  assert!(!pinned(&kernel, a));

  // Unlike bare `Start`, the selector never pre-pins an id that has
  // not registered yet.
  let n = turn_matching(&mut kernel, |ack| {
    KernelCommand::Act(Verb::Start, TaskSelector::Id(never_registered), ack)
  });
  assert_eq!(n, 0);
  assert!(!pinned(&kernel, never_registered));
}

#[test]
fn commands_on_a_removed_id_leave_no_edges() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let b = fx.add("b", path_def("b"));
  let mut kernel = fx.kernel.take().unwrap();

  turn(
    &mut kernel,
    KernelCommand::Remove(TaskSelector::Id(a), None),
  );

  turn(
    &mut kernel,
    KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None),
  );
  assert!(!pinned(&kernel, a));
  turn(
    &mut kernel,
    KernelCommand::Act(Verb::Restart, TaskSelector::Id(a), None),
  );
  assert!(!pinned(&kernel, a));

  assert!(!kernel.graph.orch.has_edge(b, a));
  kernel.graph.check_deps();
}

#[tokio::test]
async fn spaces_keep_paths_separate() {
  let mut kernel = Kernel::new();
  let pc = kernel.context();
  let default_id = kernel.register_task(path_def("same"), |_| {
    Box::new(crate::kernel::task::TargetTask)
  });
  let mut dekit_def = path_def("same");
  dekit_def.space = TaskSpaceId::dekit();
  let dekit_id = kernel
    .register_task(dekit_def, |_| Box::new(crate::kernel::task::TargetTask));
  let handle = tokio::spawn(kernel.run());

  let default = pc.list_tasks(TaskSelector::all()).await;
  assert_eq!(default.len(), 1);
  assert_eq!(default[0].id, default_id);

  let dekit = pc
    .list_tasks(TaskSelector::Glob(
      SpaceSelector::One(TaskSpaceId::dekit()),
      "**".to_string(),
    ))
    .await;
  assert_eq!(dekit.len(), 1);
  assert_eq!(dekit[0].id, dekit_id);

  pc.send(KernelCommand::Quit);
  handle.await.unwrap();
}

#[test]
fn selectors_are_space_local() {
  let mut kernel = Kernel::new();
  let mut default_def = path_def("same");
  default_def.tags.push("tagged".to_string());
  let default_id = kernel
    .register_task(default_def, |_| Box::new(crate::kernel::task::TargetTask));
  let mut dekit_def = path_def("same");
  dekit_def.tags.push("tagged".to_string());
  dekit_def.space = TaskSpaceId::dekit();
  let dekit_id = kernel
    .register_task(dekit_def, |_| Box::new(crate::kernel::task::TargetTask));

  assert_eq!(
    kernel.graph.tree().matching(&TaskSelector::Tag(
      SpaceSelector::default_space(),
      "tagged".to_string(),
    )),
    vec![default_id]
  );
  assert_eq!(
    kernel.graph.tree().matching(&TaskSelector::Glob(
      SpaceSelector::One(TaskSpaceId::dekit()),
      "same".to_string(),
    )),
    vec![dekit_id]
  );
}

#[tokio::test]
async fn default_context_cannot_register_reserved_task() {
  let kernel = Kernel::new();
  let pc = kernel.context();
  let handle = tokio::spawn(kernel.run());
  let task_id = pc.alloc_id();
  let ack = pc.spawn_async_with_id(
    task_id,
    TaskDef {
      space: TaskSpaceId::dekit(),
      path: Some(TaskPath::new("console").unwrap()),
      ..Default::default()
    },
    |_, _| async {},
  );

  assert!(ack.await.unwrap().is_err());
  assert_eq!(resolve_in(&pc, TaskSpaceId::dekit(), "console").await, None);

  pc.send(KernelCommand::Quit);
  handle.await.unwrap();
}

#[tokio::test]
async fn reserved_task_controls_its_space() {
  let mut kernel = Kernel::new();
  let pc = kernel.context();
  let mut provider_def = path_def("console");
  provider_def.space = TaskSpaceId::dekit();
  let provider = kernel
    .register_task(provider_def, |_| Box::new(crate::kernel::task::TargetTask));
  let provider_pc = kernel.graph.context(provider);
  let handle = tokio::spawn(kernel.run());

  pc.send(KernelCommand::Remove(TaskSelector::Id(provider), None));
  let (tx, rx) = tokio::sync::oneshot::channel();
  pc.send(KernelCommand::Act(
    Verb::Start,
    TaskSelector::Id(provider),
    Some(tx),
  ));
  assert_eq!(rx.await.unwrap(), 0);
  assert_eq!(
    resolve_in(&pc, TaskSpaceId::dekit(), "console").await,
    Some(provider)
  );

  let child = provider_pc.alloc_id();
  let ack = provider_pc.spawn_async_with_id(
    child,
    TaskDef {
      space: TaskSpaceId::dekit(),
      path: Some(TaskPath::new("consoles/main").unwrap()),
      ..Default::default()
    },
    |_, mut rx| async move { while rx.recv().await.is_some() {} },
  );
  assert!(ack.await.unwrap().is_ok());
  provider_pc.send(KernelCommand::Remove(TaskSelector::Id(child), None));
  provider_pc.send(KernelCommand::Remove(TaskSelector::Id(provider), None));
  assert_eq!(resolve_in(&pc, TaskSpaceId::dekit(), "console").await, None);

  pc.send(KernelCommand::Quit);
  handle.await.unwrap();
}

/// Registers a recording task with the kernel already running.
fn add_live(fx: &Fixture, name: &'static str, def: TaskDef) -> TaskId {
  let tx = fx.tx.clone();
  fx.pc.register(
    def,
    Box::new(move |ctx| Box::new(RecordingTask { name, tx, ctx })),
  )
}

async fn move_task(pc: &TaskContext, from: &str, to: &str) {
  let (reply, rx) = tokio::sync::oneshot::channel();
  pc.send(KernelCommand::Move(
    MoveTask {
      space: TaskSpaceId::default_space(),
      from: TaskPath::new(from).unwrap(),
      to: TaskPath::new(to).unwrap(),
      place: Place::Last,
    },
    reply,
  ));
  assert_eq!(rx.await.unwrap(), Ok(1));
}

/// The set as `(name, active)` pairs.
fn names(set: Vec<SetTask>) -> Vec<(String, bool)> {
  set.into_iter().map(|t| (t.name, t.active)).collect()
}

async fn next_set(
  watch: &mut UnboundedReceiver<WatchedSet>,
) -> Vec<(String, bool)> {
  let set = tokio::time::timeout(Duration::from_secs(1), watch.recv())
    .await
    .expect("timed out waiting for the set")
    .expect("set watch closed");
  names(set.tasks)
}

fn set(tasks: &[(&str, bool)]) -> Vec<(String, bool)> {
  tasks.iter().map(|(n, a)| (n.to_string(), *a)).collect()
}

#[tokio::test]
async fn a_set_watch_reports_activity_changes() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let b = fx.add("b", path_def("b"));
  let handle = fx.run();

  let mut watch = fx.pc.watch_set(vec![TaskSelector::all()]);
  assert_eq!(
    next_set(&mut watch).await,
    set(&[("a", false), ("b", false)])
  );

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  assert_eq!(
    next_set(&mut watch).await,
    set(&[("a", true), ("b", false)])
  );

  // A restart is active throughout: nothing to report.
  fx.pc
    .send(KernelCommand::Act(Verb::Restart, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.flush().await;
  assert!(watch.try_recv().is_err(), "a restart was reported");

  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  assert_eq!(
    next_set(&mut watch).await,
    set(&[("a", false), ("b", false)])
  );
  let _ = b;

  fx.quit(handle).await;
}

#[tokio::test]
async fn a_set_watch_follows_its_selectors() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("web/a"));
  let api = TaskDef {
    def: Some(crate::test_util::def("{cmd: [api]}")),
    ..tagged_def("api", "backend")
  };
  fx.add("api", api);
  fx.add("other", path_def("other"));
  let handle = fx.run();

  let web = TaskSelector::Glob(SpaceSelector::default_space(), "web/**".into());
  let backend =
    TaskSelector::Tag(SpaceSelector::default_space(), "backend".into());
  let mut watch = fx.pc.watch_set(vec![web.clone(), backend, web]);
  // The union, each task once.
  assert_eq!(
    next_set(&mut watch).await,
    set(&[("web/a", false), ("api", false)])
  );

  // Added where the glob looks.
  let b = add_live(&fx, "b", path_def("web/b"));
  assert_eq!(
    next_set(&mut watch).await,
    set(&[("web/a", false), ("web/b", false), ("api", false)])
  );

  // Renamed: still in, under its new name.
  move_task(&fx.pc, "web/b", "web/c").await;
  assert_eq!(
    next_set(&mut watch).await,
    set(&[("web/a", false), ("web/c", false), ("api", false)])
  );

  // Moved out of the glob.
  move_task(&fx.pc, "web/a", "a").await;
  assert_eq!(
    next_set(&mut watch).await,
    set(&[("web/c", false), ("api", false)])
  );

  // Retagged: out of the tag.
  let (tx, rx) = tokio::sync::oneshot::channel();
  let retag = update_to("{label: api, type: job, cmd: [x]}");
  fx.pc.send(KernelCommand::Update(
    TaskSelector::Glob(SpaceSelector::default_space(), "api".into()),
    retag,
    tx,
  ));
  assert_eq!(rx.await.unwrap(), Ok(1));
  assert_eq!(next_set(&mut watch).await, set(&[("web/c", false)]));

  fx.pc.send(KernelCommand::Remove(TaskSelector::Id(b), None));
  assert_eq!(next_set(&mut watch).await, set(&[]));

  // Changes elsewhere aren't reported.
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.flush().await;
  assert!(watch.try_recv().is_err(), "a change outside was reported");

  fx.quit(handle).await;
}

#[tokio::test]
async fn listen_replays_existing_tasks() {
  let kernel = Kernel::new();
  let pc = kernel.context();
  let a = pc.register(
    path_def("a"),
    Box::new(|_| Box::new(super::super::task::TargetTask)),
  );
  let other = pc.register(
    path_def("b/c"),
    Box::new(|_| Box::new(super::super::task::TargetTask)),
  );
  let sibling = pc.register(
    path_def("b/d"),
    Box::new(|_| Box::new(super::super::task::TargetTask)),
  );
  let handle = tokio::spawn(kernel.run());

  let mut rx = notices_at(&pc, TaskPath::new("b").unwrap());
  pc.list_tasks(TaskSelector::all()).await;

  let mut replayed = HashSet::new();
  for _ in 0..2 {
    let notice = tokio::time::timeout(Duration::from_secs(1), rx.recv())
      .await
      .unwrap()
      .unwrap();
    assert!(matches!(notice.notify, TaskNotify::Added));
    replayed.insert((notice.from, notice.path()));
  }
  assert_eq!(
    replayed,
    HashSet::from([(other, "b/c".to_string()), (sibling, "b/d".to_string()),])
  );
  assert!(!replayed.iter().any(|(from, _)| *from == a));
  assert!(rx.try_recv().is_err(), "each task is replayed once");

  pc.send(KernelCommand::Quit);
  handle.await.unwrap();
}

// ---- Upgrade freeze / thaw / restore ----

async fn try_freeze(fx: &Fixture) -> Result<KernelSnapshot, String> {
  let (tx, rx) = tokio::sync::oneshot::channel();
  fx.pc.send(KernelCommand::Freeze(tx));
  tokio::time::timeout(Duration::from_secs(1), rx)
    .await
    .expect("timed out waiting for the freeze")
    .expect("freeze reply dropped")
}

async fn freeze(fx: &Fixture) -> KernelSnapshot {
  try_freeze(fx).await.expect("freeze refused")
}

#[tokio::test]
async fn freeze_defers_intent_until_thaw() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  let snapshot = freeze(&fx).await;
  assert_eq!(snapshot.tasks.len(), 1);
  assert_eq!(snapshot.tasks[0].state, snap::TaskState::Ready {});
  assert!(snapshot.tasks[0].pinned);

  // Intent waits; reads still work.
  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None));
  fx.flush().await;
  fx.assert_no_cmd();

  fx.pc.send(KernelCommand::Thaw);
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));

  fx.quit(handle).await;
}

#[tokio::test]
async fn second_freeze_is_refused_and_reports_still_apply() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  let _first = freeze(&fx).await;
  assert!(
    try_freeze(&fx).await.is_err(),
    "a second freeze must be refused"
  );

  // A task exit reported while frozen lands in the graph without any
  // driving (no restart command goes out).
  let task_ctx = TaskContext::new(
    std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(100)),
    std::sync::Arc::default(),
    Default::default(),
    a,
    fx.pc.sender_for_tests(),
  );
  task_ctx.send(KernelCommand::Report(
    1,
    TaskReport::Stopped(ExitInfo::code(1)),
  ));
  fx.flush().await;
  fx.assert_no_cmd();
  let tasks = fx.pc.list_tasks(TaskSelector::Id(a)).await;
  assert_eq!(tasks[0].state, TaskState::Exited(ExitInfo::code(1)));

  fx.pc.send(KernelCommand::Thaw);
  fx.quit(handle).await;
}

#[tokio::test]
async fn freeze_is_refused_while_shutting_down() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  let a = fx
    .kernel
    .as_mut()
    .unwrap()
    .register_task(path_def("a"), move |ctx| {
      Box::new(StubbornTask { name: "a", tx, ctx })
    });
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  // The stubborn task keeps the quit in progress.
  fx.pc.send(KernelCommand::Quit);
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));

  let err = try_freeze(&fx).await.unwrap_err();
  assert!(err.contains("shutting down"), "{err}");

  // Nothing froze: dropping the task lets the quit finish.
  fx.pc.send(KernelCommand::Remove(TaskSelector::Id(a), None));
  tokio::time::timeout(Duration::from_secs(2), handle)
    .await
    .expect("timed out waiting for kernel to quit")
    .unwrap();
}

/// Counts the saves a quit makes.
fn count_saves(fx: &mut Fixture) -> Arc<AtomicUsize> {
  let saves = Arc::new(AtomicUsize::new(0));
  let counter = saves.clone();
  fx.kernel.as_mut().unwrap().save_on_quit(Box::new(move |_| {
    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Ok(())
  }));
  saves
}

#[tokio::test]
async fn quit_saves_and_quit_without_save_does_not() {
  for save in [true, false] {
    let mut fx = Fixture::new();
    let a = fx.add("a", path_def("a"));
    let saves = count_saves(&mut fx);
    let handle = fx.run();
    fx.pc
      .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
    assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

    fx.pc.send(if save {
      KernelCommand::Quit
    } else {
      KernelCommand::QuitWithoutSave
    });
    assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
    tokio::time::timeout(Duration::from_secs(2), handle)
      .await
      .expect("timed out waiting for kernel to quit")
      .unwrap();
    assert_eq!(
      saves.load(std::sync::atomic::Ordering::SeqCst),
      usize::from(save)
    );
  }
}

#[tokio::test]
async fn quit_without_save_drops_a_save_under_way() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  // Never answers the freeze, so the quit's save waits on it.
  let a = fx
    .kernel
    .as_mut()
    .unwrap()
    .register_task(path_def("a"), move |_| {
      Box::new(SilentTask { name: "a", tx })
    });
  let saves = count_saves(&mut fx);
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.pc.send(KernelCommand::Quit);
  fx.flush().await;
  fx.assert_no_cmd();

  fx.pc.send(KernelCommand::QuitWithoutSave);
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  tokio::time::timeout(Duration::from_secs(2), handle)
    .await
    .expect("timed out waiting for kernel to quit")
    .unwrap();
  assert_eq!(saves.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// Sends as the task `from` does.
fn send_from(fx: &Fixture, from: TaskId, command: KernelCommand) {
  let sender = fx.pc.sender_for_tests();
  sender.send(KernelMessage { from, command }).unwrap();
}

/// A task that answers nothing.
fn mute(name: &str) -> TaskRegistration {
  struct Mute;
  impl Task for Mute {
    fn handle_cmd(&mut self, _cmd: TaskCmd, _fx: &mut Effects) {}
  }
  TaskRegistration {
    task_id: TaskId(100),
    def: TaskDef {
      def: Some(crate::test_util::def("{cmd: [x]}")),
      ..path_def(name)
    },
    factory: Box::new(|_| Box::new(Mute)),
  }
}

/// A task whose handler is gone has ended, and is carried across as that.
#[tokio::test]
async fn a_freeze_does_not_wait_for_a_handler_that_is_gone() {
  let mut fx = Fixture::new();
  let gone = fx.kernel.as_mut().unwrap().register_task(
    TaskDef {
      def: Some(crate::test_util::def("{cmd: [x]}")),
      pinned: true,
      ..path_def("gone")
    },
    |_| {
      let (tx, mut rx) = unbounded_channel();
      // Takes the start, and no more.
      tokio::spawn(async move { rx.recv().await });
      Box::new(crate::kernel::task::ChannelTask::new(tx))
    },
  );
  let handle = fx.run();
  fx.flush().await;
  assert_eq!(state_of(&fx.pc, gone).await, Some(TaskState::Starting));

  let snapshot = freeze(&fx).await;
  let [task] = &snapshot.tasks[..] else {
    panic!("one task");
  };
  assert_eq!(
    task.state,
    snap::TaskState::Exited(ExitInfo::error().into())
  );
  assert_eq!(task.process.instance, None);

  fx.pc.send(KernelCommand::Thaw);
  fx.quit(handle).await;
}

/// One that goes while the others answer is not waited for either.
#[tokio::test]
async fn a_handler_that_goes_during_a_freeze_is_not_waited_for() {
  let mut fx = Fixture::new();
  let kernel = fx.kernel.as_mut().unwrap();
  kernel.register_task_registration(mute("a")).unwrap();
  let handle = fx.run();
  let (tx, rx) = tokio::sync::oneshot::channel();
  fx.pc.send(KernelCommand::Freeze(tx));
  send_from(&fx, TaskId(100), KernelCommand::HandlerGone);
  assert_eq!(rx.await.unwrap().unwrap().tasks.len(), 1);
  fx.pc.send(KernelCommand::Thaw);
  fx.quit(handle).await;
}

/// A quit saves the tasks that did not freeze in time too, without their
/// screens.
#[tokio::test(start_paused = true)]
async fn a_quit_saves_a_task_that_did_not_freeze() {
  let mut fx = Fixture::new();
  let kernel = fx.kernel.as_mut().unwrap();
  kernel.register_task_registration(mute("a")).unwrap();
  let (saved, mut saves) = unbounded_channel();
  kernel.save_on_quit(Box::new(move |snapshot| {
    saved.send(snapshot.tasks.len()).unwrap();
    Ok(())
  }));
  let handle = fx.run();
  fx.pc.send(KernelCommand::Quit);
  handle.await.unwrap();
  assert_eq!(saves.recv().await, Some(1));
}

/// An upgrade refused because a quit is saving still sends its thaw.
#[tokio::test(start_paused = true)]
async fn a_refused_upgrade_does_not_undo_a_quit() {
  let mut fx = Fixture::new();
  let kernel = fx.kernel.as_mut().unwrap();
  kernel.register_task_registration(mute("a")).unwrap();
  let saves = count_saves(&mut fx);
  let handle = fx.run();
  fx.pc.send(KernelCommand::Quit);
  fx.flush().await;
  assert!(try_freeze(&fx).await.is_err());
  fx.pc.send(KernelCommand::Thaw);
  tokio::time::timeout(Duration::from_secs(3600), handle)
    .await
    .expect("the quit was lost")
    .unwrap();
  assert_eq!(saves.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// What a run the kernel gave up on comes to is not the next run's.
#[tokio::test]
async fn a_report_of_an_earlier_run_is_ignored() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let handle = fx.run();
  for verb in [Verb::Start, Verb::Restart] {
    fx.pc
      .send(KernelCommand::Act(verb, TaskSelector::Id(a), None));
  }
  for cmd in [RecordedCmd::Start, RecordedCmd::Stop, RecordedCmd::Start] {
    assert_eq!(fx.recv().await, ("a", cmd));
  }
  let end = |run| {
    let end = TaskReport::Stopped(ExitInfo::code(1));
    send_from(&fx, a, KernelCommand::Report(run, end));
  };
  end(1);
  assert_eq!(state_of(&fx.pc, a).await, Some(TaskState::Ready));
  end(2);
  assert_eq!(
    state_of(&fx.pc, a).await,
    Some(TaskState::Exited(ExitInfo::code(1)))
  );
  fx.quit(handle).await;
}

/// Killing again tells the task again, and gives it no more time.
#[test]
fn killing_again_does_not_extend_the_wait() {
  let mut kernel = Kernel::new();
  let a = kernel.register_task(path_def("a"), |_| {
    struct Deathless;
    impl Task for Deathless {
      fn handle_cmd(&mut self, cmd: TaskCmd, fx: &mut Effects) {
        if let TaskCmd::Start(_) = cmd {
          fx.started();
        }
      }
    }
    Box::new(Deathless)
  });
  let act = |kernel: &mut Kernel, verb| {
    turn(kernel, KernelCommand::Act(verb, TaskSelector::Id(a), None));
  };
  act(&mut kernel, Verb::Start);
  act(&mut kernel, Verb::Kill);
  let timer = kernel.graph.orch.timer(a);
  kernel.graph.orch.now += Duration::from_secs(1);
  kernel.graph.sent.clear();
  act(&mut kernel, Verb::Kill);
  assert_eq!(kernel.graph.sent, [(a, SentCmd::Kill)]);
  let left = |timer: Option<(u64, Duration)>| timer.unwrap();
  let (epoch, wait) = left(timer);
  assert_eq!(
    left(kernel.graph.orch.timer(a)),
    (epoch, wait - Duration::from_secs(1))
  );
}

#[tokio::test]
async fn a_late_answer_to_an_earlier_freeze_is_ignored() {
  struct Mute;
  impl Task for Mute {
    fn handle_cmd(&mut self, _cmd: TaskCmd, _fx: &mut Effects) {}
  }
  let mut fx = Fixture::new();
  let a = fx
    .kernel
    .as_mut()
    .unwrap()
    .register_task(path_def("a"), |_| Box::new(Mute));
  let handle = fx.run();
  let task_ctx = TaskContext::new(
    std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(100)),
    std::sync::Arc::default(),
    Default::default(),
    a,
    fx.pc.sender_for_tests(),
  );

  // Freeze 1 never hears back (as if it timed out) and is thawed.
  let (tx, _first) = tokio::sync::oneshot::channel();
  fx.pc.send(KernelCommand::Freeze(tx));
  fx.pc.send(KernelCommand::Thaw);

  let (tx, mut second) = tokio::sync::oneshot::channel();
  fx.pc.send(KernelCommand::Freeze(tx));
  task_ctx.send(KernelCommand::TaskFrozen(
    1,
    Box::new(crate::test_util::frozen()),
  ));
  fx.flush().await;
  assert!(
    second.try_recv().is_err(),
    "a stale answer completed freeze 2"
  );

  task_ctx.send(KernelCommand::TaskFrozen(
    2,
    Box::new(crate::test_util::frozen()),
  ));
  let snapshot = tokio::time::timeout(Duration::from_secs(1), second)
    .await
    .expect("timed out waiting for the freeze")
    .unwrap()
    .unwrap();
  assert_eq!(snapshot.tasks.len(), 1);

  fx.pc.send(KernelCommand::Thaw);
  fx.quit(handle).await;
}

#[tokio::test]
async fn thawed_intent_is_handled_one_message_at_a_time() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let handle = fx.run();
  let _ = freeze(&fx).await;

  // Settled one message at a time, as without the freeze, the start
  // happens before the stop undoes it.
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None));
  fx.flush().await;
  fx.assert_no_cmd();

  fx.pc.send(KernelCommand::Thaw);
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));

  fx.quit(handle).await;
}

#[tokio::test]
async fn stopping_task_keeps_its_deadline_in_the_snapshot() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  let a = fx
    .kernel
    .as_mut()
    .unwrap()
    .register_task(path_def("a"), move |ctx| {
      Box::new(StubbornTask { name: "a", tx, ctx })
    });
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));

  let snapshot = freeze(&fx).await;
  let task = &snapshot.tasks[0];
  assert_eq!(task.state, snap::TaskState::Stopping {});
  let remaining = task.timer_ms.expect("stop grace remaining");
  assert!(remaining > 0 && remaining <= STOP_TIMEOUT.as_millis() as u64);

  fx.pc.send(KernelCommand::Thaw);
  // The stubborn task would hold quit for the whole grace; drop it.
  fx.pc.send(KernelCommand::Remove(TaskSelector::Id(a), None));
  fx.quit(handle).await;
}

/// The definition a task was saved with.
fn saved_def(saved: &snap::Task) -> crate::spec::Def {
  let base = crate::spec::TaskLayer::from_flat(&saved.base).unwrap();
  crate::spec::Def::of(base).unwrap()
}

#[tokio::test]
async fn restore_rebuilds_graph_and_drives_only_what_changed() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let b = fx.add("b", needs("b", "a"));
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(b), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("b", RecordedCmd::Start));
  let snapshot = freeze(&fx).await;
  fx.pc.send(KernelCommand::Thaw);
  fx.quit(handle).await;

  // A new kernel from the snapshot: both tasks are Ready already, so
  // nothing is started; b is pinned and requires a.
  let mut restored = Fixture::new();
  let tasks = snapshot
    .tasks
    .iter()
    .map(|saved| {
      let name: &'static str = if saved.id == a.0 { "a" } else { "b" };
      let tx = restored.tx.clone();
      let def = TaskDef {
        path: saved.path.as_deref().map(|p| TaskPath::new(p).unwrap()),
        def: Some(saved_def(saved)),
        pinned: saved.pinned,
        ..Default::default()
      };
      (
        Some(saved),
        Registration::Task(Box::new(TaskRegistration {
          task_id: TaskId(saved.id),
          def,
          factory: Box::new(move |ctx| {
            Box::new(RecordingTask { name, tx, ctx })
          }),
        })),
      )
    })
    .collect();
  restored
    .kernel
    .as_mut()
    .unwrap()
    .restore(snapshot.next_task_id, tasks)
    .unwrap();
  let handle = restored.run();
  restored.flush().await;
  restored.assert_no_cmd();

  let explain = restored.pc.explain(TaskSelector::Id(b)).await;
  assert_eq!(explain[0].state, TaskState::Ready);
  assert!(explain[0].pinned);
  assert_eq!(explain[0].deps.len(), 1);

  // Dropping the pin now stops b first, then a: the edges survived.
  restored
    .pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(b), None));
  assert_eq!(restored.recv().await, ("b", RecordedCmd::Stop));
  assert_eq!(restored.recv().await, ("a", RecordedCmd::Stop));
  restored.quit(handle).await;
}

fn ready_timeout_def(path: &str, restart: RestartMode) -> TaskDef {
  TaskDef {
    ready: ReadyMode::Reported {
      timeout: Some(Duration::from_secs(5)),
    },
    restart,
    ..path_def(path)
  }
}

#[tokio::test(start_paused = true)]
async fn not_ready_in_time_stops_and_stays_exited() {
  let mut fx = Fixture::new();
  let a = fx.add("a", ready_timeout_def("a", RestartMode::Never));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.flush().await;
  assert_eq!(state_of(&fx.pc, a).await, Some(TaskState::Running));

  tokio::time::advance(Duration::from_secs(5)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  fx.flush().await;
  // Still pinned, but a failed start with `never` is not retried.
  match state_of(&fx.pc, a).await {
    Some(TaskState::Exited(info)) => assert!(info.ready_timeout),
    other => panic!("expected a failed exit, got {other:?}"),
  }
  fx.assert_no_cmd();

  // A start runs it again, with a fresh timeout.
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.flush().await;
  assert_eq!(state_of(&fx.pc, a).await, Some(TaskState::Running));

  fx.quit(handle).await;
}

#[tokio::test(start_paused = true)]
async fn not_ready_in_time_backs_off_and_retries_on_failure() {
  let mut fx = Fixture::new();
  let a = fx.add("a", ready_timeout_def("a", RestartMode::OnFailure));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.flush().await;

  tokio::time::advance(Duration::from_secs(5)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  fx.flush().await;
  // The backoff says why: not ready in time.
  assert_eq!(
    state_of(&fx.pc, a).await,
    Some(TaskState::Backoff(ExitInfo {
      ready_timeout: true,
      ..ExitInfo::code(0)
    }))
  );
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  // The uptime of a start that never got ready does not reset the count.
  tokio::time::advance(Duration::from_secs(5)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  fx.flush().await;
  let graph_attempts = fx.pc.explain(TaskSelector::Id(a)).await[0].attempts;
  assert_eq!(graph_attempts, 2);

  fx.quit(handle).await;
}

#[tokio::test(start_paused = true)]
async fn ready_in_time_is_not_failed() {
  let mut fx = Fixture::new();
  let a = fx.add("a", ready_timeout_def("a", RestartMode::Never));
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  tokio::time::advance(Duration::from_secs(4)).await;
  fx.pc.send_msg(a, Report::Ready);
  fx.flush().await;
  tokio::time::advance(Duration::from_secs(10)).await;
  fx.flush().await;
  fx.assert_no_cmd();
  assert_eq!(state_of(&fx.pc, a).await, Some(TaskState::Ready));

  fx.quit(handle).await;
}

#[tokio::test(start_paused = true)]
async fn start_during_a_failed_stop_brings_it_back() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  let a = fx
    .kernel
    .as_mut()
    .unwrap()
    .register_task(ready_timeout_def("a", RestartMode::Never), move |ctx| {
      Box::new(StubbornTask { name: "a", tx, ctx })
    });
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  tokio::time::advance(Duration::from_secs(5)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));

  // Had the stop finished first, this start would revive the task; it
  // must do the same while the stop is still under way.
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  fx.flush().await;
  fx.assert_no_cmd();
  tokio::time::advance(STOP_TIMEOUT + Duration::from_millis(1)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Kill));
  tokio::time::advance(KILL_WAIT + Duration::from_millis(1)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  fx.pc.send(KernelCommand::Remove(TaskSelector::Id(a), None));
  fx.quit(handle).await;
}

#[tokio::test(start_paused = true)]
async fn failed_stop_that_gives_up_still_lands_as_failed() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  let a = fx
    .kernel
    .as_mut()
    .unwrap()
    .register_task(ready_timeout_def("a", RestartMode::Never), move |ctx| {
      Box::new(StubbornTask { name: "a", tx, ctx })
    });
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  tokio::time::advance(Duration::from_secs(5)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  tokio::time::advance(STOP_TIMEOUT + Duration::from_millis(1)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Kill));
  tokio::time::advance(KILL_WAIT + Duration::from_millis(1)).await;
  fx.flush().await;
  match state_of(&fx.pc, a).await {
    Some(TaskState::Exited(info)) => assert!(info.ready_timeout),
    other => panic!("expected a failed exit, got {other:?}"),
  }
  fx.assert_no_cmd();

  fx.quit(handle).await;
}

#[tokio::test(start_paused = true)]
async fn stop_timeout_is_per_task() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  let a = fx.kernel.as_mut().unwrap().register_task(
    TaskDef {
      stop_timeout: Duration::from_secs(2),
      ..path_def("a")
    },
    move |ctx| Box::new(StubbornTask { name: "a", tx, ctx }),
  );
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  fx.flush().await;
  tokio::time::advance(Duration::from_millis(1990)).await;
  fx.flush().await;
  fx.assert_no_cmd();
  tokio::time::advance(Duration::from_millis(20)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Kill));

  fx.pc.send(KernelCommand::Remove(TaskSelector::Id(a), None));
  fx.quit(handle).await;
}

#[tokio::test(start_paused = true)]
async fn snapshot_carries_the_ready_timeout_and_a_failed_start() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  let a = fx.kernel.as_mut().unwrap().register_task(
    TaskDef {
      stop_timeout: Duration::from_secs(3),
      ..ready_timeout_def("a", RestartMode::Never)
    },
    move |ctx| Box::new(StubbornTask { name: "a", tx, ctx }),
  );
  let job = fx.add(
    "job",
    TaskDef {
      kind: TaskKind::Job,
      ..path_def("job")
    },
  );
  let handle = fx.run();

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.flush().await;
  let snapshot = freeze(&fx).await;
  let task = &snapshot.tasks[0];
  assert_eq!(task.state, snap::TaskState::Running {});
  assert!(task.timer_ms.is_some_and(|ms| ms > 0 && ms <= 5000));
  assert!(!task.start_failed);
  assert_eq!(snapshot.tasks[1].id, job.0);
  fx.pc.send(KernelCommand::Thaw);

  tokio::time::advance(Duration::from_secs(5)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  fx.flush().await;
  let snapshot = freeze(&fx).await;
  assert_eq!(snapshot.tasks[0].state, snap::TaskState::Stopping {});
  assert!(snapshot.tasks[0].start_failed);
  fx.pc.send(KernelCommand::Thaw);

  fx.pc.send(KernelCommand::Remove(TaskSelector::Id(a), None));
  fx.quit(handle).await;
}

// ---- Restore against a changed config ----

fn saved_task(state: snap::TaskState) -> snap::Task {
  snap::Task {
    last_start_secs_ago: Some(40),
    timer_ms: Some(4000),
    ..crate::test_util::saved_task("a", "{cmd: [a]}", state)
  }
}

/// A task comes back in the state it was saved in, with the time it had
/// left there, whatever its next run is to be.
#[test]
fn restore_keeps_the_state() {
  let ok = || ExitInfo::code(0).into();
  let fail = || ExitInfo::code(1).into();
  let late = || {
    let late = ExitInfo {
      ready_timeout: true,
      ..ExitInfo::code(1)
    };
    late.into()
  };
  use snap::TaskState::*;
  for (state, start_failed, timer_ms) in [
    (Idle {}, false, None),
    (Starting {}, false, None),
    (Ready {}, false, None),
    (Stopping {}, false, Some(4000)),
    (Stopping {}, true, Some(4000)),
    (Backoff(fail()), false, Some(4000)),
    (Backoff(late()), false, Some(4000)),
    (Done(ok()), false, None),
    (Exited(fail()), false, None),
    (Exited(late()), false, None),
  ] {
    let saved = snap::Task {
      start_failed,
      timer_ms,
      ..saved_task(state)
    };
    let mut kernel = Kernel::new();
    kernel
      .graph
      .register(
        TaskId(1),
        TaskDef {
          def: Some(saved_def(&saved)),
          ..path_def("a")
        },
        Box::new(|_| Box::new(crate::kernel::task::TargetTask)),
        Some(&saved),
      )
      .unwrap();
    let again = saved::snapshot(&kernel.graph, HashMap::new());
    let again = &again.tasks[0];
    assert_eq!(
      (&again.state, again.start_failed, again.timer_ms),
      (&state, start_failed, timer_ms)
    );
  }
}

// ---- Quit bound ----

/// The bound is read in the dispatch that begins the quit: a task a
/// timeout starts just before it counts, and one it would start just
/// after never runs.
#[test]
fn quit_bound_is_read_from_the_graph_the_quit_begins_on() {
  let grace = Duration::from_secs(300);
  for timeout_first in [true, false] {
    let mut kernel = Kernel::new();
    let db = kernel.register_task(
      TaskDef {
        restart: RestartMode::OnFailure,
        stop_timeout: grace,
        pinned: true,
        ..path_def("db")
      },
      |_| Box::new(crate::kernel::task::TargetTask),
    );
    kernel.graph.settle();
    stopped(&mut kernel, db, ExitInfo::code(1));
    kernel.graph.settle();
    let (epoch, _) = kernel.graph.orch.timer(db).expect("backing off");
    kernel.graph.sent.clear();

    let (reply, mut rx) = tokio::sync::oneshot::channel();
    let quit = KernelCommand::QuitWithin { save: true, reply };
    let timeout = KernelCommand::StateTimeout(db, epoch);
    if timeout_first {
      turn(&mut kernel, timeout);
      turn(&mut kernel, quit);
      assert_eq!(rx.try_recv().unwrap(), grace + KILL_WAIT);
    } else {
      turn(&mut kernel, quit);
      turn(&mut kernel, timeout);
      assert_eq!(rx.try_recv().unwrap(), Duration::ZERO);
      assert_eq!(node(&kernel, db).state(), TaskState::Idle);
      assert!(!kernel.graph.sent.contains(&(db, SentCmd::Start)));
    }
  }
}

/// A quit that arrives while a quit is saving is covered by it, and still
/// answers its bound.
#[tokio::test]
async fn a_quit_during_a_save_is_answered() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  // Never answers the freeze, so the save waits on it; stays Starting.
  let a = fx
    .kernel
    .as_mut()
    .unwrap()
    .register_task(path_def("a"), move |_| {
      Box::new(SilentTask { name: "a", tx })
    });
  let _saves = count_saves(&mut fx);
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  let within = SAVE_TIMEOUT + STOP_TIMEOUT + KILL_WAIT;
  for _ in 0..2 {
    let (reply, rx) = tokio::sync::oneshot::channel();
    fx.pc.send(KernelCommand::QuitWithin { save: true, reply });
    let answer = tokio::time::timeout(Duration::from_secs(1), rx)
      .await
      .expect("quit bound not answered")
      .unwrap();
    assert_eq!(answer, within);
  }
  fx.assert_no_cmd();

  fx.pc.send(KernelCommand::QuitWithoutSave);
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  tokio::time::timeout(Duration::from_secs(2), handle)
    .await
    .expect("timed out waiting for kernel to quit")
    .unwrap();
}

// ---- State timers ----

/// The shell holds one timer per task: a task that keeps restarting
/// under a long ready timeout leaves none behind.
#[tokio::test(start_paused = true)]
async fn a_task_holds_at_most_one_timer() {
  let mut kernel = Kernel::new();
  let a = kernel.register_task(
    TaskDef {
      ready: ReadyMode::Reported {
        timeout: Some(Duration::from_secs(3600)),
      },
      restart: RestartMode::Always,
      pinned: true,
      ..path_def("a")
    },
    |_| Box::new(crate::kernel::task::TargetTask),
  );
  let step = |kernel: &mut Kernel, timers: &mut StateTimers, command| {
    let seq = kernel.graph.logs().seq();
    let _ = kernel.dispatch(KernelMessage { from: a, command });
    kernel.after_dispatch(timers, seq);
    (timers.queue.len(), timers.keys.len())
  };
  let mut timers = StateTimers::new();
  let seq = kernel.graph.logs().seq();
  kernel.after_dispatch(&mut timers, seq);
  for run in 1..=10 {
    // Running, under its ready timeout.
    assert_eq!(node(&kernel, a).state(), TaskState::Running);
    assert_eq!((timers.queue.len(), timers.keys.len()), (1, 1));
    // Ready ends the ready timeout.
    let ready = KernelCommand::Report(run, TaskReport::Ready);
    assert_eq!(step(&mut kernel, &mut timers, ready), (0, 0));
    // The exit backs off; its timeout starts the task again.
    let exit =
      KernelCommand::Report(run, TaskReport::Stopped(ExitInfo::code(0)));
    assert_eq!(step(&mut kernel, &mut timers, exit), (1, 1));
    let (epoch, _) = kernel.graph.orch.timer(a).unwrap();
    let timeout = KernelCommand::StateTimeout(a, epoch);
    assert_eq!(step(&mut kernel, &mut timers, timeout), (1, 1));
  }
}

// ---- Up ----

fn autostart() -> TaskSelector {
  TaskSelector::Tag(SpaceSelector::default_space(), "autostart".to_string())
}

async fn up(fx: &Fixture) -> usize {
  let (tx, rx) = tokio::sync::oneshot::channel();
  fx.pc
    .send(KernelCommand::Act(Verb::Up, autostart(), Some(tx)));
  tokio::time::timeout(Duration::from_secs(1), rx)
    .await
    .expect("up not answered")
    .unwrap()
}

/// Finding #2: `up` on a project that is up leaves a done job and its
/// dependent alone.
#[tokio::test]
async fn up_twice_leaves_a_done_job_and_its_dependent_alone() {
  let mut fx = Fixture::new();
  let setup = fx.add(
    "setup",
    TaskDef {
      kind: TaskKind::Job,
      ..tagged_def("setup", "autostart")
    },
  );
  let db = fx.add(
    "db",
    TaskDef {
      tags: vec!["autostart".to_string()],
      ..needs("db", "setup")
    },
  );
  let handle = fx.run();

  assert_eq!(up(&fx).await, 2);
  assert_eq!(fx.recv().await, ("setup", RecordedCmd::Start));
  fx.pc.send_msg(setup, Report::Stopped(ExitInfo::code(0)));
  assert_eq!(fx.recv().await, ("db", RecordedCmd::Start));
  fx.flush().await;

  for _ in 0..2 {
    assert_eq!(up(&fx).await, 2);
    fx.flush().await;
    fx.assert_no_cmd();
  }
  assert_eq!(
    state_of(&fx.pc, setup).await,
    Some(TaskState::Done(ExitInfo::code(0)))
  );
  assert_eq!(state_of(&fx.pc, db).await, Some(TaskState::Ready));

  fx.quit(handle).await;
}

/// Unchanged: a start that targets a done job, by tag too, runs it again
/// (and bounces its dependent while it does).
#[tokio::test]
async fn start_by_tag_reruns_a_done_job() {
  let mut fx = Fixture::new();
  let setup = fx.add(
    "setup",
    TaskDef {
      kind: TaskKind::Job,
      ..tagged_def("setup", "autostart")
    },
  );
  fx.add(
    "db",
    TaskDef {
      tags: vec!["autostart".to_string()],
      ..needs("db", "setup")
    },
  );
  let handle = fx.run();
  up(&fx).await;
  assert_eq!(fx.recv().await, ("setup", RecordedCmd::Start));
  fx.pc.send_msg(setup, Report::Stopped(ExitInfo::code(0)));
  assert_eq!(fx.recv().await, ("db", RecordedCmd::Start));

  fx.pc
    .send(KernelCommand::Act(Verb::Start, autostart(), None));
  let mut cmds = vec![fx.recv().await, fx.recv().await];
  cmds.sort();
  assert_eq!(
    cmds,
    [("db", RecordedCmd::Stop), ("setup", RecordedCmd::Start)]
  );

  fx.quit(handle).await;
}

/// `up` starts what crashed: a task backing off retries now, and an
/// exited one runs again.
#[test]
fn up_retries_a_crashed_autostart_task() {
  let mut kernel = Kernel::new();
  let add = |kernel: &mut Kernel, path, restart| {
    kernel.register_task(
      TaskDef {
        restart,
        ..tagged_def(path, "autostart")
      },
      |_| Box::new(crate::kernel::task::TargetTask),
    )
  };
  let backoff = add(&mut kernel, "backoff", RestartMode::OnFailure);
  let exited = add(&mut kernel, "exited", RestartMode::Never);
  turn(&mut kernel, KernelCommand::Act(Verb::Up, autostart(), None));
  for id in [backoff, exited] {
    stopped(&mut kernel, id, ExitInfo::code(1));
  }
  kernel.graph.settle();
  assert_eq!(
    node(&kernel, backoff).state(),
    TaskState::Backoff(ExitInfo::code(1))
  );
  assert_eq!(
    node(&kernel, exited).state(),
    TaskState::Exited(ExitInfo::code(1))
  );
  kernel.graph.sent.clear();

  turn(&mut kernel, KernelCommand::Act(Verb::Up, autostart(), None));
  for id in [backoff, exited] {
    assert!(kernel.graph.sent.contains(&(id, SentCmd::Start)), "{id:?}");
    assert_eq!(node(&kernel, id).state(), TaskState::Ready);
  }
}

/// `up` starts the tasks saved as started once: it consumes the saved
/// pins, so a task stopped afterwards stays stopped on the next `up`.
#[test]
fn up_starts_saved_pins_once() {
  let mut kernel = Kernel::new();
  let add = |kernel: &mut Kernel, def| {
    kernel.register_task(def, |_| Box::new(crate::kernel::task::TargetTask))
  };
  let saved = |path| TaskDef {
    saved_pin: true,
    ..path_def(path)
  };
  let a = add(&mut kernel, saved("a"));
  let b = add(&mut kernel, saved("b"));
  let auto = add(&mut kernel, tagged_def("auto", "autostart"));
  let other = add(&mut kernel, path_def("other"));
  kernel.graph.settle();
  // Restored idle: nothing starts before `up`.
  assert!(kernel.graph.sent.is_empty());
  assert!(node(&kernel, a).saved_pin);

  let up = |kernel: &mut Kernel| {
    turn_matching(kernel, |ack| KernelCommand::Act(Verb::Up, autostart(), ack))
  };
  assert_eq!(up(&mut kernel), 3);
  for id in [a, b, auto] {
    assert!(pinned(&kernel, id), "{id:?}");
    assert_eq!(node(&kernel, id).state(), TaskState::Ready);
    assert!(!node(&kernel, id).saved_pin);
  }
  assert_eq!(node(&kernel, other).state(), TaskState::Idle);

  turn(
    &mut kernel,
    KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None),
  );
  kernel.graph.sent.clear();
  assert_eq!(up(&mut kernel), 1);
  assert_eq!(node(&kernel, a).state(), TaskState::Idle);
  assert!(kernel.graph.sent.is_empty());
}

/// The latest wish wins: stopping a task before `up` drops its saved pin.
#[test]
fn a_stop_before_up_clears_the_saved_pin() {
  let mut kernel = Kernel::new();
  let a = kernel.register_task(
    TaskDef {
      saved_pin: true,
      ..path_def("a")
    },
    |_| Box::new(crate::kernel::task::TargetTask),
  );
  turn(
    &mut kernel,
    KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None),
  );
  assert!(!node(&kernel, a).saved_pin);
  let matched = turn_matching(&mut kernel, |ack| {
    KernelCommand::Act(Verb::Up, autostart(), ack)
  });
  assert_eq!(matched, 0);
  assert_eq!(node(&kernel, a).state(), TaskState::Idle);
  assert!(kernel.graph.sent.is_empty());
}

/// A live upgrade is the same session: the saved pin comes back from the
/// snapshot and is written into the next one.
#[test]
fn saved_pin_is_carried_through_a_snapshot() {
  let saved = snap::Task {
    saved_pin: true,
    ..saved_task(snap::TaskState::Idle {})
  };
  let mut kernel = Kernel::new();
  kernel
    .graph
    .register(
      TaskId(1),
      path_def("a"),
      Box::new(|_| Box::new(crate::kernel::task::TargetTask)),
      Some(&saved),
    )
    .unwrap();
  assert!(node(&kernel, TaskId(1)).saved_pin);
  let frozen = HashMap::from([(TaskId(1), crate::test_util::frozen())]);
  let snapshot = saved::snapshot(&kernel.graph, frozen);
  assert!(snapshot.tasks[0].saved_pin);
}

async fn described(pc: &TaskContext) -> Vec<TaskDescription> {
  pc.describe(TaskSelector::all()).await
}

/// An update to a job labeled `label`, tagged `t`, with these deps.
fn update(deps: &str, label: &str) -> Box<TaskUpdate> {
  update_to(&format!(
    "{{label: {label}, type: job, cmd: [x], tags: [t], deps: {deps}}}"
  ))
}

/// An update that sets all that `yaml` says.
fn update_to(yaml: &str) -> Box<TaskUpdate> {
  Box::new(TaskUpdate {
    here: crate::test_util::layer(yaml),
    was: None,
    restart_running: false,
  })
}

/// An update while a task is getting ready leaves that run getting ready
/// as it started to; the next run gets ready the new way.
#[tokio::test]
async fn an_update_while_getting_ready_applies_from_the_next_start() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  let api = fx.kernel.as_mut().unwrap().register_task(
    TaskDef {
      def: Some(crate::test_util::def("{cmd: [api]}")),
      ..path_def("api")
    },
    move |_| Box::new(SilentTask { name: "api", tx }),
  );
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(api), None));
  assert_eq!(fx.recv().await, ("api", RecordedCmd::Start));

  let (tx, rx) = tokio::sync::oneshot::channel();
  let reported = update_to("{label: api, cmd: [x], ready: {log: up}}");
  fx.pc
    .send(KernelCommand::Update(TaskSelector::Id(api), reported, tx));
  assert_eq!(rx.await.unwrap(), Ok(1));
  fx.pc.send_msg(api, Report::Started);
  fx.flush().await;
  assert_eq!(state_of(&fx.pc, api).await, Some(TaskState::Ready));

  fx.pc.send(KernelCommand::Act(
    Verb::Restart,
    TaskSelector::Id(api),
    None,
  ));
  assert_eq!(fx.recv().await, ("api", RecordedCmd::Stop));
  assert_eq!(fx.recv().await, ("api", RecordedCmd::Start));
  fx.pc.send_msg(api, Report::Started);
  fx.flush().await;
  assert_eq!(state_of(&fx.pc, api).await, Some(TaskState::Running));

  fx.quit(handle).await;
}

/// A run keeps what it started from: an update during it is the next
/// run's, and a snapshot carries both definitions.
#[tokio::test]
async fn a_run_keeps_its_definition_through_an_update() {
  let mut fx = Fixture::new();
  let api = fx.add(
    "api",
    TaskDef {
      def: Some(crate::test_util::def("{cmd: [api]}")),
      ..path_def("api")
    },
  );
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(api), None));
  assert_eq!(fx.recv().await, ("api", RecordedCmd::Start));
  fx.flush().await;

  let (tx, rx) = tokio::sync::oneshot::channel();
  let slow = update_to("{label: v2, cmd: [x], stop: {timeout: 60s}}");
  fx.pc
    .send(KernelCommand::Update(TaskSelector::Id(api), slow, tx));
  assert_eq!(rx.await.unwrap(), Ok(1));
  fx.flush().await;
  let snapshot = freeze(&fx).await;
  let task = &snapshot.tasks[0];
  assert_eq!(task.changes.label(), Some("v2"));
  assert_eq!(task.base.argv(), Some(vec!["api".into()]));
  assert_eq!(
    task.run_spec.as_ref().unwrap().argv(),
    Some(vec!["api".into()])
  );
  fx.pc.send(KernelCommand::Thaw);

  fx.pc.send(KernelCommand::Act(
    Verb::Restart,
    TaskSelector::Id(api),
    None,
  ));
  assert_eq!(fx.recv().await, ("api", RecordedCmd::Stop));
  assert_eq!(fx.recv().await, ("api", RecordedCmd::Start));
  fx.flush().await;
  let snapshot = freeze(&fx).await;
  let task = &snapshot.tasks[0];
  assert_eq!(task.run_spec, None, "the run is the definition now");
  fx.pc.send(KernelCommand::Thaw);

  fx.quit(handle).await;
}

/// A copy is made from the original's definition, after it, with its
/// deps, and is the runner's own; one that can't be registered is refused, not reported done.
#[tokio::test]
async fn a_copy_is_made_from_the_definition() {
  let mut fx = Fixture::new();
  let db = fx.add("db", path_def("db"));
  let make_copy: crate::kernel::kernel_message::MakeCopy =
    std::sync::Arc::new(|task_id, key, def: crate::spec::Def| {
      Ok(TaskRegistration {
        task_id,
        def: TaskDef {
          path: key.map(|key| key.path),
          label: def.spec().label.clone(),
          def: Some(def),
          ..TaskDef::default()
        },
        factory: Box::new(|_| Box::new(crate::kernel::task::TargetTask)),
      })
    });
  let api = fx.add(
    "api",
    TaskDef {
      def: Some(crate::test_util::def("{cmd: [api], deps: [db]}")),
      origin: Some(crate::test_util::source("api")),
      make_copy: Some(make_copy),
      ..path_def("api")
    },
  );
  let handle = fx.run();
  let copy = |path: &str, here| {
    let (tx, rx) = tokio::sync::oneshot::channel();
    fx.pc.send(KernelCommand::Duplicate(
      TaskSelector::Id(api),
      Box::new(DuplicateRequest {
        label: Some("API 2".into()),
        path: Some(TaskPath::new(path).unwrap()),
        here,
        start: false,
      }),
      tx,
    ));
    rx
  };
  assert_eq!(copy("api2", None).await.unwrap(), Ok(1));
  let tasks = described(&fx.pc).await;
  let names: Vec<String> = tasks.iter().map(|t| t.info.name()).collect();
  assert_eq!(names, ["db", "api", "api2"]);
  assert_eq!(tasks[2].info.label.as_deref(), Some("API 2"));
  let copied = tasks[2].entry().unwrap();
  assert_eq!(copied.argv(), Some(vec!["api".into()]));
  assert_eq!(copied.strings("deps"), ["db"]);
  assert_eq!(tasks[2].origin, None);
  assert_eq!(tasks[2].changed_here(), ["label"]);
  // A copy of it that has something else set, in one step.
  let other = crate::test_util::layer("{cmd: [other], label: O}");
  assert_eq!(copy("api3", Some(other)).await.unwrap(), Ok(1));
  let tasks = described(&fx.pc).await;
  let api3 = tasks.iter().find(|t| t.info.name() == "api3").unwrap();
  assert_eq!(
    api3.entry(),
    Some(crate::test_util::spec(
      "{label: O, cmd: [other], deps: [db]}"
    ))
  );
  assert_eq!(api3.origin, None);
  assert!(matches!(
    copy("db", None).await.unwrap(),
    Err(RegisterError::PathTaken(_))
  ));
  // A task with no definition has none to copy.
  let (tx, rx) = tokio::sync::oneshot::channel();
  fx.pc.send(KernelCommand::Duplicate(
    TaskSelector::Id(db),
    Box::new(DuplicateRequest {
      label: None,
      path: None,
      here: None,
      start: false,
    }),
    tx,
  ));
  assert_eq!(rx.await.unwrap(), Err(RegisterError::NoDefinition));

  fx.pc.send(KernelCommand::Remove(TaskSelector::all(), None));
  fx.quit(handle).await;
}

/// A running job edited into a service still ends as a job, done for
/// what needs it; it is a service from its next start.
#[tokio::test]
async fn a_running_job_edited_into_a_service_ends_as_a_job() {
  let mut fx = Fixture::new();
  let migrate = fx.add(
    "migrate",
    TaskDef {
      kind: TaskKind::Job,
      def: Some(crate::test_util::def("{cmd: [migrate]}")),
      ..path_def("migrate")
    },
  );
  let handle = fx.run();
  fx.pc.send(KernelCommand::Act(
    Verb::Start,
    TaskSelector::Id(migrate),
    None,
  ));
  assert_eq!(fx.recv().await, ("migrate", RecordedCmd::Start));

  let (tx, rx) = tokio::sync::oneshot::channel();
  let service = update_to("{label: migrate, cmd: [x]}");
  fx.pc.send(KernelCommand::Update(
    TaskSelector::Id(migrate),
    service,
    tx,
  ));
  assert_eq!(rx.await.unwrap(), Ok(1));
  fx.pc.send_msg(migrate, Report::Stopped(ExitInfo::code(0)));
  fx.flush().await;
  assert!(matches!(
    state_of(&fx.pc, migrate).await,
    Some(TaskState::Done(_))
  ));

  fx.pc.send(KernelCommand::Act(
    Verb::Start,
    TaskSelector::Id(migrate),
    None,
  ));
  assert_eq!(fx.recv().await, ("migrate", RecordedCmd::Start));
  fx.flush().await;
  let tasks = described(&fx.pc).await;
  assert_eq!(tasks[0].info.kind, TaskKind::Service);

  fx.quit(handle).await;
}

/// An update made from a definition the task no longer has is refused:
/// it would undo the change in between.
#[tokio::test]
async fn an_update_from_another_definition_is_refused() {
  let mut fx = Fixture::new();
  // Nothing is set on it.
  let was = crate::spec::TaskLayer::default();
  let api = fx.add(
    "api",
    TaskDef {
      def: Some(crate::test_util::def("{cmd: [api]}")),
      ..path_def("api")
    },
  );
  let handle = fx.run();

  for (label, result) in [("A", Ok(1)), ("B", Err(RegisterError::Changed))] {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut redefined = update("[]", label);
    redefined.was = Some(was.clone());
    fx.pc
      .send(KernelCommand::Update(TaskSelector::Id(api), redefined, tx));
    assert_eq!(rx.await.unwrap(), result);
  }
  let tasks = described(&fx.pc).await;
  assert_eq!(tasks[0].info.label.as_deref(), Some("A"));
  // Nor one that is gone.
  let (tx, rx) = tokio::sync::oneshot::channel();
  let mut redefined = update("[]", "C");
  redefined.was = Some(was);
  fx.pc.send(KernelCommand::Update(
    TaskSelector::Id(TaskId(999)),
    redefined,
    tx,
  ));
  assert_eq!(rx.await.unwrap(), Err(RegisterError::Changed));

  fx.quit(handle).await;
}

/// A task redefined in place keeps its id and place; its deps are
/// replaced, and one that needs the task is refused with nothing changed,
/// as is one with no definition.
#[tokio::test]
async fn update_redefines_in_place_and_refuses_a_cycle() {
  let mut fx = Fixture::new();
  let db = fx.add(
    "db",
    TaskDef {
      def: None,
      ..path_def("db")
    },
  );
  let cache = fx.add(
    "cache",
    TaskDef {
      def: Some(crate::test_util::def("{cmd: [cache]}")),
      ..path_def("cache")
    },
  );
  let api = fx.add(
    "api",
    TaskDef {
      def: Some(crate::test_util::def("{cmd: [api], deps: [db]}")),
      ..path_def("api")
    },
  );
  let handle = fx.run();

  let (tx, rx) = tokio::sync::oneshot::channel();
  let redefined = update("[cache]", "API");
  fx.pc
    .send(KernelCommand::Update(TaskSelector::Id(api), redefined, tx));
  assert_eq!(rx.await.unwrap(), Ok(1));
  let tasks = described(&fx.pc).await;
  let api_now = tasks.iter().find(|t| t.info.id == api).unwrap();
  assert_eq!(api_now.info.kind, TaskKind::Job);
  assert_eq!(api_now.info.label.as_deref(), Some("API"));
  let spec = api_now.entry().unwrap();
  assert_eq!(spec.strings("deps"), ["cache"]);
  assert_eq!(spec.label(), Some("API"));
  // A spec and no origin: the runner's own.
  let dynamic = fx
    .pc
    .list_tasks(TaskSelector::Tag(
      SpaceSelector::default_space(),
      "dynamic".to_string(),
    ))
    .await;
  assert!(dynamic.iter().any(|t| t.id == api));

  // cache -> api would close cache -> api -> cache.
  let (tx, rx) = tokio::sync::oneshot::channel();
  fx.pc.send(KernelCommand::Update(
    TaskSelector::Id(cache),
    update("[api]", "C"),
    tx,
  ));
  assert!(matches!(rx.await.unwrap(), Err(RegisterError::DepCycle(_))));
  let tasks = described(&fx.pc).await;
  let cache_now = tasks.iter().find(|t| t.info.id == cache).unwrap();
  assert_eq!(cache_now.info.kind, TaskKind::Service, "nothing changed");
  let names: Vec<String> = tasks.iter().map(|t| t.info.name()).collect();
  assert_eq!(names, ["db", "cache", "api"]);

  let (tx, rx) = tokio::sync::oneshot::channel();
  fx.pc.send(KernelCommand::Update(
    TaskSelector::Id(db),
    update("[]", "D"),
    tx,
  ));
  assert_eq!(rx.await.unwrap(), Err(RegisterError::NoDefinition));
  let tasks = described(&fx.pc).await;
  assert!(tasks[0].def.is_none(), "nothing changed");

  fx.quit(handle).await;
}

/// The names of the tasks `path` waits for, as the kernel has it.
async fn edges(pc: &TaskContext, path: &str) -> Vec<String> {
  let glob = TaskSelector::Glob(SpaceSelector::default_space(), path.into());
  let explained = pc.explain(glob).await.remove(0);
  let mut deps: Vec<String> =
    explained.deps.into_iter().map(|dep| dep.name).collect();
  deps.sort();
  deps
}

fn cycle(paths: &[&str]) -> Cycle {
  let key = |path: &&str| TaskKey::default_space(TaskPath::new(*path).unwrap());
  // One named twice in a row is there once.
  let mut keys: Vec<TaskKey> = paths.iter().map(key).collect();
  keys.dedup();
  Cycle(keys)
}

async fn reloaded(pc: &TaskContext, reload: Reload) -> Result<Reloaded, Cycle> {
  let (reply, rx) = tokio::sync::oneshot::channel();
  pc.send(KernelCommand::Reload(Box::new(reload), reply));
  rx.await.unwrap()
}

fn move_to(from: &str, to: &str) -> MoveTask {
  MoveTask {
    space: TaskSpaceId::default_space(),
    from: TaskPath::new(from).unwrap(),
    to: TaskPath::new(to).unwrap(),
    place: Place::Last,
  }
}

async fn moved(
  pc: &TaskContext,
  from: &str,
  to: &str,
) -> Result<usize, MoveError> {
  let (reply, rx) = tokio::sync::oneshot::channel();
  pc.send(KernelCommand::Move(move_to(from, to), reply));
  rx.await.unwrap()
}

/// A task waits for the deps its definition says, while there are tasks
/// at their paths: the definition stays as it is when one goes, and a
/// task that comes to the path is waited for. A dep that moves is renamed.
#[tokio::test]
async fn edges_follow_the_definitions() {
  let mut fx = Fixture::new();
  let db = fx.add("db", path_def("db"));
  fx.add("cache", path_def("cache"));
  let def = crate::test_util::def("{cmd: [api], deps: [db, cache, later]}");
  let api = fx.add(
    "api",
    TaskDef {
      def: Some(def),
      ..path_def("api")
    },
  );
  let handle = fx.run();
  let pc = fx.pc.clone();
  let deps = async || {
    let mut tasks = described(&fx.pc).await.into_iter();
    let api = tasks.find(|t| t.info.id == api).unwrap();
    api.def.unwrap().flat().deps().to_vec()
  };
  assert_eq!(edges(&pc, "api").await, ["cache", "db"]);

  let later = pc.alloc_id();
  let ack = pc.register_task(TaskRegistration {
    task_id: later,
    def: path_def("later"),
    factory: Box::new(|_| Box::new(crate::kernel::task::TargetTask)),
  });
  assert!(ack.await.unwrap().is_ok());
  assert_eq!(edges(&pc, "api").await, ["cache", "db", "later"]);

  assert_eq!(moved(&pc, "db", "data/db").await, Ok(1));
  assert_eq!(deps().await, ["cache", "data/db", "later"]);
  assert_eq!(edges(&pc, "api").await, ["cache", "data/db", "later"]);

  pc.send(KernelCommand::Remove(TaskSelector::Id(db), None));
  assert_eq!(edges(&pc, "api").await, ["cache", "later"]);
  assert_eq!(deps().await, ["cache", "data/db", "later"]);

  pc.send(KernelCommand::Remove(TaskSelector::all(), None));
  fx.quit(handle).await;
}

/// A task given its entry anew has what that says, and over it what is
/// set here, but for what the entry says too.
#[tokio::test]
async fn a_rebase_keeps_what_is_set_here() {
  let mut fx = Fixture::new();
  let api = fx.add(
    "api",
    TaskDef {
      def: Some(crate::test_util::def("{cmd: [api], cwd: /a}")),
      ..path_def("api")
    },
  );
  let bare = fx.add(
    "bare",
    TaskDef {
      def: None,
      ..path_def("bare")
    },
  );
  let handle = fx.run();
  let (tx, rx) = tokio::sync::oneshot::channel();
  let set = Box::new(TaskUpdate {
    here: crate::spec::TaskLayer::from_changes(
      &crate::test_util::spec("{cwd: /mine, label: L}"),
      "/".as_ref(),
    )
    .unwrap(),
    was: None,
    restart_running: false,
  });
  fx.pc
    .send(KernelCommand::Update(TaskSelector::Id(api), set, tx));
  assert_eq!(rx.await.unwrap(), Ok(1));
  let rebase = |id| Rebase {
    id,
    origin: crate::test_util::source("api"),
    base: crate::test_util::layer("{cmd: [v2], cwd: /b, label: L}").into(),
  };
  let (tx, rx) = tokio::sync::oneshot::channel();
  let reload = Reload {
    removed: Vec::new(),
    added: Vec::new(),
    rebased: vec![rebase(api), rebase(bare), rebase(TaskId(999))],
  };
  fx.pc.send(KernelCommand::Reload(Box::new(reload), tx));
  assert_eq!(
    rx.await.unwrap().unwrap().rebased,
    [
      Ok(()),
      Err(RegisterError::NoDefinition),
      Err(RegisterError::Changed)
    ]
  );
  let task = described(&fx.pc).await.remove(0);
  assert_eq!(task.origin, Some(crate::test_util::source("api")));
  assert_eq!(task.changed_here(), ["cwd"]);
  assert_eq!(
    task.entry(),
    Some(crate::test_util::spec("{label: L, cmd: [v2], cwd: /mine}"))
  );
  fx.pc.send(KernelCommand::Remove(TaskSelector::all(), None));
  fx.quit(handle).await;
}

/// A move tells the console where each moved task is now, in its new
/// list order.
#[tokio::test]
async fn move_relists_a_group_and_notifies_in_order() {
  let mut fx = Fixture::new();
  let handle = fx.run();
  let pc = fx.pc.clone();
  let (tx, mut moved) = unbounded_channel();
  let mut heard = notices(&pc);
  tokio::spawn(async move {
    while let Some(notice) = heard.recv().await {
      if let TaskNotify::Moved = notice.notify {
        let _ = tx.send((notice.from, notice.path(), notice.after));
      }
    }
  });
  let mut ids = Vec::new();
  for path in ["db", "web/api", "web/ui"] {
    let id = pc.alloc_id();
    let ack = pc.register_task(TaskRegistration {
      task_id: id,
      def: path_def(path),
      factory: Box::new(|_| Box::new(crate::kernel::task::TargetTask)),
    });
    assert!(ack.await.unwrap().is_ok());
    ids.push(id);
  }
  let [db, api, ui] = ids[..] else {
    unreachable!()
  };

  let (reply, rx) = tokio::sync::oneshot::channel();
  pc.send(KernelCommand::Move(
    MoveTask {
      space: TaskSpaceId::default_space(),
      from: TaskPath::new("web").unwrap(),
      to: TaskPath::new("apps/web").unwrap(),
      place: Place::First,
    },
    reply,
  ));
  assert_eq!(rx.await.unwrap(), Ok(2));
  // `apps` is new: listed last, after `db`.
  assert_eq!(
    moved.recv().await.unwrap(),
    (api, "apps/web/api".to_string(), Some(db))
  );
  assert_eq!(
    moved.recv().await.unwrap(),
    (ui, "apps/web/ui".to_string(), Some(api))
  );
  let names: Vec<String> =
    described(&pc).await.iter().map(|t| t.info.name()).collect();
  assert_eq!(names, ["db", "apps/web/api", "apps/web/ui"]);

  let (reply, rx) = tokio::sync::oneshot::channel();
  pc.send(KernelCommand::Move(
    MoveTask {
      space: TaskSpaceId::default_space(),
      from: TaskPath::new("db").unwrap(),
      to: TaskPath::new("apps/web/api/db").unwrap(),
      place: Place::Last,
    },
    reply,
  ));
  assert!(matches!(rx.await.unwrap(), Err(MoveError::UnderTask(_))));

  pc.send(KernelCommand::Remove(TaskSelector::all(), None));
  fx.quit(handle).await;
}

/// A run starts from the definition as it is then, and where the task
/// is listed then: a move since names its log.
#[tokio::test]
async fn a_run_starts_where_the_task_is() {
  struct Told(UnboundedSender<Option<String>>);
  impl Task for Told {
    fn handle_cmd(&mut self, cmd: TaskCmd, fx: &mut Effects) {
      match cmd {
        TaskCmd::Start(run) => {
          let path = run.path.map(|p| p.to_string());
          self.0.send(path).unwrap();
          fx.started();
        }
        TaskCmd::Stop | TaskCmd::Kill => fx.stopped(ExitInfo::code(0)),
        TaskCmd::Msg(_) | TaskCmd::Freeze(_) | TaskCmd::Thaw => (),
      }
    }
  }
  let mut fx = Fixture::new();
  let (tx, mut told) = unbounded_channel();
  let kernel = fx.kernel.as_mut().unwrap();
  let api = kernel.register_task(
    TaskDef {
      def: Some(crate::test_util::def("{cmd: [api]}")),
      ..path_def("web/api")
    },
    move |_| Box::new(Told(tx)),
  );
  let handle = fx.run();
  let (reply, rx) = tokio::sync::oneshot::channel();
  fx.pc.send(KernelCommand::Move(
    MoveTask {
      space: TaskSpaceId::default_space(),
      from: TaskPath::new("web").unwrap(),
      to: TaskPath::new("apps/web").unwrap(),
      place: Place::Last,
    },
    reply,
  ));
  assert_eq!(rx.await.unwrap(), Ok(1));
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(api), None));
  assert_eq!(told.recv().await.unwrap().as_deref(), Some("apps/web/api"));
  fx.quit(handle).await;
}

// ---- Folders ----

/// What a subscriber hears of the tasks and folders.
#[derive(Debug, Eq, PartialEq)]
enum Told {
  Task(TaskId, Option<TaskId>),
  Folder(TaskId, String, Option<TaskId>, bool),
  Removed(TaskId),
  Moved(TaskId, String, Option<TaskId>),
}

/// What a listen on the default space hears of the list.
async fn listen(pc: &TaskContext) -> UnboundedReceiver<Told> {
  let (tx, rx) = unbounded_channel();
  let mut heard = notices(pc);
  tokio::spawn(async move {
    while let Some(notice) = heard.recv().await {
      let (from, after) = (notice.from, notice.after);
      let heard = match (&notice.notify, &notice.now) {
        (TaskNotify::Added, Some(Now::Folder(folder))) => {
          let collapsed = folder.settings.collapsed;
          Told::Folder(from, notice.path(), after, collapsed)
        }
        (TaskNotify::Added, _) => Told::Task(from, after),
        (TaskNotify::Removed, _) => Told::Removed(from),
        (TaskNotify::Moved, _) => Told::Moved(from, notice.path(), after),
        _ => continue,
      };
      if tx.send(heard).is_err() {
        break;
      }
    }
  });
  rx
}

fn folder(id: TaskId, path: &str, collapsed: bool) -> Registration {
  Registration::Folder(FolderDef {
    id,
    space: TaskSpaceId::default_space(),
    path: TaskPath::new(path).unwrap(),
    place: Place::Last,
    settings: FolderSettings {
      collapsed,
      origin: None,
    },
  })
}

impl Fixture {
  fn task(&self, id: TaskId, path: &str) -> Registration {
    let tx = self.tx.clone();
    Registration::Task(Box::new(TaskRegistration {
      task_id: id,
      def: path_def(path),
      factory: Box::new(move |ctx| {
        Box::new(RecordingTask {
          name: "task",
          tx,
          ctx,
        })
      }),
    }))
  }

  async fn folder_paths(&self) -> Vec<String> {
    let folders = self.pc.folders(TaskSpaceId::default_space()).await;
    folders.iter().map(|f| f.path.to_string()).collect()
  }

  async fn task_paths(&self) -> Vec<String> {
    let tasks = self.pc.list_tasks(TaskSelector::all()).await;
    tasks.iter().map(|task| task.name()).collect()
  }
}

async fn heard(rx: &mut UnboundedReceiver<Told>, n: usize) -> Vec<Told> {
  let mut heard = Vec::new();
  for _ in 0..n {
    let next = tokio::time::timeout(Duration::from_secs(1), rx.recv());
    heard.push(next.await.unwrap().unwrap());
  }
  heard
}

/// A batch lists its folders among its tasks in the order given, and
/// registers them first; a subscriber that comes later hears them all
/// in list order, each after the one before it.
#[tokio::test]
async fn folders_are_listed_in_place() {
  let mut fx = Fixture::new();
  let handle = fx.run();
  let pc = fx.pc.clone();
  let mut early = listen(&pc).await;
  let [db, apps, zz, tools, web] = [(); 5].map(|_| pc.alloc_id());
  let results = pc
    .register_tasks(vec![
      fx.task(db, "db"),
      folder(apps, "apps", true),
      fx.task(zz, "zz"),
      folder(tools, "tools", false),
      fx.task(web, "apps/web"),
    ])
    .await
    .unwrap();
  assert!(results.iter().all(Result::is_ok), "{results:?}");
  // The folders first, so a task under one is listed in it; each after
  // what is there before it.
  assert_eq!(
    heard(&mut early, 5).await,
    [
      Told::Folder(apps, "apps".into(), None, true),
      Told::Folder(tools, "tools".into(), Some(apps), false),
      Told::Task(db, None),
      Told::Task(zz, Some(apps)),
      Told::Task(web, Some(apps)),
    ]
  );
  assert_eq!(fx.folder_paths().await, ["apps", "tools"]);
  assert_eq!(fx.task_paths().await, ["db", "apps/web", "zz"]);

  let mut late = listen(&pc).await;
  assert_eq!(
    heard(&mut late, 5).await,
    [
      Told::Task(db, None),
      Told::Folder(apps, "apps".into(), Some(db), true),
      Told::Task(web, Some(apps)),
      Told::Task(zz, Some(web)),
      Told::Folder(tools, "tools".into(), Some(zz), false),
    ]
  );

  // Saved in list order, each with what it goes back after.
  let snapshot = freeze(&fx).await;
  let saved: Vec<(&str, Option<usize>, bool)> = snapshot
    .folders
    .iter()
    .map(|f| (f.path.as_str(), f.after, f.collapsed))
    .collect();
  assert_eq!(
    saved,
    [("apps", Some(db.0), true), ("tools", Some(zz.0), false)]
  );
  pc.send(KernelCommand::Thaw);
  fx.quit(handle).await;
}

/// `rm` takes a group or folder with every task and folder under it,
/// whether a path, a glob, or a folder's id names it.
#[tokio::test]
async fn rm_takes_a_group_or_folder_whole() {
  let mut fx = Fixture::new();
  let handle = fx.run();
  let pc = fx.pc.clone();
  let ids: Vec<TaskId> = (0..8).map(|_| pc.alloc_id()).collect();
  let [apps, web, x, empty, db, lint, svc, api] = ids[..] else {
    unreachable!()
  };
  let results = pc
    .register_tasks(vec![
      folder(apps, "apps", false),
      fx.task(web, "apps/web"),
      fx.task(x, "apps/api/x"),
      folder(empty, "apps/empty", false),
      fx.task(db, "db"),
      fx.task(lint, "tools/lint"),
      folder(svc, "svc", false),
      fx.task(api, "svc/api"),
    ])
    .await
    .unwrap();
  assert!(results.iter().all(Result::is_ok), "{results:?}");
  let mut rx = listen(&pc).await;
  heard(&mut rx, 8).await;

  let remove = |selector| {
    let (tx, rx) = tokio::sync::oneshot::channel();
    pc.send(KernelCommand::Remove(selector, Some(tx)));
    async move { rx.await.unwrap() }
  };
  let glob = |pattern: &str| {
    TaskSelector::Glob(SpaceSelector::default_space(), pattern.to_string())
  };
  assert_eq!(remove(glob("apps")).await, 4);
  let mut gone = heard(&mut rx, 4).await;
  gone.sort_by_key(|heard| format!("{heard:?}"));
  let mut expected = [web, x, empty, apps].map(Told::Removed);
  expected.sort_by_key(|heard| format!("{heard:?}"));
  assert_eq!(gone, expected);
  // A group made by the paths under it.
  assert_eq!(remove(glob("tools")).await, 1);
  assert_eq!(remove(TaskSelector::Id(svc)).await, 2);
  assert_eq!(fx.folder_paths().await, Vec::<String>::new());
  assert_eq!(fx.task_paths().await, ["db"]);
  assert_eq!(remove(glob("nope")).await, 0);
  assert_eq!(remove(glob("**")).await, 1);
  fx.quit(handle).await;
}

/// A dropped folder leaves what is under it; nothing goes where a folder
/// is; a folder's entry changes what it is, not what is listed.
#[tokio::test]
async fn a_folder_is_dropped_or_set_on_its_own() {
  let mut fx = Fixture::new();
  let handle = fx.run();
  let pc = fx.pc.clone();
  let [apps, web, empty] = [(); 3].map(|_| pc.alloc_id());
  pc.register_tasks(vec![
    folder(apps, "apps", true),
    fx.task(web, "apps/web"),
    folder(empty, "empty", false),
  ])
  .await
  .unwrap();

  let refused = pc
    .register_tasks(vec![
      fx.task(pc.alloc_id(), "apps"),
      folder(pc.alloc_id(), "apps/web", false),
      folder(pc.alloc_id(), "apps/web/x", false),
    ])
    .await
    .unwrap();
  let refused: Vec<String> = refused
    .into_iter()
    .map(|result| result.unwrap_err().to_string())
    .collect();
  assert_eq!(
    refused,
    [
      "'apps' is a folder",
      "a task already exists at 'apps/web'",
      "a task can't have tasks under it: 'apps/web/x' is under 'apps/web'",
    ]
  );

  let settings = FolderSettings {
    collapsed: false,
    origin: Some(crate::spec::Source {
      file: "dekit.yaml".into(),
      key: "apps/".into(),
      mount: String::new(),
    }),
  };
  let set = settings.clone();
  let (tx, rx) = tokio::sync::oneshot::channel();
  pc.send(KernelCommand::SetFolder(apps, set, Some(tx)));
  assert_eq!(rx.await.unwrap(), 1);
  let folders = pc.folders(TaskSpaceId::default_space()).await;
  assert_eq!(folders[0].settings, settings);

  // A reload takes a folder away, and leaves what is in it.
  let reload = Reload {
    removed: vec![apps, apps, empty],
    added: Vec::new(),
    rebased: Vec::new(),
  };
  let reloaded = reloaded(&pc, reload).await.unwrap();
  assert_eq!(reloaded.removed, [true, false, true]);
  assert_eq!(fx.folder_paths().await, Vec::<String>::new());
  assert_eq!(fx.task_paths().await, ["apps/web"]);
  fx.quit(handle).await;
}

// ---- Waits ----

/// The set a wait began with: its first event.
async fn wait_set(events: &mut UnboundedReceiver<WaitEvent>) -> Vec<WaitTask> {
  let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
    .await
    .expect("the set in time")
    .expect("the wait is open");
  match event {
    WaitEvent::Set(tasks) => tasks,
    other => panic!("expected the set first, got {other:?}"),
  }
}

/// Reads a wait's events up to its verdict.
async fn verdict_of(
  events: &mut UnboundedReceiver<WaitEvent>,
) -> (WaitVerdict, Vec<WaitTask>) {
  loop {
    let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
      .await
      .expect("a verdict in time")
      .expect("the wait reports its verdict");
    if let WaitEvent::Done { verdict, tasks, .. } = event {
      return (verdict, tasks);
    }
  }
}

/// No verdict has come yet.
fn assert_waiting(events: &mut UnboundedReceiver<WaitEvent>) {
  while let Ok(event) = events.try_recv() {
    assert!(
      !matches!(event, WaitEvent::Done { .. }),
      "the wait ended early: {event:?}"
    );
  }
}

fn checked_def(path: &str) -> TaskDef {
  TaskDef {
    ready: ReadyMode::Reported { timeout: None },
    ..path_def(path)
  }
}

#[tokio::test]
async fn ready_wait_follows_a_start_to_its_ready_report() {
  let mut fx = Fixture::new();
  let a = fx.add("a", checked_def("a"));
  let handle = fx.run();

  let mut events = fx.pc.wait(
    WaitOn::Act(Verb::Start, TaskSelector::Id(a)),
    WaitCond::Ready,
  );
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  let set = wait_set(&mut events).await;
  assert_eq!(set.len(), 1);
  assert_eq!(set[0].mark, WaitMark::Pending);
  assert_eq!(set[0].info.state, TaskState::Running);
  fx.flush().await;
  assert_waiting(&mut events);

  fx.pc.send_msg(a, Report::Ready);
  let (verdict, tasks) = verdict_of(&mut events).await;
  assert_eq!(verdict, WaitVerdict::Met);
  assert_eq!(tasks[0].info.state, TaskState::Ready);

  fx.quit(handle).await;
}

#[tokio::test]
async fn restart_wait_waits_for_the_new_run() {
  let mut fx = Fixture::new();
  let a = fx.add("a", checked_def("a"));
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.pc.send_msg(a, Report::Ready);
  fx.flush().await;
  assert_eq!(state_of(&fx.pc, a).await, Some(TaskState::Ready));

  // The old run is ready when the restart lands; only the new one counts.
  let mut events = fx.pc.wait(
    WaitOn::Act(Verb::Restart, TaskSelector::Id(a)),
    WaitCond::Ready,
  );
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  let set = wait_set(&mut events).await;
  assert_eq!(set[0].mark, WaitMark::Pending);
  fx.flush().await;
  assert_waiting(&mut events);

  fx.pc.send_msg(a, Report::Ready);
  assert_eq!(verdict_of(&mut events).await.0, WaitVerdict::Met);

  fx.quit(handle).await;
}

#[tokio::test]
async fn ready_wait_fails_naming_the_dep_at_the_root() {
  let mut fx = Fixture::new();
  let db = fx.add("db", checked_def("db"));
  fx.add(
    "migrate",
    TaskDef {
      kind: TaskKind::Job,
      ..needs("migrate", "db")
    },
  );
  let app = fx.add("app", needs("app", "migrate"));
  let handle = fx.run();

  let mut events = fx.pc.wait(
    WaitOn::Act(Verb::Start, TaskSelector::Id(app)),
    WaitCond::Ready,
  );
  assert_eq!(fx.recv().await, ("db", RecordedCmd::Start));
  fx.flush().await;
  assert_waiting(&mut events);

  // The dep of a dep fails and won't be retried: the app can't get there.
  fx.pc.send_msg(db, Report::Stopped(ExitInfo::code(1)));
  let (verdict, tasks) = verdict_of(&mut events).await;
  assert_eq!(verdict, WaitVerdict::Failed);
  assert_eq!(tasks[0].info.id, app);
  assert_eq!(tasks[0].mark, WaitMark::Failed);
  assert_eq!(tasks[0].blocked_by.as_deref(), Some("db"));
  assert!(tasks[0].why.as_ref().is_some_and(|why| why.wanted));

  fx.quit(handle).await;
}

#[tokio::test(start_paused = true)]
async fn ready_wait_rides_out_retries() {
  let mut fx = Fixture::new();
  let a = fx.add(
    "a",
    TaskDef {
      restart: RestartMode::OnFailure,
      ..checked_def("a")
    },
  );
  let handle = fx.run();

  let mut events = fx.pc.wait(
    WaitOn::Act(Verb::Start, TaskSelector::Id(a)),
    WaitCond::Ready,
  );
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.pc.send_msg(a, Report::Stopped(ExitInfo::code(1)));
  fx.flush().await;
  assert!(matches!(
    state_of(&fx.pc, a).await,
    Some(TaskState::Backoff(_))
  ));
  // dekit will start it again by itself: the wait goes on.
  assert_waiting(&mut events);

  tokio::time::advance(Duration::from_secs(1)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.pc.send_msg(a, Report::Ready);
  assert_eq!(verdict_of(&mut events).await.0, WaitVerdict::Met);

  fx.quit(handle).await;
}

#[tokio::test]
async fn ready_wait_leaves_out_what_nobody_wants() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let b = fx.add("b", path_def("b"));
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.flush().await;

  // `**` asks after what should run.
  let mut events = fx
    .pc
    .wait(WaitOn::Matches(TaskSelector::all()), WaitCond::Ready);
  let (verdict, tasks) = verdict_of(&mut events).await;
  assert_eq!(verdict, WaitVerdict::Met);
  assert_eq!(tasks.iter().map(|t| t.info.id).collect::<Vec<_>>(), [a]);

  // A set of tasks nobody wants stays whole, and fails saying so.
  let mut events = fx
    .pc
    .wait(WaitOn::Matches(TaskSelector::Id(b)), WaitCond::Ready);
  let (verdict, tasks) = verdict_of(&mut events).await;
  assert_eq!(verdict, WaitVerdict::Failed);
  assert_eq!(tasks[0].info.id, b);
  assert!(tasks[0].why.as_ref().is_some_and(|why| !why.wanted));

  fx.quit(handle).await;
}

#[tokio::test]
async fn exit_wait_judges_the_last_run() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let job = fx.add(
    "job",
    TaskDef {
      kind: TaskKind::Job,
      ..path_def("job")
    },
  );
  let idle = fx.add("idle", path_def("idle"));
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(job), None));
  assert_eq!(fx.recv().await, ("job", RecordedCmd::Start));
  fx.flush().await;
  // A job runs until it ends; it is never ready.
  assert_eq!(state_of(&fx.pc, job).await, Some(TaskState::Running));

  let mut failed = fx
    .pc
    .wait(WaitOn::Matches(TaskSelector::Id(a)), WaitCond::Exit);
  let mut done = fx
    .pc
    .wait(WaitOn::Matches(TaskSelector::Id(job)), WaitCond::Exit);
  // Nothing runs it, and nothing will: it is over already.
  let mut never = fx
    .pc
    .wait(WaitOn::Matches(TaskSelector::Id(idle)), WaitCond::Exit);
  assert_eq!(verdict_of(&mut never).await.0, WaitVerdict::Met);
  fx.flush().await;
  assert_waiting(&mut failed);
  assert_waiting(&mut done);

  fx.pc.send_msg(a, Report::Stopped(ExitInfo::code(2)));
  let (verdict_a, tasks) = verdict_of(&mut failed).await;
  assert_eq!(verdict_a, WaitVerdict::Failed);
  assert_eq!(tasks[0].info.state, TaskState::Exited(ExitInfo::code(2)));
  fx.pc.send_msg(job, Report::Stopped(ExitInfo::code(0)));
  assert_eq!(verdict_of(&mut done).await.0, WaitVerdict::Met);

  fx.quit(handle).await;
}

/// `dekit run x --dep db`: a task waiting on a dep that can still get
/// ready has not finished.
#[tokio::test]
async fn exit_wait_holds_while_deps_can_still_get_ready() {
  let mut fx = Fixture::new();
  let db = fx.add("db", checked_def("db"));
  let x = fx.add("x", needs("x", "db"));
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(x), None));
  assert_eq!(fx.recv().await, ("db", RecordedCmd::Start));
  fx.flush().await;

  let mut events = fx.pc.wait(WaitOn::Ids(vec![x]), WaitCond::Exit);
  assert_eq!(wait_set(&mut events).await[0].info.state, TaskState::Idle);
  fx.flush().await;
  assert_waiting(&mut events);

  fx.pc.send_msg(db, Report::Ready);
  assert_eq!(fx.recv().await, ("x", RecordedCmd::Start));
  fx.flush().await;
  assert_waiting(&mut events);
  fx.pc.send_msg(x, Report::Stopped(ExitInfo::code(0)));
  assert_eq!(verdict_of(&mut events).await.0, WaitVerdict::Met);

  fx.quit(handle).await;
}

/// Once a dep has failed for good, a task behind it never runs: its wait
/// for exit is over, and failed, naming the dep.
#[tokio::test]
async fn exit_wait_fails_for_a_task_behind_a_failed_dep() {
  let mut fx = Fixture::new();
  let db = fx.add("db", checked_def("db"));
  let y = fx.add("y", needs("y", "db"));
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(y), None));
  assert_eq!(fx.recv().await, ("db", RecordedCmd::Start));
  fx.flush().await;

  let mut events = fx.pc.wait(WaitOn::Ids(vec![y]), WaitCond::Exit);
  wait_set(&mut events).await;
  fx.flush().await;
  assert_waiting(&mut events);

  // `autorestart: never`: db is exited, and won't be retried.
  fx.pc.send_msg(db, Report::Stopped(ExitInfo::code(1)));
  let (verdict, tasks) = verdict_of(&mut events).await;
  assert_eq!(verdict, WaitVerdict::Failed);
  assert_eq!(tasks[0].info.state, TaskState::Idle);
  assert_eq!(tasks[0].blocked_by.as_deref(), Some("db"));

  fx.quit(handle).await;
}

#[tokio::test]
async fn down_wait_fails_at_once_when_a_started_task_still_needs_it() {
  let mut fx = Fixture::new();
  let dep = fx.add("dep", path_def("dep"));
  let app = fx.add("app", needs("app", "dep"));
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(app), None));
  assert_eq!(fx.recv().await, ("dep", RecordedCmd::Start));
  assert_eq!(fx.recv().await, ("app", RecordedCmd::Start));

  let mut events = fx.pc.wait(
    WaitOn::Act(Verb::Stop, TaskSelector::Id(dep)),
    WaitCond::Down,
  );
  let (verdict, tasks) = verdict_of(&mut events).await;
  assert_eq!(verdict, WaitVerdict::Failed);
  let why = tasks[0].why.as_ref().expect("why it failed");
  assert_eq!(why.required_by, ["app"]);

  // Vetoed, it goes down after its dependent, and stays down.
  let mut events = fx.pc.wait(
    WaitOn::Act(Verb::Veto, TaskSelector::Id(dep)),
    WaitCond::Down,
  );
  let (verdict, tasks) = verdict_of(&mut events).await;
  assert_eq!(verdict, WaitVerdict::Met);
  assert_eq!(tasks[0].info.state, TaskState::Idle);
  assert_eq!(state_of(&fx.pc, app).await, Some(TaskState::Idle));

  fx.quit(handle).await;
}

#[tokio::test]
async fn down_wait_reports_the_last_run_without_judging_it() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.pc.send_msg(a, Report::Stopped(ExitInfo::code(1)));
  fx.flush().await;

  // It crashed an hour ago; the stop of it is still a stop.
  let mut events = fx
    .pc
    .wait(WaitOn::Act(Verb::Stop, TaskSelector::Id(a)), WaitCond::Down);
  let (verdict, tasks) = verdict_of(&mut events).await;
  assert_eq!(verdict, WaitVerdict::Met);
  assert_eq!(tasks[0].info.state, TaskState::Exited(ExitInfo::code(1)));

  fx.quit(handle).await;
}

#[tokio::test(start_paused = true)]
async fn a_stop_given_up_on_is_remembered_and_fails_a_down_wait() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  let a = fx
    .kernel
    .as_mut()
    .unwrap()
    .register_task(path_def("a"), move |ctx| {
      Box::new(StubbornTask { name: "a", tx, ctx })
    });
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  let mut events = fx
    .pc
    .wait(WaitOn::Act(Verb::Stop, TaskSelector::Id(a)), WaitCond::Down);
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  tokio::time::advance(STOP_TIMEOUT + Duration::from_millis(1)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Kill));
  fx.flush().await;
  assert_waiting(&mut events);

  tokio::time::advance(KILL_WAIT + Duration::from_millis(1)).await;
  let (verdict, tasks) = verdict_of(&mut events).await;
  assert_eq!(verdict, WaitVerdict::Failed);
  assert_eq!(tasks[0].info.state, TaskState::Idle);
  assert_eq!(tasks[0].info.reason, Some(StateReason::KillTimeout));
  let listed = fx.pc.list_tasks(TaskSelector::Id(a)).await;
  assert_eq!(listed[0].reason, Some(StateReason::KillTimeout));

  // The next run clears it.
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  let listed = fx.pc.list_tasks(TaskSelector::Id(a)).await;
  assert_eq!(listed[0].reason, None);

  // It ignores this stop too; the quit would wait it out.
  fx.pc
    .send(KernelCommand::Act(Verb::Stop, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  tokio::time::advance(STOP_TIMEOUT + Duration::from_millis(1)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Kill));
  tokio::time::advance(KILL_WAIT + Duration::from_millis(1)).await;
  fx.flush().await;
  fx.quit(handle).await;
}

#[tokio::test]
async fn removed_tasks_fail_a_ready_wait_and_meet_an_exit_wait() {
  let mut fx = Fixture::new();
  let a = fx.add("a", checked_def("a"));
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.flush().await;

  let mut ready = fx.pc.wait(WaitOn::Ids(vec![a]), WaitCond::Ready);
  let mut exit = fx.pc.wait(WaitOn::Ids(vec![a]), WaitCond::Exit);
  fx.flush().await;
  assert_waiting(&mut ready);
  assert_waiting(&mut exit);

  fx.pc.send(KernelCommand::Remove(TaskSelector::Id(a), None));
  let (verdict_ready, tasks) = verdict_of(&mut ready).await;
  assert_eq!(verdict_ready, WaitVerdict::Failed);
  assert!(tasks[0].removed);
  assert_eq!(tasks[0].info.path.as_ref().map(|p| p.as_str()), Some("a"));
  assert_eq!(verdict_of(&mut exit).await.0, WaitVerdict::Met);

  fx.quit(handle).await;
}

#[tokio::test]
async fn up_wait_with_nothing_to_start_is_met() {
  let mut fx = Fixture::new();
  let _a = fx.add("a", path_def("a"));
  let handle = fx.run();

  let mut events = fx.pc.wait(
    WaitOn::Act(Verb::Up, TaskSelector::Tag(SpaceSelector::Any, "x".into())),
    WaitCond::Ready,
  );
  let (verdict, tasks) = verdict_of(&mut events).await;
  assert_eq!(verdict, WaitVerdict::Met);
  assert!(tasks.is_empty());

  fx.quit(handle).await;
}

/// The stop of a failed start ends the run only when `autorestart` won't
/// try again; either way it says why.
#[tokio::test]
async fn a_failed_start_has_ended_only_when_it_wont_be_retried() {
  use RestartMode::{Always, Never, OnFailure};
  for (restart, ended) in [(Never, true), (OnFailure, false), (Always, false)] {
    let mut kernel = Kernel::new();
    let def = TaskDef {
      ready: ReadyMode::Reported {
        timeout: Some(Duration::from_secs(30)),
      },
      restart,
      ..path_def("a")
    };
    let saved = snap::Task {
      start_failed: true,
      ..saved_task(snap::TaskState::Stopping {})
    };
    kernel
      .graph
      .register(
        TaskId(1),
        def,
        Box::new(|_| Box::new(crate::kernel::task::TargetTask)),
        Some(&saved),
      )
      .unwrap();
    let task = node(&kernel, TaskId(1));
    assert_eq!(task.has_ended(), ended, "{restart:?}");
    assert_eq!(
      task.phase.reason(),
      Some(StateReason::ReadyTimeout),
      "{restart:?}"
    );
  }
}

/// A job is never ready; a run of it that stayed up still ends the
/// backoff, as a ready service's does.
#[tokio::test]
async fn a_job_that_ran_a_while_resets_its_backoff() {
  let mut kernel = Kernel::new();
  let def = TaskDef {
    kind: TaskKind::Job,
    restart: RestartMode::OnFailure,
    ..path_def("a")
  };
  // Running for 40s, after three failed tries.
  let saved = snap::Task {
    attempts: 3,
    ..saved_task(snap::TaskState::Running {})
  };
  kernel
    .graph
    .register(
      TaskId(1),
      def,
      Box::new(|_| Box::new(crate::kernel::task::TargetTask)),
      Some(&saved),
    )
    .unwrap();
  assert_eq!(node(&kernel, TaskId(1)).state(), TaskState::Running);
  stopped(&mut kernel, TaskId(1), ExitInfo::code(1));
  let task = node(&kernel, TaskId(1));
  assert!(matches!(task.state(), TaskState::Backoff(_)));
  assert_eq!(task.attempts, 1, "the long run reset the count");
}

/// A task that stops being wanted without changing state (a veto of one
/// waiting on its deps) is seen at once.
#[tokio::test]
async fn ready_wait_fails_when_a_waiting_task_is_vetoed() {
  let mut fx = Fixture::new();
  fx.add("db", checked_def("db"));
  let app = fx.add("app", needs("app", "db"));
  let handle = fx.run();
  let mut events = fx.pc.wait(
    WaitOn::Act(Verb::Start, TaskSelector::Id(app)),
    WaitCond::Ready,
  );
  assert_eq!(fx.recv().await, ("db", RecordedCmd::Start));
  fx.flush().await;
  assert_waiting(&mut events);

  fx.pc
    .send(KernelCommand::Act(Verb::Veto, TaskSelector::Id(app), None));
  let (verdict, tasks) = verdict_of(&mut events).await;
  assert_eq!(verdict, WaitVerdict::Failed);
  assert_eq!(tasks[0].info.state, TaskState::Idle);
  assert!(tasks[0].why.as_ref().is_some_and(|why| why.vetoed));

  fx.quit(handle).await;
}

/// Editing a waiting task's deps changes no state, yet can leave it
/// behind a dep that won't get ready: its wait hears of it at once.
#[tokio::test]
async fn ready_wait_fails_when_an_edit_leaves_it_behind_a_failed_dep() {
  let mut fx = Fixture::new();
  let db = fx.add("db", checked_def("db"));
  let seed = fx.add(
    "seed",
    TaskDef {
      kind: TaskKind::Job,
      ..path_def("seed")
    },
  );
  let app = fx.add(
    "app",
    TaskDef {
      def: Some(crate::test_util::def("{cmd: [app], deps: [db]}")),
      ..path_def("app")
    },
  );
  let handle = fx.run();
  // db stays wanted on its own, and seed has failed for good.
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(db), None));
  assert_eq!(fx.recv().await, ("db", RecordedCmd::Start));
  fx.pc.send(KernelCommand::Act(
    Verb::Start,
    TaskSelector::Id(seed),
    None,
  ));
  assert_eq!(fx.recv().await, ("seed", RecordedCmd::Start));
  fx.pc.send_msg(seed, Report::Stopped(ExitInfo::code(1)));
  fx.flush().await;

  let mut events = fx.pc.wait(
    WaitOn::Act(Verb::Start, TaskSelector::Id(app)),
    WaitCond::Ready,
  );
  wait_set(&mut events).await;
  fx.flush().await;
  assert_waiting(&mut events);

  // Only the deps change.
  let edit = update_to("{label: app, cmd: [x], deps: [seed]}");
  let (tx, rx) = tokio::sync::oneshot::channel();
  fx.pc
    .send(KernelCommand::Update(TaskSelector::Id(app), edit, tx));
  assert_eq!(rx.await.unwrap(), Ok(1));
  let (verdict, tasks) = verdict_of(&mut events).await;
  assert_eq!(verdict, WaitVerdict::Failed);
  assert_eq!(tasks[0].info.state, TaskState::Idle);
  assert_eq!(tasks[0].blocked_by.as_deref(), Some("seed"));
  assert!(tasks[0].why.is_some(), "the verdict says why");

  fx.quit(handle).await;
}

/// A listener no one hears any more is dropped when the next one comes,
/// even on a path where nothing happens.
#[tokio::test]
async fn a_new_listen_drops_the_ones_no_one_hears() {
  let mut kernel = Kernel::new();
  let listen = |kernel: &mut Kernel| {
    let (tx, rx) = unbounded_channel();
    kernel.dispatch(KernelMessage {
      from: INIT_TASK_ID,
      command: KernelCommand::Listen(
        TaskKey::default_space(TaskPath::new("quiet").unwrap()),
        tx,
      ),
    });
    rx
  };
  drop(listen(&mut kernel));
  assert_eq!(kernel.graph.listener_count(), 1);
  let _heard = listen(&mut kernel);
  assert_eq!(kernel.graph.listener_count(), 1);
}

/// A listen hears the tasks there, in list order, then that it has, then
/// each change with the task as it is then, from the step it happened
/// in; a removal has none.
#[tokio::test]
async fn a_listen_is_told_the_list_then_its_changes() {
  let mut fx = Fixture::new();
  let db = fx.add("db", path_def("db"));
  let web = fx.add("web", path_def("web/ui"));
  let handle = fx.run();
  let mut heard = fx.pc.listen(TaskKey::default_space(TaskPath::root()));
  let mut next = async || {
    tokio::time::timeout(Duration::from_secs(1), heard.recv())
      .await
      .expect("heard in time")
      .expect("still listening")
  };
  let added = |heard: Heard| match heard {
    Heard::Notify {
      from,
      notify: TaskNotify::Added,
      now: Some(Now::Task(now)),
      after,
    } => (from, after, now.info.path.unwrap().to_string()),
    heard => panic!("expected a task added, heard {heard:?}"),
  };
  assert_eq!(added(next().await), (db, None, "db".to_string()));
  assert_eq!(added(next().await), (web, Some(db), "web/ui".to_string()));
  assert!(matches!(next().await, Heard::Caught));

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(db), None));
  assert_eq!(fx.recv().await, ("db", RecordedCmd::Start));
  // The run starting is told as it happens, ahead of the state the
  // graph settles in.
  match next().await {
    Heard::Notify {
      from,
      notify: TaskNotify::RunStarted(1),
      now: None,
      ..
    } => assert_eq!(from, db),
    heard => panic!("expected run 1 started, heard {heard:?}"),
  }
  // It is ready at once: told before the state too.
  assert!(matches!(
    next().await,
    Heard::Notify {
      notify: TaskNotify::RunReady(1),
      ..
    }
  ));
  match next().await {
    Heard::Notify {
      from,
      notify: TaskNotify::StateChanged,
      now: Some(Now::Task(now)),
      after,
    } => {
      assert_eq!(from, db);
      assert_eq!(now.info.state, TaskState::Ready);
      // A change says where the task is listed too.
      assert_eq!(after, None);
    }
    heard => panic!("expected a state change, heard {heard:?}"),
  }

  fx.pc
    .send(KernelCommand::Remove(TaskSelector::Id(web), None));
  loop {
    match next().await {
      Heard::Notify {
        from,
        notify: TaskNotify::Removed,
        now,
        ..
      } => {
        assert_eq!(from, web);
        assert!(now.is_none());
        break;
      }
      Heard::Notify { .. } => continue,
      Heard::Caught => panic!("caught twice"),
    }
  }
  fx.quit(handle).await;
}

/// Each run has a number, and how the last one ended outlives the runs
/// after it; each start, ready, and end is told as it happens.
#[tokio::test]
async fn runs_are_numbered_and_the_last_end_is_kept() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  let handle = fx.run();
  let mut heard = notices(&fx.pc);
  let mut runs = async || {
    let mut told = Vec::new();
    while let Ok(notice) = heard.try_recv() {
      match notice.notify {
        TaskNotify::RunStarted(run) => told.push(format!("start {run}")),
        TaskNotify::RunReady(run) => told.push(format!("ready {run}")),
        TaskNotify::RunEnded(end) => told.push(format!(
          "end {} {:?} asked={}",
          end.run, end.info.code, end.asked
        )),
        _ => (),
      }
    }
    told
  };
  let info = async |pc: &TaskContext| {
    let list = pc.list_tasks(TaskSelector::Id(a)).await;
    let task = list.into_iter().next().unwrap();
    (task.runs, task.last)
  };

  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.flush().await;
  assert_eq!(runs().await, ["start 1", "ready 1"]);
  assert_eq!(info(&fx.pc).await, (1, None));

  // It ends on its own.
  fx.pc.send_msg(a, Report::Stopped(ExitInfo::code(1)));
  fx.flush().await;
  assert_eq!(runs().await, ["end 1 Some(1) asked=false"]);
  let ended = RunEnd {
    run: 1,
    info: ExitInfo::code(1),
    asked: false,
  };
  assert_eq!(info(&fx.pc).await, (1, Some(ended)));

  // Started again, the last end stays until this run ends.
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.flush().await;
  assert_eq!(runs().await, ["start 2", "ready 2"]);
  assert_eq!(info(&fx.pc).await, (2, Some(ended)));

  // A restart ends a run that was asked to, and starts the next.
  fx.pc
    .send(KernelCommand::Act(Verb::Restart, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  fx.flush().await;
  assert_eq!(
    runs().await,
    ["end 2 Some(0) asked=true", "start 3", "ready 3"]
  );
  let asked = RunEnd {
    run: 2,
    info: ExitInfo::code(0),
    asked: true,
  };
  assert_eq!(info(&fx.pc).await, (3, Some(asked)));

  fx.quit(handle).await;
}

/// Run numbers and the last end are carried across a live upgrade.
#[test]
fn runs_and_the_last_end_are_restored() {
  let last = RunEnd {
    run: 4,
    info: ExitInfo::signal(9),
    asked: true,
  };
  let saved = snap::Task {
    runs: 5,
    last: Some(last.into()),
    ..saved_task(snap::TaskState::Ready {})
  };
  let mut kernel = Kernel::new();
  kernel
    .graph
    .register(
      TaskId(1),
      path_def("a"),
      Box::new(|_| Box::new(crate::kernel::task::TargetTask)),
      Some(&saved),
    )
    .unwrap();
  let task = node(&kernel, TaskId(1));
  assert_eq!((task.runs, task.last), (5, Some(last)));
}

/// A task whose handler is gone can't be saved; the quit goes on without.
#[tokio::test(start_paused = true)]
async fn quit_goes_on_past_a_task_whose_handler_stopped() {
  let mut fx = Fixture::new();
  let a = fx.add("a", path_def("a"));
  fx.kernel
    .as_mut()
    .unwrap()
    .register_task(path_def("gone"), |_| {
      let (tx, _) = unbounded_channel();
      Box::new(crate::kernel::task::ChannelTask::new(tx))
    });
  let saves = count_saves(&mut fx);
  let handle = fx.run();
  fx.pc
    .send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  let begun = tokio::time::Instant::now();
  let (reply, within) = tokio::sync::oneshot::channel();
  fx.pc.send(KernelCommand::QuitWithin { save: true, reply });
  let within = within.await.unwrap();
  assert_eq!(within, SAVE_TIMEOUT + STOP_TIMEOUT + KILL_WAIT);
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  handle.await.unwrap();
  // Nothing to wait for, and the tasks are saved with that one stopped.
  assert_eq!(begun.elapsed(), Duration::ZERO);
  assert_eq!(saves.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A folder that moves is heard of as it is, collapsed or not.
#[tokio::test]
async fn a_moved_folder_stays_collapsed() {
  let mut fx = Fixture::new();
  let handle = fx.run();
  let pc = fx.pc.clone();
  let apps = pc.alloc_id();
  pc.register_tasks(vec![folder(apps, "apps", true)])
    .await
    .unwrap();
  let mut heard = notices(&pc);
  move_task(&pc, "apps", "tools").await;
  let added = heard.recv().await.unwrap();
  assert!(matches!(added.notify, TaskNotify::Added));
  let moved = heard.recv().await.unwrap();
  assert!(matches!(moved.notify, TaskNotify::Moved));
  let Some(Now::Folder(now)) = moved.now else {
    panic!("a folder moved");
  };
  assert_eq!(now.path.as_str(), "tools");
  assert!(now.settings.collapsed);
  fx.quit(handle).await;
}

/// A task whose deps already wait for one at its path is refused, and what
/// runs is left alone: added, or copied there.
#[tokio::test]
async fn a_task_that_would_close_a_cycle_is_refused() {
  let mut fx = Fixture::new();
  let a = fx.add("a", needs("a", "b"));
  let make_copy: crate::kernel::kernel_message::MakeCopy =
    std::sync::Arc::new(|task_id, key, def| {
      Ok(TaskRegistration {
        task_id,
        def: TaskDef {
          path: key.map(|key| key.path),
          def: Some(def),
          ..TaskDef::default()
        },
        factory: Box::new(|_| panic!("nothing is made of a refused copy")),
      })
    });
  let c = fx.add(
    "c",
    TaskDef {
      make_copy: Some(make_copy),
      ..needs("c", "a")
    },
  );
  let handle = fx.run();
  let pc = fx.pc.clone();
  pc.send(KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None));
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));

  for deps in ["a", "c"] {
    let registration = TaskRegistration {
      task_id: pc.alloc_id(),
      def: needs("b", deps),
      factory: Box::new(|_| Box::new(crate::kernel::task::TargetTask)),
    };
    let refused = pc.register_task(registration).await.unwrap();
    assert_eq!(refused, Err(cycle(&["b", deps, "a", "b"]).into()));
  }
  let req = DuplicateRequest {
    label: None,
    path: Some(TaskPath::new("b").unwrap()),
    here: None,
    start: false,
  };
  let (reply, refused) = tokio::sync::oneshot::channel();
  let copied = TaskSelector::Id(c);
  pc.send(KernelCommand::Duplicate(copied, Box::new(req), reply));
  assert_eq!(refused.await.unwrap(), Err(cycle(&["b", "a", "b"]).into()));
  // Nor can one that waits for `a` come there.
  let refused = moved(&pc, "c", "b").await;
  assert_eq!(refused, Err(MoveError::DepCycle(cycle(&["b", "a", "b"]))));
  fx.flush().await;
  fx.assert_no_cmd();
  assert_eq!(edges(&pc, "c").await, ["a"]);
  assert!(edges(&pc, "a").await.is_empty());

  pc.send(KernelCommand::Remove(TaskSelector::Id(c), None));
  pc.send(KernelCommand::Remove(TaskSelector::Id(a), None));
  fx.quit(handle).await;
}

/// What a runner starts with is taken in even so: of a cycle one dep is
/// taken from its task, as if by the user. Which one does not go by the
/// ids, as a restart gives out new ones, and a removal does not bring it
/// back.
#[tokio::test]
async fn a_cycle_in_a_batch_loses_a_dep() {
  for order in [["a", "b", "c"], ["c", "a", "b"]] {
    let mut fx = Fixture::new();
    let handle = fx.run();
    let pc = fx.pc.clone();
    let batch = order.map(|path| {
      let deps = match path {
        "a" => "b",
        "b" => "c",
        _ => "a",
      };
      Registration::from(TaskRegistration {
        task_id: pc.alloc_id(),
        def: needs(path, deps),
        factory: Box::new(|_| Box::new(crate::kernel::task::TargetTask)),
      })
    });
    let registered = pc.register_tasks(batch.into()).await.unwrap();
    assert_eq!(registered, [Ok(()), Ok(()), Ok(())]);
    assert_eq!(edges(&pc, "a").await, ["b"]);
    assert_eq!(edges(&pc, "b").await, ["c"]);
    assert!(edges(&pc, "c").await.is_empty());
    let tasks = described(&pc).await;
    let c = tasks.iter().find(|task| task.info.name() == "c").unwrap();
    assert!(c.def.as_ref().unwrap().flat().deps().is_empty());
    assert_eq!(c.changed_here(), ["deps"]);

    let b = tasks.iter().find(|task| task.info.name() == "b").unwrap();
    pc.send(KernelCommand::Remove(TaskSelector::Id(b.info.id), None));
    assert!(edges(&pc, "c").await.is_empty());
    pc.send(KernelCommand::Remove(TaskSelector::all(), None));
    fx.quit(handle).await;
  }
}

/// A reload is checked by how it leaves the tasks, whatever it does first,
/// and one that would close a cycle changes nothing.
#[tokio::test]
async fn a_reload_is_whole() {
  let mut fx = Fixture::new();
  let a = fx.add("a", needs("a", "b"));
  let b = fx.add("b", needs("b", ""));
  let old = fx.add("old", needs("old", ""));
  let handle = fx.run();
  let pc = fx.pc.clone();
  let rebase = |id, deps: &str| Rebase {
    id,
    origin: crate::test_util::source("x"),
    base: crate::test_util::layer(&format!("{{cmd: [x], deps: [{deps}]}}"))
      .into(),
  };
  let new = |deps| {
    let registration = TaskRegistration {
      task_id: pc.alloc_id(),
      def: needs("new", deps),
      factory: Box::new(|_| Box::new(crate::kernel::task::TargetTask)),
    };
    vec![Registration::from(registration)]
  };

  let reload = Reload {
    removed: vec![old],
    added: new("a"),
    rebased: vec![rebase(b, "new")],
  };
  let refused = reloaded(&pc, reload).await.unwrap_err();
  assert_eq!(refused, cycle(&["new", "a", "b", "new"]));
  assert_eq!(fx.task_paths().await, ["a", "b", "old"]);
  assert!(edges(&pc, "b").await.is_empty());

  // Which waits for which is turned around.
  let reload = Reload {
    removed: vec![old],
    added: new("b"),
    rebased: vec![rebase(b, "a"), rebase(a, "")],
  };
  let done = reloaded(&pc, reload).await.unwrap();
  assert_eq!(done.removed, [true]);
  assert_eq!(done.added, [Ok(())]);
  assert_eq!(done.rebased, [Ok(()), Ok(())]);
  assert_eq!(fx.task_paths().await, ["a", "b", "new"]);
  assert_eq!(edges(&pc, "b").await, ["a"]);
  assert_eq!(edges(&pc, "new").await, ["b"]);
  assert!(edges(&pc, "a").await.is_empty());
  pc.send(KernelCommand::Remove(TaskSelector::all(), None));
  fx.quit(handle).await;
}

/// A listener's last word on a task is how it is.
#[tokio::test(start_paused = true)]
async fn a_cleared_failed_start_is_told() {
  let mut fx = Fixture::new();
  let tx = fx.tx.clone();
  let a = fx.kernel.as_mut().unwrap().register_task(
    ready_timeout_def("a", RestartMode::OnFailure),
    move |ctx| Box::new(StubbornTask { name: "a", tx, ctx }),
  );
  let handle = fx.run();
  let mut heard = fx.pc.listen(TaskKey::default_space(TaskPath::root()));
  let start = || KernelCommand::Act(Verb::Start, TaskSelector::Id(a), None);
  fx.pc.send(start());
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Start));
  tokio::time::advance(Duration::from_secs(5)).await;
  assert_eq!(fx.recv().await, ("a", RecordedCmd::Stop));
  fx.pc.send(start());
  let now = fx.pc.list_tasks(TaskSelector::Id(a)).await.remove(0);
  let mut last = None;
  while let Ok(heard) = heard.try_recv() {
    if let Heard::Notify {
      now: Some(Now::Task(t)),
      ..
    } = heard
    {
      last = Some((t.info.state, t.info.reason));
    }
  }
  assert_eq!(last, Some((now.state, now.reason)));
  fx.pc.send(KernelCommand::Remove(TaskSelector::Id(a), None));
  fx.quit(handle).await;
}
