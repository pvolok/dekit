//! Where a task's run stands, and what the task's policy makes of it.

use std::time::{Duration, Instant};

use super::task::{
  ExitInfo, ReadyMode, RestartMode, RunEnd, StateReason, TaskKind, TaskState,
};
use crate::spec::Def;

/// Where a task's run stands, with what only that stage has. Others are
/// told of it as a [`TaskState`].
#[derive(Clone, Copy, Debug)]
pub enum Phase {
  Idle {
    /// The last stop was given up on: the process outlived a hard kill
    /// and may still run.
    stop_timed_out: bool,
  },
  Starting,
  Running {
    /// Not ready by then fails the start.
    ready_by: Option<Instant>,
  },
  Ready,
  Stopping {
    /// The end of the grace, or once `killed`, when the kernel gives up
    /// waiting.
    deadline: Instant,
    /// A hard kill was sent.
    killed: bool,
    /// Stopped for not being ready in time: the stop lands as a failed
    /// exit.
    start_failed: bool,
  },
  Backoff {
    exit: ExitInfo,
    /// When it is started again.
    until: Instant,
  },
  Done(ExitInfo),
  Exited(ExitInfo),
}

impl Phase {
  pub const IDLE: Phase = Phase::Idle {
    stop_timed_out: false,
  };

  pub fn state(&self) -> TaskState {
    match *self {
      Phase::Idle { .. } => TaskState::Idle,
      Phase::Starting => TaskState::Starting,
      Phase::Running { .. } => TaskState::Running,
      Phase::Ready => TaskState::Ready,
      Phase::Stopping { .. } => TaskState::Stopping,
      Phase::Backoff { exit, .. } => TaskState::Backoff(exit),
      Phase::Done(exit) => TaskState::Done(exit),
      Phase::Exited(exit) => TaskState::Exited(exit),
    }
  }

  /// When the phase's time runs out, for one that is limited.
  pub fn deadline(&self) -> Option<Instant> {
    match *self {
      Phase::Running { ready_by } => ready_by,
      Phase::Stopping { deadline, .. } => Some(deadline),
      Phase::Backoff { until, .. } => Some(until),
      Phase::Idle { .. }
      | Phase::Starting
      | Phase::Ready
      | Phase::Done(_)
      | Phase::Exited(_) => None,
    }
  }

  /// Why dekit ended, or is ending, the run, beyond the state.
  pub fn reason(&self) -> Option<StateReason> {
    match self {
      Phase::Backoff { exit, .. } | Phase::Done(exit) | Phase::Exited(exit) => {
        exit.ready_timeout.then_some(StateReason::ReadyTimeout)
      }
      Phase::Stopping { start_failed, .. } => {
        start_failed.then_some(StateReason::ReadyTimeout)
      }
      Phase::Idle { stop_timed_out } => {
        stop_timed_out.then_some(StateReason::KillTimeout)
      }
      Phase::Starting | Phase::Running { .. } | Phase::Ready => None,
    }
  }
}

/// How a run goes: fixed when it starts, whatever the task is redefined
/// to meanwhile.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunPolicy {
  pub kind: TaskKind,
  pub ready: ReadyMode,
  /// How long a stop may take before the hard kill.
  pub stop_timeout: Duration,
}

impl RunPolicy {
  /// How runs of `def` go.
  pub fn of(def: &Def) -> RunPolicy {
    let spec = def.spec();
    RunPolicy {
      kind: spec.kind,
      ready: match &spec.ready {
        Some(ready) => ReadyMode::Reported {
          timeout: ready.timeout,
        },
        None => ReadyMode::Immediate,
      },
      stop_timeout: spec.stop_timeout,
    }
  }

  /// Where a run is once its process is up: a job runs until it ends, a
  /// service without a ready check is ready at once, and one with a check
  /// runs until the check passes, at most its timeout from `since`.
  pub fn started(&self, since: Instant) -> Phase {
    match (self.kind, self.ready) {
      (TaskKind::Service, ReadyMode::Immediate) => Phase::Ready,
      (TaskKind::Service | TaskKind::Job, ready) => Phase::Running {
        ready_by: ready.timeout().map(|timeout| since + timeout),
      },
    }
  }
}

