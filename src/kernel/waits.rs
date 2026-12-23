//! The waits (`KernelCommand::Wait`): each on a set of tasks, fixed when
//! it began, until they meet its condition or can't any more.

use std::collections::HashMap;

use tokio::sync::mpsc::UnboundedSender;

use super::graph::Graph;
use super::kernel_message::{
  TaskInfo, WaitCond, WaitEvent, WaitMark, WaitTask, WaitVerdict,
};
use super::phase::{Node, Phase};
use super::task::{TaskId, TaskKind, TaskState};
use super::task_key::TaskSpaceId;

struct Wait {
  cond: WaitCond,
  /// In list order.
  ids: Vec<TaskId>,
  /// How each task was last reported, so only changes go out; filled once
  /// the `Set` event has gone out.
  last: HashMap<TaskId, WaitTask>,
  begun: bool,
  events: UnboundedSender<WaitEvent>,
}

#[derive(Default)]
pub struct Waits(Vec<Wait>);

impl Waits {
  /// Begins a wait on `ids`, in list order. It is first checked once the
  /// step settles, so what a verb just brought about is seen.
  pub fn begin(
    &mut self,
    cond: WaitCond,
    ids: Vec<TaskId>,
    events: UnboundedSender<WaitEvent>,
  ) {
    self.0.push(Wait {
      cond,
      ids,
      last: HashMap::new(),
      begun: false,
      events,
    });
  }

  /// Checks the waits against the settled graph: a new one always, the
  /// others when the graph `changed`. One whose verdict is in, or whose
  /// receiver is gone, ends.
  pub fn check(&mut self, graph: &Graph, changed: bool) {
    self.0.retain_mut(|wait| match changed || !wait.begun {
      true => wait.advance(graph),
      false => !wait.events.is_closed(),
    });
  }
}

impl Wait {
  /// Reports what changed in the set; false once the wait has ended.
  fn advance(&mut self, graph: &Graph) -> bool {
    // Where each task stands, before anything is built for the client:
    // most checks find nothing to report.
    let cond = self.cond;
    let marks: Vec<WaitMark> =
      self.ids.iter().map(|id| mark(graph, cond, *id)).collect();
    let set = || self.ids.iter().copied().zip(marks.iter().copied());
    if !self.begun {
      self.begun = true;
      let tasks: Vec<WaitTask> = set()
        .map(|(id, mark)| wait_task(graph, cond, id, None, mark))
        .collect();
      if self.events.send(WaitEvent::Set(tasks.clone())).is_err() {
        return false;
      }
      self.last = tasks.into_iter().map(|t| (t.info.id, t)).collect();
    } else {
      for (id, mark) in set() {
        let last = self.last.get(&id);
        if last.is_some_and(|last| is_same(graph, last, id, mark)) {
          continue;
        }
        let task = wait_task(graph, cond, id, last, mark);
        let changed = WaitEvent::Changed(Box::new(task.clone()));
        if self.events.send(changed).is_err() {
          return false;
        }
        self.last.insert(id, task);
      }
    }
    let Some(verdict) = verdict(cond, &marks) else {
      return !self.events.is_closed();
    };
    // The set as it ends, and why each failed task is (not) running.
    let mut tasks: Vec<WaitTask> = set()
      .map(|(id, mark)| wait_task(graph, cond, id, self.last.get(&id), mark))
      .collect();
    for task in &mut tasks {
      if task.mark == WaitMark::Failed && !task.removed {
        task.why = graph.explain(task.info.id);
      }
    }
    let _ = self.events.send(WaitEvent::Done {
      verdict,
      tasks,
      quitting: graph.quitting(),
    });
    false
  }
}

/// A wait's verdict, once it is in: `ready` and `down` fail as soon as a
/// task fails, and are met once every task is; `exit` waits for every
/// task, then fails if any of them did.
fn verdict(cond: WaitCond, marks: &[WaitMark]) -> Option<WaitVerdict> {
  let failed = marks.contains(&WaitMark::Failed);
  let pending = marks.contains(&WaitMark::Pending);
  match cond {
    WaitCond::Ready | WaitCond::Down if failed => Some(WaitVerdict::Failed),
    _ if pending => None,
    _ if failed => Some(WaitVerdict::Failed),
    _ => Some(WaitVerdict::Met),
  }
}

