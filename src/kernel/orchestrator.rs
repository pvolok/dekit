//! What should run, and when: the tasks as nodes with the edges between
//! them, moved toward what is pinned.
//!
//! It holds no task and does no I/O. What it decides comes out as
//! [`Output`]s, in order, for the graph to carry out; what the tasks
//! answer comes back as [`TaskReport`]s.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use indexmap::IndexSet;

use super::kernel_message::Verb;
use super::phase::{Node, Outcome, Phase, RunPolicy};
use super::task::{
  ExitInfo, INIT_TASK_ID, RestartMode, RunEnd, TaskId, TaskReport,
};
#[cfg(test)]
use super::task::{StateReason, TaskState};

#[cfg(any(test, debug_assertions))]
mod oracle;

/// How long a hard-killed task may take to report stopped before the
/// kernel gives up waiting.
pub const KILL_WAIT: Duration = Duration::from_secs(10);

const BACKOFF_MIN: Duration = Duration::from_millis(100);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Uptime after which the restart attempt counter resets.
pub const BACKOFF_RESET: Duration = Duration::from_secs(10);

fn backoff_delay(attempts: u32) -> Duration {
  let exp = attempts.saturating_sub(1).min(16);
  BACKOFF_MIN.saturating_mul(1 << exp).min(BACKOFF_MAX)
}

/// The edges that close a cycle: those a walk from each task in turn, down
/// through its deps, finds leading back to a task it is under. There is
/// no cycle without them.
fn back_edges(
  declared: &[(TaskId, Vec<TaskId>)],
) -> BTreeSet<(TaskId, TaskId)> {
  let deps: HashMap<TaskId, &Vec<TaskId>> =
    declared.iter().map(|(id, deps)| (*id, deps)).collect();
  let deps_of = |id: &TaskId| deps.get(id).into_iter().copied().flatten();
  let mut found = BTreeSet::new();
  // Each task the walk has come to, and whether it is still under it.
  let mut under: HashMap<TaskId, bool> = HashMap::new();
  for (root, _) in declared {
    if under.contains_key(root) {
      continue;
    }
    under.insert(*root, true);
    let mut walk = vec![(*root, deps_of(root))];
    while let Some((id, rest)) = walk.last_mut() {
      let id = *id;
      match rest.next() {
        Some(dep) => match under.get(dep) {
          Some(true) => {
            found.insert((id, *dep));
          }
          Some(false) => (),
          None => {
            under.insert(*dep, true);
            walk.push((*dep, deps_of(dep)));
          }
        },
        None => {
          under.insert(id, false);
          walk.pop();
        }
      }
    }
  }
  found
}

/// What the orchestrator decided, or saw happen to a run.
#[derive(Clone, Copy, Debug)]
pub enum Output {
  /// Start run number `run`. How it goes (`set_policy`) is to be said
  /// before anything is reported of it.
  Start(TaskId, u64),
  Stop(TaskId),
  Kill(TaskId),
  RunReady(TaskId, u64),
  RunEnded(TaskId, RunEnd),
}

/// A change of state, for the property harness to check against the legal
/// state diagram: from, to, and whether the start had failed.
#[cfg(test)]
pub type Transition = (TaskId, TaskState, TaskState, bool);

pub struct Orchestrator {
  /// Set by the runtime before each step.
  pub now: Instant,
  quitting: bool,
  nodes: HashMap<TaskId, Node>,
  /// `edges[a]` contains `b` when `a` requires `b`. Edges from
  /// `INIT_TASK_ID` are pins. Every endpoint is a node: `add_edge`
  /// refuses anything else and `remove` deletes all incident edges, so
  /// dangling edges cannot exist.
  edges: HashMap<TaskId, HashSet<TaskId>>,
  /// Reverse of `edges`: `redges[b]` contains `a` when `a` requires `b`.
  redges: HashMap<TaskId, HashSet<TaskId>>,

  /// Nodes whose caches or drive decision may have changed and need
  /// re-evaluating. Drained by `reconcile`.
  dirty: IndexSet<TaskId>,
  /// Reports made during the current step; `step` applies them one at a
  /// time, each against settled state.
  reports: VecDeque<(TaskId, TaskReport)>,

