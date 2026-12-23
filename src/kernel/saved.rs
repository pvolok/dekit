//! A task's lifecycle and the graph around it, as a snapshot has them:
//! written for an upgrade or a quit's save, and read back.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::graph::Graph;
use super::kernel_message::{KernelSnapshot, SpaceSelector};
use super::phase::{Node, Phase};
use super::task::TaskId;
use crate::upgrade::snapshot as snap;

/// Brings a new node, made from the definitions it was saved with, to
/// where it was then.
pub fn restore(node: &mut Node, saved: &snap::Task, now: Instant) {
  let snap::Task {
    state,
    vetoed,
    killed,
    start_failed,
    stop_timed_out,
    saved_pin,
    attempts,
    last_start_secs_ago,
    runs,
    last,
    timer_ms,
    // Where it is listed, what it is made from, and its process are the
    // registration's.
    id: _,
    space: _,
    path: _,
    pinned: _,
    base: _,
    changes: _,
    run_spec: _,
    origin: _,
    process: _,
  } = saved;
  node.vetoed = *vetoed;
  node.saved_pin = *saved_pin;
  node.attempts = *attempts;
  node.runs = *runs;
  node.last = last.map(Into::into);
  node.last_start = last_start_secs_ago
    .map(|secs| now.checked_sub(Duration::from_secs(secs)).unwrap_or(now));

  // The ready timeout counts from the start; the others go on with what
  // was left of them.
  let deadline = now + Duration::from_millis(timer_ms.unwrap_or(0));
  node.phase = match *state {
    snap::TaskState::Idle {} => Phase::Idle {
      stop_timed_out: *stop_timed_out,
    },
    snap::TaskState::Starting {} => Phase::Starting,
    snap::TaskState::Running {} => {
      node.policy.started(node.last_start.unwrap_or(now))
    }
    snap::TaskState::Ready {} => Phase::Ready,
    snap::TaskState::Stopping {} => Phase::Stopping {
      deadline,
      killed: *killed,
      start_failed: *start_failed,
    },
    snap::TaskState::Backoff(exit) => Phase::Backoff {
      exit: exit.into(),
      until: deadline,
    },
    snap::TaskState::Done(exit) => Phase::Done(exit.into()),
    snap::TaskState::Exited(exit) => Phase::Exited(exit.into()),
  };
}

/// Everything in the graph, in the current snapshot schema: every folder,
/// and every task made from a definition. The `processes` are the tasks'
/// own answers to the freeze; one that gave none has no process to carry.
pub fn snapshot(
  graph: &Graph,
  mut processes: HashMap<TaskId, snap::ProcessTask>,
) -> KernelSnapshot {
  // In list order: a resume lists the tasks as it finds them here.
  let mut ids: Vec<TaskId> = graph.definitions().map(|(id, _)| id).collect();
  graph.tree().sort(&mut ids);
  let tasks = ids
    .into_iter()
    .filter_map(|id| {
      let process = processes.remove(&id);
      task(graph, id, process.unwrap_or_else(snap::ProcessTask::none))
    })
    .collect();
  let folders = graph.tree().folders(&SpaceSelector::Any);
  let folder = |folder: super::kernel_message::FolderInfo| snap::Folder {
    id: folder.id.0,
    space: folder.space.as_str().to_string(),
    path: folder.path.as_str().to_string(),
    after: folder.after.map(|id| id.0),
    collapsed: folder.settings.collapsed,
    origin: folder.settings.origin,
  };
  KernelSnapshot {
    next_task_id: graph.next_task_id(),
    tasks,
    folders: folders.into_iter().map(folder).collect(),
  }
}

fn task(
  graph: &Graph,
  id: TaskId,
  process: snap::ProcessTask,
) -> Option<snap::Task> {
  let node = graph.node(id)?;
  let entry = graph.tree().task(id)?;
  let definition = graph.definition(id)?;
  let (mut stopping_killed, mut stopping_failed, mut timed_out) =
    (false, false, false);
  let state = match node.phase {
    Phase::Idle { stop_timed_out } => {
      timed_out = stop_timed_out;
      snap::TaskState::Idle {}
    }
    Phase::Starting => snap::TaskState::Starting {},
    Phase::Running { .. } => snap::TaskState::Running {},
    Phase::Ready => snap::TaskState::Ready {},
    Phase::Stopping {
      killed,
      start_failed,
      ..
    } => {
      (stopping_killed, stopping_failed) = (killed, start_failed);
      snap::TaskState::Stopping {}
    }
    Phase::Backoff { exit, .. } => snap::TaskState::Backoff(exit.into()),
    Phase::Done(exit) => snap::TaskState::Done(exit.into()),
    Phase::Exited(exit) => snap::TaskState::Exited(exit.into()),
  };
  let now = graph.now();
  Some(snap::Task {
    id: id.0,
    space: entry.space.as_str().to_string(),
    path: entry.path.as_ref().map(|path| path.as_str().to_string()),
    pinned: graph.pinned(id),
    state,
    vetoed: node.vetoed,
    killed: stopping_killed,
    start_failed: stopping_failed,
    stop_timed_out: timed_out,
    saved_pin: node.saved_pin,
    attempts: node.attempts,
    last_start_secs_ago: node
      .last_start
      .map(|start| now.saturating_duration_since(start).as_secs()),
    runs: node.runs,
    last: node.last.map(Into::into),
    timer_ms: node.phase.deadline().map(|deadline| {
      deadline.saturating_duration_since(now).as_millis() as u64
    }),
    base: definition.now().base().entry(),
    changes: definition.now().here().changes(),
    run_spec: definition.outdated_run().map(|def| def.flat().entry()),
    origin: definition.origin.clone(),
    process,
  })
}
