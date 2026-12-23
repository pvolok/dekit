use std::any::Any;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;

use super::kernel_message::{MakeCopy, Place, ScreenHandle};
use super::task_key::TaskSpaceId;
use super::task_path::TaskPath;
use crate::spec::{Def, Source, TaskSpec};

#[derive(
  Clone,
  Copy,
  Debug,
  Deserialize,
  Eq,
  Hash,
  Ord,
  PartialEq,
  PartialOrd,
  Serialize,
)]
pub struct TaskId(pub usize);

pub const INIT_TASK_ID: TaskId = TaskId(0);

/// How long a stopping task may take before it is hard-killed, unless the
/// task sets its own.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(10);

pub trait Task: Send + 'static {
  fn handle_cmd(&mut self, cmd: TaskCmd, fx: &mut Effects);
}

/// What a task reports of its run: while it handles a command
/// ([`Effects`]), or later (`KernelCommand::Report`).
#[derive(Clone, Copy, Debug)]
pub enum TaskReport {
  Started,
  Ready,
  Stopped(ExitInfo),
}

pub struct Effects(Vec<TaskReport>);

impl Effects {
  pub fn new() -> Self {
    Self(Vec::new())
  }

  pub fn started(&mut self) {
    self.0.push(TaskReport::Started);
  }

  pub fn ready(&mut self) {
    self.0.push(TaskReport::Ready);
  }

  pub fn stopped(&mut self, info: ExitInfo) {
    self.0.push(TaskReport::Stopped(info));
  }

  pub fn drain(&mut self) -> std::vec::Drain<'_, TaskReport> {
    self.0.drain(..)
  }
}

pub enum TaskCmd {
  /// Start a run; for a task made from a definition, of that definition.
  Start(Box<Run>),
  Stop,
  Kill,
  Msg(Box<dyn Any + Send>),
  /// Stop all I/O and answer with `KernelCommand::TaskFrozen`, echoing
  /// this freeze's number, with the task's state. No other command
  /// arrives until `Thaw`, or the process is replaced.
  Freeze(u64),
  Thaw,
}

impl TaskCmd {
  pub fn msg(m: impl Any + Send + 'static) -> Self {
    TaskCmd::Msg(Box::new(m))
  }
}

/// What a run starts from.
#[derive(Clone, Debug)]
pub struct Run {
  /// What the task reports of the run is under this number.
  pub number: u64,
  /// The definition as it is now, of a task made from one.
  pub spec: Option<Arc<TaskSpec>>,
  /// Where the task is listed, which names its log.
  pub path: Option<TaskPath>,
}

impl fmt::Debug for TaskCmd {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      TaskCmd::Start(_) => write!(f, "Start"),
      TaskCmd::Stop => write!(f, "Stop"),
      TaskCmd::Kill => write!(f, "Kill"),
      TaskCmd::Msg(_) => write!(f, "Msg(...)"),
      TaskCmd::Freeze(number) => write!(f, "Freeze({number})"),
      TaskCmd::Thaw => write!(f, "Thaw"),
    }
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExitInfo {
  pub code: Option<i32>,
  pub signal: Option<i32>,
  /// Stopped because it was not ready within its ready timeout.
  pub ready_timeout: bool,
}

/// How a run ended: its number, its exit, and whether it was asked to
/// stop (a stop, kill, restart, or quit, or its deps let go) rather than
/// ending on its own or for not getting ready in time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunEnd {
  pub run: u64,
  pub info: ExitInfo,
  pub asked: bool,
}

impl ExitInfo {
  pub fn code(code: i32) -> Self {
    Self {
      code: Some(code),
      signal: None,
      ready_timeout: false,
    }
  }

  pub fn signal(signal: i32) -> Self {
    Self {
      code: None,
      signal: Some(signal),
      ready_timeout: false,
    }
  }

  /// The task could not run at all (e.g. spawn failure).
  pub fn error() -> Self {
    Self {
      code: None,
      signal: None,
      ready_timeout: false,
    }
  }