  outputs: VecDeque<Output>,
  /// Nodes whose deadline was set, cleared, or set again since the
  /// runtime last looked; it keeps one timer per task to match.
  timer_changes: Vec<TaskId>,
  /// Nodes whose phase, `wanted`, or `live` changed, in order.
  untold: IndexSet<TaskId>,
  #[cfg(test)]
  pub transitions: Vec<Transition>,
}

impl Orchestrator {
  pub fn new() -> Self {
    Self {
      now: Instant::now(),
      quitting: false,
      nodes: HashMap::new(),
      edges: HashMap::new(),
      redges: HashMap::new(),
      dirty: IndexSet::new(),
      reports: VecDeque::new(),
      outputs: VecDeque::new(),
      timer_changes: Vec::new(),
      untold: IndexSet::new(),
      #[cfg(test)]
      transitions: Vec::new(),
    }
  }

  // ---- Reads ----

  pub fn node(&self, id: TaskId) -> Option<&Node> {
    self.nodes.get(&id)
  }

  pub fn nodes(&self) -> impl Iterator<Item = (TaskId, &Node)> {
    self.nodes.iter().map(|(id, node)| (*id, node))
  }

  /// What `id` requires; what is pinned, for `INIT_TASK_ID`.
  pub fn deps(&self, id: TaskId) -> impl Iterator<Item = TaskId> {
    self.edges.get(&id).into_iter().flatten().copied()
  }

  /// The tasks that require `id`.
  pub fn dependents(&self, id: TaskId) -> impl Iterator<Item = TaskId> {
    let requirers = self.redges.get(&id).into_iter().flatten().copied();
    requirers.filter(|from| *from != INIT_TASK_ID)
  }

  pub fn has_edge(&self, from: TaskId, to: TaskId) -> bool {
    self.edges.get(&from).is_some_and(|tos| tos.contains(&to))
  }

  pub fn pinned(&self, id: TaskId) -> bool {
    self.has_edge(INIT_TASK_ID, id)
  }

  pub fn quitting(&self) -> bool {
    self.quitting
  }

  pub fn no_active_tasks(&self) -> bool {
    self.nodes.values().all(|node| !node.is_active())
  }

  /// The longest the stops of a quit can take: each active task gets its
  /// grace, then the hard kill's wait, and a task stops only after its
  /// active dependents, so the bound is the heaviest chain of deps.
  pub fn stop_within(&self) -> Duration {
    let mut chains = HashMap::new();
    let chains = self.nodes.keys().map(|id| self.chain(*id, &mut chains));
    chains.max().unwrap_or_default()
  }

  /// `id`'s own stop time plus its heaviest chain of deps.
  fn chain(
    &self,
    id: TaskId,
    chains: &mut HashMap<TaskId, Duration>,
  ) -> Duration {
    if let Some(&chain) = chains.get(&id) {
      return chain;
    }
    let own = match self.nodes.get(&id) {
      Some(node) if node.is_active() => node.policy.stop_timeout + KILL_WAIT,
      Some(_) | None => Duration::ZERO,
    };
    let deps = self.deps(id).map(|dep| self.chain(dep, chains)).max();
    let chain = own + deps.unwrap_or_default();
    chains.insert(id, chain);
    chain
  }

  /// The task's timer: the epoch it is set at and the time left.
  pub fn timer(&self, id: TaskId) -> Option<(u64, Duration)> {
    let node = self.nodes.get(&id)?;
    let deadline = node.phase.deadline()?;
    Some((node.epoch, deadline.saturating_duration_since(self.now)))
  }

  // ---- What the runtime takes ----

  pub fn pop_output(&mut self) -> Option<Output> {
    self.outputs.pop_front()
  }

  pub fn take_timer_changes(&mut self) -> Vec<TaskId> {
    std::mem::take(&mut self.timer_changes)
  }

  /// The tasks whose phase, `wanted`, or `live` changed. Told once
  /// settled, a new state is never paired with caches not yet recomputed
  /// for it.
  pub fn take_untold(&mut self) -> IndexSet<TaskId> {
    std::mem::take(&mut self.untold)
  }

  // ---- Nodes and edges ----

  /// Adds a node, with no edges yet.
  pub fn insert(&mut self, id: TaskId, node: Node) {
    if node.phase.deadline().is_some() {
      self.timer_changes.push(id);
    }
    self.nodes.insert(id, node);
    self.enqueue(id);
  }