/// What the kernel makes of a run that ended by itself.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
  /// A job's success.
  Done,
  /// Started again after a delay.
  Retry,
  /// Left as it is.
  Exited,
}

/// One task as the orchestrator has it.
#[derive(Clone, Debug)]
pub struct Node {
  pub phase: Phase,
  /// Bumped whenever `phase` is entered anew; a timeout set in an earlier
  /// epoch is ignored.
  pub epoch: u64,

  /// How its current or last run goes; before the first, how that will.
  pub policy: RunPolicy,
  pub restart: RestartMode,

  /// Wanted for its own sake: started, and not stopped since.
  pub pinned: bool,
  /// Vetoed: excluded from want-propagation until demanded again (a
  /// direct start, or a start of a dependent pulling this task).
  pub vetoed: bool,
  /// Started when the tasks were last saved: `up` starts it again. Only
  /// on an unpinned task; any verb that pins or unpins it clears it.
  pub saved_pin: bool,

  /// Failed runs since one last stayed up.
  pub attempts: u32,
  pub last_start: Option<Instant>,
  /// Runs started: the current or last one's number.
  pub runs: u64,
  /// How the last run that ended did; it outlives restarts.
  pub last: Option<RunEnd>,

  // Caches, kept by the orchestrator.
  /// Reachable from a pin through non-vetoed nodes.
  pub wanted: bool,
  /// Wanted, and every dependency is itself supported and currently
  /// satisfied; a run that has ended needs no more of its deps.
  pub supported: bool,
  /// Wanted, and its run not over, so it keeps its deps wanted. A done
  /// job, or a run that ended for good, lets them go.
  pub holds: bool,
  /// The kernel will run it, or keep it running, without anyone acting:
  /// wanted, its run not over, and every dependency dependable. A task in
  /// backoff is live: it will be started again.
  pub live: bool,
  /// How many requirers hold it.
  pub wanted_parents: u32,
  /// How many active tasks require it (the shutdown gate).
  pub active_dependents: u32,
}

impl Node {
  pub fn new(policy: RunPolicy, restart: RestartMode) -> Node {
    Node {
      phase: Phase::IDLE,
      epoch: 0,
      policy,
      restart,
      pinned: false,
      vetoed: false,
      saved_pin: false,
      attempts: 0,
      last_start: None,
      runs: 0,
      last: None,
      wanted: false,
      supported: false,
      holds: false,
      live: false,
      wanted_parents: 0,
      active_dependents: 0,
    }
  }

  pub fn state(&self) -> TaskState {
    self.phase.state()
  }

  pub fn is_active(&self) -> bool {
    self.state().is_active()
  }

  /// Whether this task currently satisfies its dependents.
  pub fn is_satisfied(&self) -> bool {
    self.state().is_satisfied(self.policy.kind)
  }

  /// Whether a dependent can count on it: live, or satisfied with all
  /// it needs (`supported`). A ready service whose dep exited can't: it
  /// is about to be stopped.
  pub fn dependable(&self) -> bool {
    self.live || (self.supported && self.is_satisfied())
  }

  /// What an exit comes to, as the task is configured: a job's success is
  /// done; otherwise the restart mode says.
  pub fn outcome(&self, exit: ExitInfo) -> Outcome {
    if self.policy.kind == TaskKind::Job && exit.success() {
      return Outcome::Done;
    }
    let retry = match self.restart {
      RestartMode::Never => false,
      RestartMode::OnFailure => !exit.success(),
      RestartMode::Always => true,
    };
    if retry {
      Outcome::Retry
    } else {
      Outcome::Exited
    }
  }

  /// The run is over and the kernel won't start another by itself:
  /// exited, done, or stopping after a failed start that its
  /// `autorestart` won't retry.
  pub fn has_ended(&self) -> bool {
    match self.phase {
      Phase::Exited(_) | Phase::Done(_) => true,
      Phase::Stopping { start_failed, .. } => {
        let failed = ExitInfo {
          ready_timeout: true,
          ..ExitInfo::error()
        };
        start_failed && self.outcome(failed) == Outcome::Exited
      }
      Phase::Idle { .. }
      | Phase::Starting
      | Phase::Running { .. }
      | Phase::Ready
      | Phase::Backoff { .. } => false,
    }
  }
}