/// Where one task of a wait stands now.
fn mark(graph: &Graph, cond: WaitCond, id: TaskId) -> WaitMark {
  let Some(node) = graph.node(id) else {
    // A removed task never gets ready; it is no longer running either.
    return match cond {
      WaitCond::Ready => WaitMark::Failed,
      WaitCond::Exit | WaitCond::Down => WaitMark::Met,
    };
  };
  let running = node.is_active();
  match cond {
    WaitCond::Ready if node.is_satisfied() => WaitMark::Met,
    WaitCond::Ready if !node.live => WaitMark::Failed,
    WaitCond::Ready => WaitMark::Pending,
    WaitCond::Exit if running || node.live => WaitMark::Pending,
    WaitCond::Exit if ended_badly(node) => WaitMark::Failed,
    WaitCond::Exit => WaitMark::Met,
    // It won't go down by itself: something wants it running.
    WaitCond::Down if node.live => WaitMark::Failed,
    WaitCond::Down if running => WaitMark::Pending,
    WaitCond::Down if stop_timed_out(node) => WaitMark::Failed,
    WaitCond::Down => WaitMark::Met,
  }
}

fn stop_timed_out(node: &Node) -> bool {
  matches!(
    node.phase,
    Phase::Idle {
      stop_timed_out: true
    }
  )
}

/// How a task with no process, that won't start again by itself, ended:
/// badly when its run failed, its stop was given up on, or it is wanted
/// but held back by a dep that won't get ready.
fn ended_badly(node: &Node) -> bool {
  match node.phase {
    Phase::Exited(exit) | Phase::Backoff { exit, .. } => !exit.success(),
    Phase::Idle { stop_timed_out } => stop_timed_out || node.wanted,
    Phase::Done(_)
    | Phase::Starting
    | Phase::Running { .. }
    | Phase::Ready
    | Phase::Stopping { .. } => false,
  }
}

/// Whether a task stands as it was last reported; a client hears of it
/// again only when it doesn't.
fn is_same(graph: &Graph, last: &WaitTask, id: TaskId, mark: WaitMark) -> bool {
  match (graph.node(id), graph.tree().task(id)) {
    (Some(node), Some(task)) => {
      last.mark == mark
        && last.info.state == node.state()
        && last.info.reason == node.phase.reason()
        && last.info.wanted == node.wanted
        && last.info.live == node.live
        && last.info.path == task.path
        && last.info.label == task.label
    }
    // A removed task's info is how it last was.
    _ => last.removed,
  }
}

/// One task of a wait as the client hears of it. A removed task keeps
/// the info it was `last` reported with.
fn wait_task(
  graph: &Graph,
  cond: WaitCond,
  id: TaskId,
  last: Option<&WaitTask>,
  mark: WaitMark,
) -> WaitTask {
  let info = graph
    .info(id)
    .or_else(|| last.map(|last| last.info.clone()));
  let root = match cond {
    WaitCond::Ready | WaitCond::Exit if mark == WaitMark::Failed => {
      Some(dead_root(graph, id)).filter(|root| *root != id)
    }
    WaitCond::Ready | WaitCond::Exit | WaitCond::Down => None,
  };
  WaitTask {
    info: info.unwrap_or_else(|| TaskInfo {
      id,
      space: TaskSpaceId::default_space(),
      path: None,
      label: None,
      kind: TaskKind::Service,
      state: TaskState::Idle,
      reason: None,
      wanted: false,
      live: false,
      runs: 0,
      last: None,
      vt: None,
    }),
    mark,
    blocked_by: root.map(|root| graph.tree().name(root)),
    removed: graph.node(id).is_none(),
    why: None,
  }
}

/// The task at the root of why `id` is not live: itself, when nothing
/// wants it or its run has ended, else the first dep in list order its
/// dependents can't count on, followed down.
fn dead_root(graph: &Graph, id: TaskId) -> TaskId {
  match graph.node(id) {
    Some(node) if node.wanted && !node.has_ended() => (),
    Some(_) | None => return id,
  }
  let dead = |dep: &TaskId| !graph.node(*dep).is_some_and(Node::dependable);
  let first = (graph.deps(id).into_iter()).find(dead);
  first.map_or(id, |dep| dead_root(graph, dep))
}