  /// Takes a node away with its edges. The caller ends its process.
  pub fn remove(&mut self, id: TaskId) -> Option<Node> {
    for dep in self.deps(id).collect::<Vec<_>>() {
      self.remove_edge(id, dep);
    }
    let requirers = self.redges.get(&id).cloned().unwrap_or_default();
    for from in requirers {
      self.remove_edge(from, id);
    }
    // Queued ids must be there when reconciliation drives them.
    self.dirty.shift_remove(&id);
    let node = self.nodes.remove(&id)?;
    if node.phase.deadline().is_some() {
      self.timer_changes.push(id);
    }
    Some(node)
  }

  pub fn pin(&mut self, id: TaskId) {
    self.add_edge(INIT_TASK_ID, id);
  }

  /// Whether `from` counts in `wanted_parents`, and in
  /// `active_dependents`, of what it requires.
  fn counts(&self, from: TaskId) -> (u32, u32) {
    if from == INIT_TASK_ID {
      return (1, 0);
    }
    let from = self.nodes.get(&from);
    (
      u32::from(from.is_some_and(|node| node.holds)),
      u32::from(from.is_some_and(Node::is_active)),
    )
  }

  fn add_edge(&mut self, from: TaskId, to: TaskId) {
    if from == to || to == INIT_TASK_ID {
      log::warn!("Invalid edge: {:?} -> {:?}", from, to);
      return;
    }
    if !self.nodes.contains_key(&to)
      || (from != INIT_TASK_ID && !self.nodes.contains_key(&from))
    {
      log::warn!("Edge endpoint is not registered: {:?} -> {:?}", from, to);
      return;
    }
    if self.edges.entry(from).or_default().insert(to) {
      self.redges.entry(to).or_default().insert(from);
      let (holds, active) = self.counts(from);
      if let Some(node) = self.nodes.get_mut(&to) {
        node.wanted_parents += holds;
        node.active_dependents += active;
      }
    }
    // `to`'s wanted may change (new parent);
    self.enqueue(to);
    // `from`'s supported may change (new dependency).
    self.enqueue(from);
  }

  fn remove_edge(&mut self, from: TaskId, to: TaskId) {
    fn take(
      edges: &mut HashMap<TaskId, HashSet<TaskId>>,
      from: TaskId,
      to: TaskId,
    ) -> bool {
      let Some(set) = edges.get_mut(&from) else {
        return false;
      };
      let removed = set.remove(&to);
      if set.is_empty() {
        edges.remove(&from);
      }
      removed
    }
    if take(&mut self.edges, from, to) {
      take(&mut self.redges, to, from);
      let (holds, active) = self.counts(from);
      if let Some(node) = self.nodes.get_mut(&to) {
        node.wanted_parents -= holds;
        node.active_dependents -= active;
      }
    }
    self.enqueue(to);
    self.enqueue(from);
  }

  /// Gives each task exactly these deps, and none to one that is not
  /// `declared`. A dep that would close a cycle is left out, and returned
  /// with the task that asks for it. Which one that is follows from the
  /// deps and the order they are given in, never from what edges there
  /// were.
  pub fn set_deps(
    &mut self,
    declared: Vec<(TaskId, Vec<TaskId>)>,
  ) -> Vec<(TaskId, TaskId)> {
    let mut wanted: BTreeMap<TaskId, Vec<TaskId>> =
      self.nodes.keys().map(|id| (*id, Vec::new())).collect();
    let refused = back_edges(&declared);
    wanted.extend(declared);
    for (id, deps) in &mut wanted {
      deps.retain(|dep| !refused.contains(&(*id, *dep)));
      let gone: Vec<TaskId> =
        self.deps(*id).filter(|dep| !deps.contains(dep)).collect();
      for dep in gone {
        self.remove_edge(*id, dep);
      }
    }
    for (id, deps) in wanted {
      for dep in deps {
        if !self.has_edge(id, dep) {
          self.add_edge(id, dep);
        }
      }
    }
    refused.into_iter().collect()
  }

  // ---- Policy ----

  /// Says how the run about to begin, or beginning, goes: one that has
  /// got further, or is over, keeps the policy it started with.
  pub fn set_policy(&mut self, id: TaskId, policy: RunPolicy) {
    if let Some(node) = self.nodes.get_mut(&id) {
      node.policy = policy;
    }
  }

  /// What happens after a run follows at once.
  pub fn set_restart(&mut self, id: TaskId, restart: RestartMode) {
    if let Some(node) = self.nodes.get_mut(&id) {
      node.restart = restart;
      // It decides whether the run has ended.
      self.enqueue(id);
    }
  }