  pub fn success(&self) -> bool {
    self.code == Some(0) && !self.ready_timeout
  }
}

impl fmt::Display for ExitInfo {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    if self.ready_timeout {
      return write!(f, "ready-timeout");
    }
    match (self.code, self.signal) {
      (Some(code), _) => write!(f, "exited:{}", code),
      (None, Some(signal)) => write!(f, "signal:{}", signal),
      (None, None) => write!(f, "error"),
    }
  }
}

/// Why dekit ended, or is ending, a task's run, where its state alone
/// doesn't say.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StateReason {
  /// Not ready within its ready timeout: the start failed. On a task
  /// that is stopping for it, or ended by it.
  ReadyTimeout,
  /// Its stop was given up on: the process outlived a hard kill and may
  /// still run. On an idle task.
  KillTimeout,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TaskState {
  Idle,
  Starting,
  Running,
  Ready,
  Stopping,
  /// Ended with this exit; waiting out the restart delay.
  Backoff(ExitInfo),
  /// Ran to successful completion (jobs). Satisfies dependents.
  Done(ExitInfo),
  /// Exited and will not be brought back automatically.
  Exited(ExitInfo),
}

impl TaskState {
  /// The task occupies its slot: it must wind down before its deps may stop.
  pub fn is_active(&self) -> bool {
    match self {
      TaskState::Starting
      | TaskState::Running
      | TaskState::Ready
      | TaskState::Stopping => true,
      TaskState::Idle
      | TaskState::Backoff(_)
      | TaskState::Done(_)
      | TaskState::Exited(_) => false,
    }
  }

  /// The run got as far as runs get before they end: ready, or running
  /// for a job, which is never ready.
  pub fn is_up(&self, kind: TaskKind) -> bool {
    match kind {
      TaskKind::Service => *self == TaskState::Ready,
      TaskKind::Job => *self == TaskState::Running,
    }
  }

  /// Where a run is meant to get: a service ready, a job done. Satisfies
  /// dependents.
  pub fn is_satisfied(&self, kind: TaskKind) -> bool {
    match (kind, self) {
      (TaskKind::Service, TaskState::Ready)
      | (TaskKind::Job, TaskState::Done(_)) => true,
      (
        TaskKind::Service | TaskKind::Job,
        TaskState::Idle
        | TaskState::Starting
        | TaskState::Running
        | TaskState::Ready
        | TaskState::Stopping
        | TaskState::Backoff(_)
        | TaskState::Done(_)
        | TaskState::Exited(_),
      ) => false,
    }
  }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TaskKind {
  /// Long-running; satisfies dependents while `Ready`.
  #[default]
  Service,
  /// Run-to-completion; satisfies dependents once `Done`.
  Job,
}

impl TaskKind {
  /// A job is ready when it is done: it takes no ready check.
  pub fn takes_ready(self) -> bool {
    self == TaskKind::Service
  }

