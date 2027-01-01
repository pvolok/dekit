use std::sync::Arc;

use crate::console::app::RunnerId;
use crate::kernel::{
  task::{ExitInfo, TaskId, TaskKind, TaskState},
  task_path::TaskPath,
};
use crate::spec::{Source, TaskEntryYaml};

#[derive(Clone)]
pub struct TaskView {
  /// Where it is in the list: under its runner's group, when the list
  /// has one.
  pub path: Arc<TaskPath>,
  pub(super) data: Arc<TaskData>,
}

impl std::ops::Deref for TaskView {
  type Target = TaskData;
  fn deref(&self) -> &TaskData {
    &self.data
  }
}

/// One runner record shared by all tab trees, including the undo slot.
/// Only the path in the tree differs between single and all-project views.
#[derive(Clone)]
pub struct TaskData {
  /// Its id in the list.
  pub id: TaskId,
  /// The runner it is on, and its id there.
  pub runner: RunnerId,
  pub remote: TaskId,
  pub label: Option<String>,
  pub kind: TaskKind,
  pub status: TaskState,
  /// Started, or needed by a started task: idle, it waits on its deps.
  pub wanted: bool,
  /// The runner will run it without anyone acting: idle and wanted, its
  /// deps will get ready by themselves.
  pub live: bool,
  /// Its definition, when the runner says; an older one does not.
  pub spec: Option<Arc<TaskEntryYaml>>,
  /// What was changed here, over what it has without that; neither when
  /// nothing was.
  pub changes: Option<Arc<TaskEntryYaml>>,
  pub base: Option<Arc<TaskEntryYaml>>,
  /// The config entry it is written in; none for the runner's own.
  pub origin: Option<Source>,
  /// It is at another path than its entry.
  pub moved: bool,
  /// Signalled (bell or notification) while not viewed in this console.
  pub attention: bool,
  /// Active OSC 9;4 progress indicator, when set.
  pub progress: Option<crate::term::Progress>,
}

impl TaskView {
  /// Whether it is a config task with settings changed here.
  pub fn changed_here(&self) -> bool {
    self.origin.is_some() && (self.changes.is_some() || self.moved)
  }

  pub fn name(&self) -> String {
    self
      .label
      .clone()
      .unwrap_or_else(|| self.path.name().to_string())
  }

  /// How its last run ended, once it has, until it starts again.
  pub fn exit(&self) -> Option<ExitInfo> {
    match self.status {
      TaskState::Done(info)
      | TaskState::Exited(info)
      | TaskState::Backoff(info) => Some(info),
      TaskState::Idle
      | TaskState::Starting
      | TaskState::Running
      | TaskState::Ready
      | TaskState::Stopping => None,
    }
  }

  /// Got where its run is meant to: a service ready, a job done.
  pub fn ready(&self) -> bool {
    self.status.is_satisfied(self.kind)
  }

  /// On its way, without anyone acting: starting, a job running,
  /// stopping, or waiting out the restart delay; or idle and waiting on
  /// deps that will get ready.
  pub fn pending(&self) -> bool {
    match self.status {
      TaskState::Starting
      | TaskState::Running
      | TaskState::Stopping
      | TaskState::Backoff(_) => true,
      TaskState::Ready => !self.ready(),
      TaskState::Idle => self.wanted && self.live,
      TaskState::Done(_) | TaskState::Exited(_) => false,
    }
  }

  /// Started, and held back by a dep that won't get ready by itself.
  pub fn blocked(&self) -> bool {
    self.status == TaskState::Idle && self.wanted && !self.live
  }

  /// Ended badly: a non-zero exit, a signal, not run at all, or not
  /// ready in time; or blocked.
  pub fn failed(&self) -> bool {
    match self.status {
      TaskState::Done(info)
      | TaskState::Exited(info)
      | TaskState::Backoff(info) => !info.success(),
      TaskState::Idle => self.blocked(),
      TaskState::Starting
      | TaskState::Running
      | TaskState::Ready
      | TaskState::Stopping => false,
    }
  }
}