  // ---- Intent ----

  /// Carries out `verb` on the tasks.
  pub fn act(&mut self, verb: Verb, ids: &[TaskId]) {
    match verb {
      // A done job stays done, even one of these.
      Verb::Up => self.start(ids, false),
      Verb::Start => self.start(ids, true),
      Verb::Restart => {
        self.start(ids, true);
        self.stop_active(ids);
      }
      Verb::ForceRestart => {
        self.kill(ids);
        self.start(ids, true);
      }
      Verb::Stop => {
        self.unpin(ids);
        self.stop_active(ids);
      }
      Verb::Kill => self.kill(ids),
      Verb::Veto => {
        self.unpin(ids);
        for id in ids {
          self.set_vetoed(*id, true);
        }
      }
    }
  }

  /// Begins quitting: nothing is wanted any more. Returns true if a quit
  /// was already in progress (the runtime should stop at once).
  pub fn begin_quit(&mut self) -> bool {
    if self.quitting {
      return true;
    }
    self.quitting = true;
    let ids: Vec<TaskId> = self.nodes.keys().copied().collect();
    for id in ids {
      self.enqueue(id);
    }
    false
  }

  /// The latest wish replaces what was saved.
  fn clear_saved_pin(&mut self, id: TaskId) {
    if let Some(node) = self.nodes.get_mut(&id) {
      node.saved_pin = false;
    }
  }

  fn unpin(&mut self, ids: &[TaskId]) {
    for id in ids {
      self.clear_saved_pin(*id);
      self.remove_edge(INIT_TASK_ID, *id);
    }
  }

  fn start(&mut self, ids: &[TaskId], rerun_done: bool) {
    for id in ids {
      self.clear_saved_pin(*id);
      self.pin(*id);
    }
    self.demand(ids, rerun_done);
  }

  /// A start demands what it needs, down through the deps: vetoed tasks
  /// are released and dead deps revived, so the pull is never blocked by
  /// an earlier stop or crash. Done jobs stay done, except the `targets`
  /// themselves when `rerun_done`; one that stays done needs none of its
  /// deps, so the demand stops there.
  fn demand(&mut self, targets: &[TaskId], rerun_done: bool) {
    let targeted: HashSet<TaskId> = targets.iter().copied().collect();
    let mut seen = targeted.clone();
    let mut queue: VecDeque<TaskId> = targets.iter().copied().collect();
    while let Some(id) = queue.pop_front() {
      let Some(node) = self.nodes.get(&id) else {
        continue;
      };
      match node.phase {
        // Had the failed start's stop already landed, this demand would
        // revive the task; so it lands in Idle instead. It is no longer
        // a run that has ended.
        Phase::Stopping {
          deadline,
          killed,
          start_failed: true,
        } => {
          let stopping = Phase::Stopping {
            deadline,
            killed,
            start_failed: false,
          };
          self.enter(id, stopping);
        }
        Phase::Done(_) if !(rerun_done && targeted.contains(&id)) => {
          self.set_vetoed(id, false);
          continue;
        }
        Phase::Backoff { .. } | Phase::Exited(_) | Phase::Done(_) => {
          self.enter(id, Phase::IDLE);
        }
        Phase::Idle { .. }
        | Phase::Starting
        | Phase::Running { .. }
        | Phase::Ready
        | Phase::Stopping { .. } => (),
      }
      self.set_vetoed(id, false);
      queue.extend(self.deps(id).filter(|dep| seen.insert(*dep)));
    }
  }

  fn set_vetoed(&mut self, id: TaskId, vetoed: bool) {
    if let Some(node) = self.nodes.get_mut(&id)
      && node.vetoed != vetoed
    {
      node.vetoed = vetoed;
      self.enqueue(id);
    }
  }

  fn stop_active(&mut self, ids: &[TaskId]) {
    for id in ids {
      match self.nodes.get(id).map(|node| node.phase) {
        Some(Phase::Starting | Phase::Running { .. } | Phase::Ready) => {
          self.stop_task(*id, false, false);
        }
        Some(
          Phase::Idle { .. }
          | Phase::Stopping { .. }
          | Phase::Backoff { .. }
          | Phase::Done(_)
          | Phase::Exited(_),
        )
        | None => (),
      }
    }
  }