  /// A job always restarted would never be done.
  pub fn takes_restart(self, restart: RestartMode) -> bool {
    self == TaskKind::Service || restart != RestartMode::Always
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadyMode {
  /// Ready as soon as the task reports started.
  Immediate,
  /// Ready only when the task reports it (readiness probe); not ready
  /// `timeout` after starting fails the start.
  Reported { timeout: Option<Duration> },
}

impl ReadyMode {
  pub fn timeout(self) -> Option<Duration> {
    match self {
      ReadyMode::Immediate => None,
      ReadyMode::Reported { timeout } => timeout,
    }
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RestartMode {
  Never,
  OnFailure,
  Always,
}

impl RestartMode {
  pub const ALL: [RestartMode; 3] = [
    RestartMode::Never,
    RestartMode::OnFailure,
    RestartMode::Always,
  ];

  /// As the config writes it.
  pub fn name(self) -> &'static str {
    match self {
      RestartMode::Never => "never",
      RestartMode::OnFailure => "on-failure",
      RestartMode::Always => "always",
    }
  }

  pub fn from_name(name: &str) -> Option<RestartMode> {
    RestartMode::ALL
      .into_iter()
      .find(|mode| mode.name() == name)
  }
}

/// What happened to a task or folder. Those that say so come with how it
/// is now (`Heard::Notify`).
#[derive(Clone, Debug)]
pub enum TaskNotify {
  /// It is in the list, with how it is now.
  Added,
  /// Its state, or whether it is wanted or live, changed: told once the
  /// graph settles, with how it is now.
  StateChanged,
  /// It is gone.
  Removed,
  /// Renamed or redefined, with how it is now.
  Changed,
  /// Listed elsewhere, with how it is now. A move of several tasks and
  /// folders notifies them in their new list order.
  Moved,
  /// The task's terminal signalled (bell or attention request).
  Bell,
  /// The task's terminal sent a desktop notification.
  Notify {
    title: String,
    body: String,
    urgency: crate::term::NotifyUrgency,
  },
  /// The task's OSC 9;4 progress changed (`None` when cleared).
  Progress(Option<crate::term::Progress>),
  /// Run number `n` started: told as it happens, ahead of the state the
  /// graph settles in.
  RunStarted(u64),
  /// The run got ready (never a job's).
  RunReady(u64),
  /// The run ended, as told the moment it did.
  RunEnded(RunEnd),
}

pub struct ChannelTask {
  sender: UnboundedSender<TaskCmd>,
}

impl ChannelTask {
  pub fn new(sender: UnboundedSender<TaskCmd>) -> Self {
    Self { sender }
  }
}

impl Task for ChannelTask {
  fn handle_cmd(&mut self, cmd: TaskCmd, fx: &mut Effects) {
    // A closed channel means the driving future is gone; report the task
    // dead so it cannot wedge in an active state.
    if self.sender.send(cmd).is_err() {
      fx.stopped(ExitInfo::error());
    }
  }
}

/// A task with no process of its own; it exists to hold edges.
#[cfg(test)]
pub struct TargetTask;

#[cfg(test)]
impl Task for TargetTask {
  fn handle_cmd(&mut self, cmd: TaskCmd, fx: &mut Effects) {
    match cmd {
      TaskCmd::Start(_) => fx.started(),
      TaskCmd::Stop | TaskCmd::Kill => fx.stopped(ExitInfo::code(0)),
      TaskCmd::Msg(_) | TaskCmd::Freeze(_) | TaskCmd::Thaw => (),
    }
  }
}

pub struct TaskDef {
  pub kind: TaskKind,
  pub ready: ReadyMode,
  pub restart: RestartMode,
  /// How long a stop may take before the hard kill.
  pub stop_timeout: Duration,
  /// Pinned at registration, so it starts at once.
  pub pinned: bool,
  /// Registered unpinned, and `up` pins it (see `Node::saved_pin`).
  /// Never together with `pinned`.
  pub saved_pin: bool,
  pub space: TaskSpaceId,
  pub path: Option<TaskPath>,
  pub label: Option<String>,
  /// Where it is listed beside the tasks at its path's parent: an
  /// `After` path elsewhere, or `Keep`, is last.
  pub place: Place,
  pub vt: Option<ScreenHandle>,
  pub tags: Vec<String>,
  /// Its definition; the kernel keeps the task's edges as its deps say.
  pub def: Option<Def>,
  pub origin: Option<Source>,
  /// What the next run starts from, for a task restored with a run that
  /// started from an older definition (`kind`, `ready`, `stop_timeout`
  /// and `def` are that run's then).
  pub next: Option<Def>,
  pub make_copy: Option<MakeCopy>,
}

impl Default for TaskDef {
  fn default() -> Self {
    Self {
      kind: TaskKind::Service,
      ready: ReadyMode::Immediate,
      restart: RestartMode::Never,
      stop_timeout: STOP_TIMEOUT,
      pinned: false,
      saved_pin: false,
      space: TaskSpaceId::default_space(),
      path: None,
      label: None,
      place: Place::Last,
      vt: None,
      tags: Vec::new(),
      def: None,
      origin: None,
      next: None,
      make_copy: None,
    }
  }
}