  fn kill(&mut self, ids: &[TaskId]) {
    self.unpin(ids);
    for id in ids {
      match self.nodes.get(id).map(|node| node.phase) {
        Some(Phase::Starting | Phase::Running { .. } | Phase::Ready) => {
          self.stop_task(*id, true, false);
        }
        // Already stopping gracefully: kill now.
        Some(Phase::Stopping {
          killed: false,
          start_failed,
          ..
        }) => self.stop_task(*id, true, start_failed),
        // The kernel waits no longer for being asked again.
        Some(Phase::Stopping { killed: true, .. }) => {
          self.outputs.push_back(Output::Kill(*id));
        }
        Some(
          Phase::Idle { .. }
          | Phase::Backoff { .. }
          | Phase::Done(_)
          | Phase::Exited(_),
        )
        | None => (),
      }
    }
  }

  // ---- Reconciliation ----

  /// Reports made during a step are queued, never applied in the middle
  /// of it: a reconcile round in progress can't be invalidated from
  /// underneath.
  pub fn queue(&mut self, id: TaskId, report: TaskReport) {
    self.reports.push_back((id, report));
  }

  /// Applies one queued report, if there is any.
  pub fn take_report(&mut self) -> bool {
    match self.reports.pop_front() {
      Some((id, report)) => {
        self.apply(id, report);
        true
      }
      None => false,
    }
  }

  /// Applies one queued report, else reconciles once; false when there is
  /// nothing left to do. Reports go before any driving, so a stop decided
  /// by the reconciler can never overtake an exit the task already
  /// reported (a job's success must land in Done, not Idle).
  ///
  /// Repeating it ends because drives are the only Idle -> Starting
  /// source, and self-exits (and the stop of a failed start) land in
  /// Backoff/Done/Exited, which only timers (arriving as later messages)
  /// can leave. A restart mode that retries within the same step would
  /// loop.
  pub fn step(&mut self) -> bool {
    if self.take_report() {
      return true;
    }
    let is_dirty = !self.dirty.is_empty();
    if is_dirty {
      self.reconcile();
    }
    is_dirty
  }

  fn enqueue(&mut self, id: TaskId) {
    if self.nodes.contains_key(&id) {
      self.dirty.insert(id);
    }
  }

  /// Re-evaluates every task that requires `id`.
  fn enqueue_dependents(&mut self, id: TaskId) {
    let dependents: Vec<TaskId> = self.dependents(id).collect();
    for dependent in dependents {
      self.enqueue(dependent);
    }
  }

  /// Changes what each dep of `id` counts of it, and re-evaluates them.
  fn recount_deps(&mut self, id: TaskId, count: impl Fn(&mut Node)) {
    let deps: Vec<TaskId> = self.deps(id).collect();
    for dep in deps {
      if let Some(node) = self.nodes.get_mut(&dep) {
        count(node);
      }
      self.enqueue(dep);
    }
  }

  /// One reconcile round: propagate caches to a fixed point, then drive
  /// the affected tasks against that snapshot.
  fn reconcile(&mut self) {
    let mut to_drive: IndexSet<TaskId> = IndexSet::new();
    while !self.dirty.is_empty() {
      for id in std::mem::take(&mut self.dirty) {
        to_drive.insert(id);
        self.recompute_caches(id);
      }
    }
    for id in to_drive {
      self.drive(id);
    }
  }

  /// Recomputes one task's cached `wanted`/`holds`/`supported`/`live` from
  /// its neighbors' caches, propagating any change outward.
  fn recompute_caches(&mut self, id: TaskId) {
    let quitting = self.quitting;
    let Some(node) = self.nodes.get_mut(&id) else {
      return;
    };
    // Wanted: reachable from a pin through non-vetoed tasks whose runs are
    // not over.
    let wanted = !quitting && !node.vetoed && node.wanted_parents > 0;
    if node.wanted != wanted {
      node.wanted = wanted;
      self.untold.insert(id);
    }

    let holds = wanted && !node.has_ended();
    if node.holds != holds {
      node.holds = holds;
      self.recount_deps(id, |dep| match holds {
        true => dep.wanted_parents += 1,
        false => dep.wanted_parents -= 1,
      });
    }

    // May run right now: wanted, with every dependency supported and
    // satisfied. A run that has ended, a done job's say, needs no more of
    // its deps.
    let supported = wanted
      && (!holds
        || self.deps_all(id, |dep| dep.supported && dep.is_satisfied()));
    // Will run, or keep running, without anyone acting.
    let live = holds && self.deps_all(id, Node::dependable);
    let node = self.nodes.get_mut(&id).expect("just seen");
    let changed = node.supported != supported || node.live != live;
    if node.live != live {
      self.untold.insert(id);
    }
    node.supported = supported;
    node.live = live;
    if changed {
      // Dependents' own are computed from these.
      self.enqueue_dependents(id);
    }
  }

  fn deps_all(&self, id: TaskId, test: impl Fn(&Node) -> bool) -> bool {
    self
      .deps(id)
      .all(|dep| self.nodes.get(&dep).is_some_and(&test))
  }

  /// Moves a single task toward its intent, given its cached `supported`.
  fn drive(&mut self, id: TaskId) {
    let node = self.nodes.get(&id).expect("queued ids are there");
    match node.phase {
      Phase::Idle { .. } if node.supported => self.start_task(id),
      // Ordered shutdown: dependents go down first.
      Phase::Starting | Phase::Running { .. } | Phase::Ready
        if !node.supported && node.active_dependents == 0 =>
      {
        self.stop_task(id, false, false);
      }
      // Cancel a pending retry.
      Phase::Backoff { .. } if !node.supported => self.enter(id, Phase::IDLE),
      Phase::Idle { .. }
      | Phase::Starting
      | Phase::Running { .. }
      | Phase::Ready
      | Phase::Stopping { .. }
      | Phase::Backoff { .. }
      | Phase::Done(_)
      | Phase::Exited(_) => (),
    }
  }

  // ---- Runs ----

  fn start_task(&mut self, id: TaskId) {
    let now = self.now;
    let node = self.nodes.get_mut(&id).expect("driven id is there");
    node.last_start = Some(now);
    node.runs += 1;
    self.outputs.push_back(Output::Start(id, node.runs));
    self.enter(id, Phase::Starting);
  }

  /// Has the task stop: asked to, or `killed`. `start_failed`: the stop
  /// lands as a failed exit (see `land_stop`).
  fn stop_task(&mut self, id: TaskId, killed: bool, start_failed: bool) {
    self.note_uptime(id);
    let node = self.nodes.get(&id).expect("driven id is there");
    let (wait, output) = match killed {
      false => (node.policy.stop_timeout, Output::Stop(id)),
      true => (KILL_WAIT, Output::Kill(id)),
    };
    let stopping = Phase::Stopping {
      deadline: self.now + wait,
      killed,
      start_failed,
    };
    self.enter(id, stopping);
    self.outputs.push_back(output);
  }

  /// Ends the backoff if the run got up (ready, or running for a job) and
  /// stayed up. It is about to end, or to be stopped: one that never got
  /// up counts as failed, however long it ran.
  fn note_uptime(&mut self, id: TaskId) {
    if let Some(node) = self.nodes.get_mut(&id)
      && node.state().is_up(node.policy.kind)
      && (node.last_start)
        .is_some_and(|at| self.now.duration_since(at) > BACKOFF_RESET)
    {
      node.attempts = 0;
    }
  }

  /// The phase entered at `epoch` has run out of time.
  pub fn on_timeout(&mut self, id: TaskId, epoch: u64) {
    let Some(node) = self.nodes.get(&id) else {
      return;
    };
    if node.epoch != epoch {
      return;
    }
    match node.phase {
      // Retry delay is over; the reconciler restarts it if still wanted.
      Phase::Backoff { .. } => self.enter(id, Phase::IDLE),
      // The stop was ignored for the whole grace period: hard-kill.
      Phase::Stopping {
        killed: false,
        start_failed,
        ..
      } => self.stop_task(id, true, start_failed),
      // The task ignored a hard kill for a full wait; stop waiting so the
      // graph (and quit) can make progress. Land like any completed stop:
      // the reconciler restarts the task if it is still wanted (a start
      // during the grace must not be lost). The real process may be
      // leaked.
      Phase::Stopping {
        killed: true,
        start_failed,
        ..
      } => {
        log::warn!("Task {:?} did not stop after kill; giving up", id);
        self.land_stop(id, ExitInfo::error(), start_failed, true);
      }
      Phase::Running { ready_by: Some(_) } => {
        log::info!("Task {:?} was not ready in time; stopping it", id);
        self.stop_task(id, false, true);
      }
      Phase::Running { ready_by: None }
      | Phase::Idle { .. }
      | Phase::Starting
      | Phase::Ready
      | Phase::Done(_)
      | Phase::Exited(_) => (),
    }
  }

  /// Applies what a task reported; ignored in a phase it can't be about.
  fn apply(&mut self, id: TaskId, report: TaskReport) {
    let Some(node) = self.nodes.get_mut(&id) else {
      return;
    };
    match (report, node.phase) {
      (TaskReport::Started, Phase::Starting) => {
        let started = node.policy.started(self.now);
        self.enter(id, started);
      }
      (TaskReport::Ready, Phase::Running { .. }) => {
        self.enter(id, Phase::Ready);
      }
      (TaskReport::Stopped(exit), Phase::Stopping { start_failed, .. }) => {
        self.land_stop(id, exit, start_failed, false);
      }
      (
        TaskReport::Stopped(exit),
        Phase::Starting | Phase::Running { .. } | Phase::Ready,
      ) => {
        self.note_uptime(id);
        self.land_exit(id, exit);
      }
      (
        TaskReport::Started | TaskReport::Ready | TaskReport::Stopped(_),
        phase,
      ) => log::debug!("Ignoring {:?} in {:?}", report, phase),
    }
  }

  /// A commanded stop lands in Idle; the reconciler decides what happens
  /// next from intent. The stop of a failed start lands as a failed exit.
  /// One the kernel `gave_up` on is remembered until the next change, so
  /// that `ls` and a wait on it don't take the stop for a clean one.
  fn land_stop(
    &mut self,
    id: TaskId,
    exit: ExitInfo,
    start_failed: bool,
    gave_up: bool,
  ) {
    if start_failed {
      let exit = ExitInfo {
        ready_timeout: true,
        ..exit
      };
      self.land_exit(id, exit);
    } else {
      self.end_run(id, exit, true);
      let idle = Phase::Idle {
        stop_timed_out: gave_up,
      };
      self.enter(id, idle);
    }
  }

  /// The run ended by itself (or failed to start).
  fn land_exit(&mut self, id: TaskId, exit: ExitInfo) {
    self.end_run(id, exit, false);
    let Some(node) = self.nodes.get_mut(&id) else {
      return;
    };
    let ended = match node.outcome(exit) {
      Outcome::Done => Phase::Done(exit),
      Outcome::Exited => Phase::Exited(exit),
      Outcome::Retry => {
        node.attempts += 1;
        Phase::Backoff {
          exit,
          until: self.now + backoff_delay(node.attempts),
        }
      }
    };
    self.enter(id, ended);
  }

  /// Records how the run ended, and tells of it ahead of the state it
  /// lands in.
  fn end_run(&mut self, id: TaskId, info: ExitInfo, asked: bool) {
    if let Some(node) = self.nodes.get_mut(&id) {
      let end = RunEnd {
        run: node.runs,
        info,
        asked,
      };
      node.last = Some(end);
      self.outputs.push_back(Output::RunEnded(id, end));
    }
  }

  /// The one way a phase begins.
  fn enter(&mut self, id: TaskId, phase: Phase) {
    let Some(node) = self.nodes.get_mut(&id) else {
      return;
    };
    let old = node.phase;
    let was_satisfied = node.is_satisfied();
    node.phase = phase;
    node.epoch += 1;
    if old.deadline().is_some() || phase.deadline().is_some() {
      self.timer_changes.push(id);
    }
    let (was, state) = (old.state(), phase.state());
    let is_satisfied = node.is_satisfied();
    self.untold.insert(id);
    #[cfg(test)]
    if was != state {
      let start_failed = old.reason() == Some(StateReason::ReadyTimeout)
        && was == TaskState::Stopping;
      self.transitions.push((id, was, state, start_failed));
    }
    if matches!(phase, Phase::Ready) {
      self.outputs.push_back(Output::RunReady(id, node.runs));
    }
    self.enqueue(id);
    if was_satisfied != is_satisfied {
      // Dependents' `supported` depends on it.
      self.enqueue_dependents(id);
    }
    if was.is_active() != state.is_active() {
      // The shutdown gate counts active dependents on each dependency.
      self.recount_deps(id, |dep| match state.is_active() {
        true => dep.active_dependents += 1,
        false => dep.active_dependents -= 1,
      });
    }
  }
}
