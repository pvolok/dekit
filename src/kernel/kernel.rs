use std::{
  collections::{HashMap, HashSet, VecDeque},
  sync::{Arc, atomic::AtomicUsize},
  task::{Context, Poll},
  time::{Duration, Instant},
};

use indexmap::IndexSet;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio_util::time::{DelayQueue, delay_queue};

use crate::kernel::kernel_message::{KernelSnapshot, TaskContext};
use crate::kernel::logs::LogStore;
use crate::upgrade::snapshot as snap;

use super::{
  kernel_message::{
    DepExplain, DuplicateRequest, FolderDef, FolderInfo, FolderSettings, Heard,
    KernelCommand, KernelMessage, KernelQuery, MoveError, MoveTask, Place,
    Rebase, RegisterError, Registration, SetTask, SpaceSelector,
    TaskDescription, TaskExplain, TaskInfo, TaskSelector, TaskUpdate, Verb,
    WaitCond, WaitEvent, WaitMark, WaitOn, WaitRequest, WaitTask, WaitVerdict,
    WatchedSet, task_name,
  },
  namespace::Namespace,
  path_trie::PathConflict,
  sub_trie::SubMode,
  task::{
    Effects, ExitInfo, INIT_TASK_ID, NextRun, Run, RunEnd, Task, TaskCmd,
    TaskDef, TaskEffect, TaskHandle, TaskId, TaskKind, TaskNotify, TaskState,
  },
  task_key::{TaskKey, TaskSpaceId},
  task_path::TaskPath,
};

use crate::config::task::DYNAMIC_TAG;
use crate::spec::layer::Deps;
use crate::spec::{Def, Source, field::Field};
use crate::target::Target;

/// How long a hard-killed task may take to report stopped before the
/// kernel gives up waiting.
pub const KILL_WAIT: Duration = Duration::from_secs(10);

const BACKOFF_MIN: Duration = Duration::from_millis(100);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Uptime after which the restart attempt counter resets.
const BACKOFF_RESET: Duration = Duration::from_secs(10);

fn backoff_delay(attempts: u32) -> Duration {
  let exp = attempts.saturating_sub(1).min(16);
  BACKOFF_MIN.saturating_mul(1 << exp).min(BACKOFF_MAX)
}

/// A `WatchSet` in progress, with the set as last sent.
struct SetWatch {
  selectors: Vec<TaskSelector>,
  sender: UnboundedSender<WatchedSet>,
  last: Vec<SetTask>,
}

/// A wait in progress: its set, fixed when it began, and how each task
/// was last reported, so only changes go out.
struct WaitWatch {
  cond: WaitCond,
  /// In list order.
  ids: Vec<TaskId>,
  /// How each task was last reported; filled once the `Set` event has
  /// gone out.
  last: HashMap<TaskId, WaitTask>,
  begun: bool,
  events: UnboundedSender<WaitEvent>,
}

/// Where a task of a wait stands: its mark, and whether it is gone.
#[derive(Clone, Copy)]
struct Standing {
  mark: WaitMark,
  removed: bool,
}

/// An upgrade freeze in progress: which tasks still owe their snapshot,
/// what the others answered, and every message deferred meanwhile.
struct Frozen {
  /// Tasks echo it, so an answer to an earlier, timed-out freeze is not
  /// taken for this one.
  number: u64,
  /// Taken once answered, with the snapshot or the reason it failed.
  reply: Option<FreezeReply>,
  waiting: HashSet<TaskId>,
  snapshots: HashMap<TaskId, snap::ProcessTask>,
  deferred: Vec<KernelMessage>,
}

enum FreezeReply {
  Rpc(tokio::sync::oneshot::Sender<Result<KernelSnapshot, String>>),
  /// The freeze a quit began: the snapshot goes to the save callback,
  /// then the runner quits.
  Quit,
}

/// Writes the graph somewhere the next start finds it.
pub type SaveFn = Box<dyn FnMut(KernelSnapshot) -> Result<(), String> + Send>;

/// A command the kernel sent to a task, logged for the property harness.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SentCmd {
  Start,
  Stop,
  Kill,
}

/// Pathless last; then by space and the place in it, or by id.
type ListKey<'a> = (bool, Option<(&'a TaskSpaceId, Vec<usize>)>, TaskId);

/// A folder in the graph: where it is, and what its entry says.
struct Folder {
  space: TaskSpaceId,
  path: TaskPath,
  settings: FolderSettings,
}

struct Graph {
  sender: UnboundedSender<KernelMessage>,

  quitting: bool,
  next_task_id: Arc<AtomicUsize>,
  logs: Arc<LogStore>,
  tasks: HashMap<TaskId, TaskHandle>,
  /// `edges[a]` contains `b` when `a` requires `b`. Edges from
  /// `INIT_TASK_ID` are pins. Every endpoint is a registered task:
  /// `add_edge` refuses anything else and `remove_task` deletes all
  /// incident edges, so dangling edges cannot exist.
  edges: HashMap<TaskId, HashSet<TaskId>>,
  /// Reverse of `edges`: `redges[b]` contains `a` when `a` requires `b`.
  redges: HashMap<TaskId, HashSet<TaskId>>,
  ns: Namespace,
  /// The folders, by id: nodes in the tree beside the tasks, none of
  /// them in `tasks`.
  folders: HashMap<TaskId, Folder>,
  tags: HashMap<String, HashSet<TaskId>>,

  /// Tasks whose `wanted`/`supported`/drive decision may have changed and
  /// need re-evaluating. Drained by `reconcile`.
  dirty: VecDeque<TaskId>,
  in_queue: HashSet<TaskId>,

  now: Instant,
  /// Tasks whose `deadline` was set, cleared, or re-set at a new epoch
  /// since the runtime last looked; it keeps one timer per task to match.
  timer_changes: Vec<TaskId>,
  /// Effects reported by tasks during the current step; `settle` applies
  /// them one at a time, each against settled state.
  pending_effects: VecDeque<(TaskId, TaskEffect)>,
  set_watches: Vec<SetWatch>,
  waits: Vec<WaitWatch>,
  /// The subscribers that are not tasks (`Listen`), by the id each was
  /// given.
  listeners: HashMap<TaskId, UnboundedSender<Heard>>,
  /// Set whenever a task is added, removed, moved, renamed, retagged, or
  /// redefined, changes state, gains or loses an edge, or comes to be
  /// wanted or not; watches and waits only need checking again then.
  state_changed: bool,
  /// Tasks whose state, `wanted`, or `live` changed, in order; told once
  /// the graph settles, so what a subscriber hears never pairs a new
  /// state with caches not yet recomputed for it.
  untold: IndexSet<TaskId>,
  frozen: Option<Frozen>,
  /// Freezes begun so far; numbers them.
  freezes: u64,
  /// Every state transition and whether the task's start had failed,
  /// for the property harness to check against the legal state diagram.
  #[cfg(test)]
  transitions: Vec<(TaskId, TaskState, TaskState, bool)>,
  /// Every command sent to a task, for the property harness to check
  /// that commands are never silently swallowed.
  #[cfg(test)]
  sent: Vec<(TaskId, SentCmd)>,
}

impl Graph {
  fn new(sender: UnboundedSender<KernelMessage>) -> Self {
    Self {
      sender,

      quitting: false,
      next_task_id: Arc::new(AtomicUsize::new(1)),
      logs: Arc::default(),
      tasks: HashMap::new(),
      edges: HashMap::new(),
      redges: HashMap::new(),
      ns: Namespace::new(),
      folders: HashMap::new(),
      tags: HashMap::new(),

      dirty: VecDeque::new(),
      in_queue: HashSet::new(),

      now: Instant::now(),
      timer_changes: Vec::new(),
      pending_effects: VecDeque::new(),
      set_watches: Vec::new(),
      waits: Vec::new(),
      listeners: HashMap::new(),
      state_changed: false,
      untold: IndexSet::new(),
      frozen: None,
      freezes: 0,
      #[cfg(test)]
      transitions: Vec::new(),
      #[cfg(test)]
      sent: Vec::new(),
    }
  }

  fn context(&self) -> TaskContext {
    TaskContext::new(
      self.next_task_id.clone(),
      self.logs.clone(),
      INIT_TASK_ID,
      self.sender.clone(),
    )
  }

  /// Returns whether the task was registered. `saved` is the lifecycle a
  /// restored task comes back in: in place before its edges are counted
  /// and its `Added` goes out, so nothing has to be corrected afterwards.
  fn register_task_with_id(
    &mut self,
    task_id: TaskId,
    def: TaskDef,
    factory: Box<dyn FnOnce(TaskContext) -> Box<dyn Task>>,
    saved: Option<&snap::Task>,
  ) -> Result<(), RegisterError> {
    self.insert_task(task_id, def, factory, saved)?;
    self.relink();
    Ok(())
  }

  /// `register_task_with_id`, leaving the edges the definitions say to
  /// the caller (`relink`).
  fn insert_task(
    &mut self,
    task_id: TaskId,
    def: TaskDef,
    factory: Box<dyn FnOnce(TaskContext) -> Box<dyn Task>>,
    saved: Option<&snap::Task>,
  ) -> Result<(), RegisterError> {
    if self.tasks.contains_key(&task_id) || self.folders.contains_key(&task_id)
    {
      return Err(RegisterError::IdTaken);
    }
    // Deps must exist: refusing here keeps every edge endpoint a
    // registered task, and a new task has no dependents yet, so no edge
    // added here can close a cycle.
    let deps = self.matching_deps(&def.deps)?;
    // A taken path refuses the whole registration, checked before the
    // factory runs so a refused task spawns nothing.
    let space = def.space.clone();
    let path = match def.path {
      Some(p) => {
        let key = TaskKey::new(space.clone(), p.clone());
        match self.ns.insert(&key, task_id, &def.place) {
          Ok(()) => Some(p),
          Err(conflict) => return Err(self.conflict(key, conflict)),
        }
      }
      None => None,
    };
    self.logs.add_task(task_id);
    let ctx = TaskContext::new(
      self.next_task_id.clone(),
      self.logs.clone(),
      task_id,
      self.sender.clone(),
    );
    let task = factory(ctx);
    let label = def.label.clone();
    let vt = def.vt.clone();
    let mut handle = TaskHandle {
      task,
      state: TaskState::Idle,
      epoch: 0,
      vetoed: false,
      killed: false,
      attempts: 0,
      last_start: None,
      runs: 0,
      last: None,
      deadline: None,
      wanted: false,
      supported: false,
      holds: false,
      live: false,
      wanted_parents: 0,
      active_dependents: 0,
      start_failed: false,
      stop_timed_out: false,
      saved_pin: def.saved_pin,
      kind: def.kind,
      ready: def.ready,
      stop_timeout: def.stop_timeout,
      next: def.next,
      restart: def.restart,
      space: space.clone(),
      path: path.clone(),
      label: def.label,
      vt: def.vt,
      tags: Vec::new(),
      def: def.def,
      origin: def.origin,
      make_copy: def.make_copy,
    };
    if let Some(saved) = saved {
      let state = match saved.state {
        snap::TaskState::Idle {} => TaskState::Idle,
        snap::TaskState::Starting {} => TaskState::Starting,
        snap::TaskState::Running {} => TaskState::Running,
        snap::TaskState::Ready {} => TaskState::Ready,
        snap::TaskState::Stopping {} => TaskState::Stopping,
        snap::TaskState::Backoff(info) => TaskState::Backoff(info.into()),
        snap::TaskState::Done(info) => TaskState::Done(info.into()),
        snap::TaskState::Exited(info) => TaskState::Exited(info.into()),
      };
      // The config may have changed since the save; the task comes back
      // in a state it can be in as now configured (ORCHESTRATION.md
      // "Restore"). A live process follows the current ready check, as
      // after a fresh start. An end state the config would not file its
      // exit as is dropped: the task has not ended as what it now is.
      handle.state = match state {
        TaskState::Running => handle.started_state(),
        TaskState::Backoff(info)
        | TaskState::Done(info)
        | TaskState::Exited(info) => {
          let kept = handle.exit_state(info) == state
            && (!info.ready_timeout || handle.ready.timeout().is_some());
          if kept { state } else { TaskState::Idle }
        }
        TaskState::Idle
        | TaskState::Starting
        | TaskState::Ready
        | TaskState::Stopping => state,
      };
      handle.vetoed = saved.vetoed;
      handle.stop_timed_out =
        saved.stop_timed_out && handle.state == TaskState::Idle;
      handle.saved_pin = saved.saved_pin;
      handle.killed = saved.killed;
      // The verdict of a ready timeout the task no longer has is dropped:
      // its stop lands in Idle.
      handle.start_failed = saved.start_failed
        && handle.state == TaskState::Stopping
        && handle.ready.timeout().is_some();
      handle.attempts = saved.attempts;
      handle.runs = saved.runs;
      handle.last = saved.last.map(Into::into);
      handle.last_start = saved.last_start_secs_ago.map(|secs| {
        self
          .now
          .checked_sub(Duration::from_secs(secs))
          .unwrap_or(self.now)
      });
    }
    // A ready timeout counts from the start; the other timers go on with
    // what was left of them.
    let timer = match handle.state {
      TaskState::Running => handle.ready.timeout().map(|timeout| {
        let elapsed = handle
          .last_start
          .map_or(Duration::ZERO, |start| self.now.duration_since(start));
        timeout.saturating_sub(elapsed)
      }),
      TaskState::Stopping | TaskState::Backoff(_) => {
        Some(Duration::from_millis(
          saved.and_then(|saved| saved.timer_ms).unwrap_or(0),
        ))
      }
      TaskState::Idle
      | TaskState::Starting
      | TaskState::Ready
      | TaskState::Done(_)
      | TaskState::Exited(_) => None,
    };
    let state = handle.state;
    let kind = handle.kind;
    let after = path
      .as_ref()
      .and_then(|p| self.ns.before(&TaskKey::new(space.clone(), p.clone())));
    self.tasks.insert(task_id, handle);
    self.state_changed = true;
    if let Some(delay) = timer {
      self.schedule_state_timeout(task_id, delay);
    }

    self.set_tags(task_id, def.tags);

    for dep_id in deps {
      self.add_edge(task_id, dep_id);
    }
    if def.pinned {
      self.add_edge(INIT_TASK_ID, task_id);
    }
    self.enqueue(task_id);

    self.notify_subscribers(
      task_id,
      space,
      path.clone(),
      TaskNotify::Added {
        path,
        label,
        after,
        kind,
        state,
        vt,
      },
    );
    Ok(())
  }

  /// Registers the tasks and folders, the folders first, all listed in
  /// the order given: a place is held for every path before the first is
  /// registered, and dropped again if what is at it is refused.
  fn register_tasks(
    &mut self,
    tasks: Vec<(Option<&snap::Task>, Registration)>,
  ) -> Vec<Result<(), RegisterError>> {
    let places: Vec<Option<(TaskKey, &Place)>> = tasks
      .iter()
      .map(|(_, registration)| match registration {
        Registration::Task(registration) => {
          let def = &registration.def;
          let path = def.path.clone()?;
          Some((TaskKey::new(def.space.clone(), path), &def.place))
        }
        Registration::Folder(def) => {
          let key = TaskKey::new(def.space.clone(), def.path.clone());
          Some((key, &def.place))
        }
      })
      .collect();
    for (key, place) in places.iter().flatten() {
      self.ns.place(key, place);
    }
    let keys: Vec<Option<TaskKey>> = places
      .into_iter()
      .map(|place| place.map(|(key, _)| key))
      .collect();

    // The folders first: a task under one finds it there, and is listed
    // in it as it shows.
    let folder = |i: &usize| matches!(tasks[*i].1, Registration::Folder(_));
    let (folders, rest): (Vec<usize>, Vec<usize>) =
      (0..tasks.len()).partition(folder);

    let mut tasks: Vec<Option<(Option<&snap::Task>, Registration)>> =
      tasks.into_iter().map(Some).collect();
    let mut results: Vec<Result<(), RegisterError>> =
      tasks.iter().map(|_| Ok(())).collect();
    for i in folders.into_iter().chain(rest) {
      let (saved, registration) = tasks[i].take().expect("ordered once");
      results[i] = match registration {
        Registration::Task(registration) => self.insert_task(
          registration.task_id,
          registration.def,
          registration.factory,
          saved,
        ),
        Registration::Folder(def) => self.register_folder(def),
      };
    }
    self.relink();
    for (key, result) in keys.iter().zip(&results) {
      if let (Some(key), Err(_)) = (key, result) {
        self.ns.prune(key);
      }
    }
    results
  }

  /// Why a task or folder can't go at `key`.
  fn conflict(&self, key: TaskKey, conflict: PathConflict) -> RegisterError {
    match conflict {
      PathConflict::Taken(id) if self.folders.contains_key(&id) => {
        RegisterError::FolderAt(key)
      }
      PathConflict::Taken(_) => RegisterError::PathTaken(key),
      PathConflict::Nested(other) => {
        let other = TaskKey::new(key.space.clone(), other);
        RegisterError::PathNested(key, other)
      }
    }
  }

  fn register_folder(&mut self, def: FolderDef) -> Result<(), RegisterError> {
    if self.tasks.contains_key(&def.id) || self.folders.contains_key(&def.id) {
      return Err(RegisterError::IdTaken);
    }
    let key = TaskKey::new(def.space.clone(), def.path.clone());
    if let Err(conflict) = self.ns.insert_folder(&key, def.id, &def.place) {
      return Err(self.conflict(key, conflict));
    }
    let folder = Folder {
      space: def.space,
      path: def.path,
      settings: def.settings,
    };
    let notify = self.folder_added(&folder);
    self.folders.insert(def.id, folder);
    self.notify_subscribers(def.id, key.space, Some(key.path), notify);
    Ok(())
  }

  /// `FolderAdded` for a folder, listed where it is now.
  fn folder_added(&self, folder: &Folder) -> TaskNotify {
    let key = TaskKey::new(folder.space.clone(), folder.path.clone());
    TaskNotify::FolderAdded {
      path: folder.path.clone(),
      after: self.ns.before(&key),
      collapsed: folder.settings.collapsed,
    }
  }

  /// `Added` for the task or folder at `path`, as it is now.
  fn added_at(
    &self,
    id: TaskId,
    space: &TaskSpaceId,
    path: &TaskPath,
  ) -> Option<TaskNotify> {
    if let Some(folder) = self.folders.get(&id) {
      return Some(self.folder_added(folder));
    }
    let task = self.tasks.get(&id)?;
    Some(TaskNotify::Added {
      after: self.ns.before(&TaskKey::new(space.clone(), path.clone())),
      path: Some(path.clone()),
      label: task.label.clone(),
      kind: task.kind,
      state: task.state,
      vt: task.vt.clone(),
    })
  }

  /// Takes a folder away, leaving what is under it.
  fn remove_folder(&mut self, id: TaskId) -> bool {
    let Some(folder) = self.folders.remove(&id) else {
      return false;
    };
    let key = TaskKey::new(folder.space.clone(), folder.path.clone());
    self.ns.remove_folder(&key);
    self.notify_subscribers(
      id,
      folder.space,
      Some(folder.path),
      TaskNotify::Removed,
    );
    true
  }

  fn set_folder(&mut self, id: TaskId, settings: FolderSettings) -> bool {
    match self.folders.get_mut(&id) {
      Some(folder) => {
        folder.settings = settings;
        true
      }
      None => false,
    }
  }

  /// What `Remove` takes away: the tasks the selector matches, and for a
  /// glob each group and folder it matches with every task and folder
  /// under it; for a folder's id, the folder with what is under it. The
  /// ones the sender may change, each once, in list order.
  fn removal(
    &self,
    sender: TaskId,
    selector: &TaskSelector,
  ) -> (Vec<TaskId>, Vec<TaskId>) {
    let roots: Vec<TaskKey> = match selector {
      TaskSelector::Id(id) => match self.folders.get(id) {
        Some(folder) => {
          vec![TaskKey::new(folder.space.clone(), folder.path.clone())]
        }
        None => Vec::new(),
      },
      TaskSelector::Glob(space, pattern) => self.ns.glob_nodes(space, pattern),
      TaskSelector::Tag(_, _) => Vec::new(),
    };
    let mut tasks: Vec<TaskId> = self.matching_ids(selector);
    let mut folders = Vec::new();
    for root in &roots {
      for (_, id) in self.ns.nodes(root) {
        if self.folders.contains_key(&id) {
          folders.push(id);
        } else {
          tasks.push(id);
        }
      }
    }
    let mut seen = HashSet::new();
    tasks.retain(|id| seen.insert(*id) && self.can_mutate(sender, *id));
    folders
      .retain(|id| seen.insert(*id) && self.can_mutate_folder(sender, *id));
    (tasks, folders)
  }

  /// Begin quitting. Returns true if a quit was already in progress (the
  /// runtime should stop at once).
  fn begin_quit(&mut self) -> bool {
    if self.quitting {
      return true;
    }
    self.quitting = true;
    let ids: Vec<TaskId> = self.tasks.keys().copied().collect();
    for id in ids {
      self.enqueue(id);
    }
    false
  }

  /// Subscribes and replays `Added` for every task and folder already in
  /// scope, in list order.
  /// A listener that hears on a channel: told what is there, then that
  /// it has been, then each change.
  fn listen(
    &mut self,
    id: TaskId,
    key: TaskKey,
    mode: SubMode,
    sender: UnboundedSender<Heard>,
  ) {
    if self.tasks.contains_key(&id) || self.listeners.contains_key(&id) {
      return;
    }
    // Those no one hears any more go now: one on a quiet path is never
    // sent anything that would find it gone.
    let gone: Vec<TaskId> = (self.listeners.iter())
      .filter(|(_, sender)| sender.is_closed())
      .map(|(id, _)| *id)
      .collect();
    for gone in gone {
      self.drop_listener(gone);
    }
    self.listeners.insert(id, sender);
    let there = self.ns.in_scope(&key, mode);
    self.ns.subscribe(id, &key, mode);
    for (path, from) in there {
      if let Some(notify) = self.added_at(from, &key.space, &path) {
        self.deliver(from, notify, HashSet::from([id]));
      }
    }
    if let Some(sender) = self.listeners.get(&id)
      && sender.send(Heard::Caught).is_err()
    {
      self.drop_listener(id);
    }
  }

  fn drop_listener(&mut self, id: TaskId) {
    self.listeners.remove(&id);
    self.ns.remove_subscriber(id);
  }

  fn sender_space(&self, sender: TaskId) -> TaskSpaceId {
    self
      .tasks
      .get(&sender)
      .map_or_else(TaskSpaceId::default_space, |task| task.space.clone())
  }

  fn can_register(&self, sender: TaskId, space: &TaskSpaceId) -> bool {
    !space.is_reserved() || self.sender_space(sender) == *space
  }

  fn can_mutate_folder(&self, sender: TaskId, id: TaskId) -> bool {
    self.folders.get(&id).is_some_and(|folder| {
      !folder.space.is_reserved() || self.sender_space(sender) == folder.space
    })
  }

  fn can_mutate(&self, sender: TaskId, task_id: TaskId) -> bool {
    self.tasks.get(&task_id).is_some_and(|task| {
      !task.space.is_reserved() || self.sender_space(sender) == task.space
    })
  }

  fn take_timer_changes(&mut self) -> Vec<TaskId> {
    std::mem::take(&mut self.timer_changes)
  }

  /// The task's timer: the epoch it is set at and the time left.
  fn timer(&self, task_id: TaskId) -> Option<(u64, Duration)> {
    let task = self.tasks.get(&task_id)?;
    let deadline = task.deadline?;
    Some((task.epoch, deadline.saturating_duration_since(self.now)))
  }

  /// The tasks `selectors` match, each once, in list order.
  fn set_of(&self, selectors: &[TaskSelector]) -> Vec<SetTask> {
    let mut ids: Vec<TaskId> = selectors
      .iter()
      .flat_map(|selector| self.matching_ids(selector))
      .collect::<HashSet<_>>()
      .into_iter()
      .collect();
    ids.sort_by_cached_key(|id| self.list_key(*id));
    let task = |id: TaskId| {
      let task = self.tasks.get(&id)?;
      let active = match task.state {
        TaskState::Starting
        | TaskState::Running
        | TaskState::Ready
        | TaskState::Stopping
        | TaskState::Backoff(_) => true,
        TaskState::Idle | TaskState::Done(_) | TaskState::Exited(_) => false,
      };
      Some(SetTask {
        id,
        name: task_name(id, &task.space, task.path.as_ref()),
        active,
      })
    };
    ids.into_iter().filter_map(task).collect()
  }

  fn watch_set(
    &mut self,
    selectors: Vec<TaskSelector>,
    sender: UnboundedSender<WatchedSet>,
  ) {
    // A watch whose receiver is gone goes now: without a state change,
    // `check_set_watches` would not get to it.
    self.set_watches.retain(|watch| !watch.sender.is_closed());
    let last = self.set_of(&selectors);
    let seq = self.logs.seq();
    if sender
      .send(WatchedSet {
        tasks: last.clone(),
        seq,
      })
      .is_ok()
    {
      self.set_watches.push(SetWatch {
        selectors,
        sender,
        last,
      });
    }
  }

  fn check_set_watches(&mut self, seq: u64) {
    let mut watches = std::mem::take(&mut self.set_watches);
    watches.retain_mut(|watch| {
      let set = self.set_of(&watch.selectors);
      if set == watch.last {
        return !watch.sender.is_closed();
      }
      watch.last = set.clone();
      watch.sender.send(WatchedSet { tasks: set, seq }).is_ok()
    });
    self.set_watches = watches;
  }

  /// Carries out `verb` on the selector's matches (for `up`, its set)
  /// and returns the tasks it acted on.
  fn act(
    &mut self,
    verb: Verb,
    sender: TaskId,
    selector: &TaskSelector,
  ) -> Vec<TaskId> {
    let ids = match verb {
      Verb::Up => self.up_set(sender, selector),
      Verb::Start
      | Verb::Restart
      | Verb::ForceRestart
      | Verb::Stop
      | Verb::Kill
      | Verb::Veto => self.mutable_matching_ids(sender, selector),
    };
    for id in &ids {
      match verb {
        Verb::Up => self.cmd_up(*id),
        Verb::Start => self.cmd_start(*id),
        Verb::Restart => self.cmd_restart(*id),
        Verb::ForceRestart => {
          self.cmd_kill(*id);
          self.cmd_start(*id);
        }
        Verb::Stop => self.cmd_stop(*id),
        Verb::Kill => self.cmd_kill(*id),
        Verb::Veto => self.cmd_veto(*id),
      }
    }
    ids
  }

  // ---- Waits ----

  /// Fixes a wait's set; it is first checked once this step settles, so
  /// a verb it carries out is seen with what it brought about.
  fn begin_wait(&mut self, sender: TaskId, request: WaitRequest) {
    let WaitRequest { on, cond, events } = request;
    let mut ids = match on {
      WaitOn::Matches(selector) => {
        let ids = self.matching_ids(&selector);
        let wanted = |id: &TaskId| self.tasks.get(id).is_some_and(|t| t.wanted);
        // `wait '**'` asks after what should run; a set of tasks nobody
        // wants stays whole, so that it fails saying so.
        if cond == WaitCond::Ready && ids.iter().any(wanted) {
          ids.into_iter().filter(wanted).collect()
        } else {
          ids
        }
      }
      WaitOn::Ids(ids) => ids,
      WaitOn::Act(verb, selector) => self.act(verb, sender, &selector),
    };
    ids.sort_by_cached_key(|id| self.list_key(*id));
    self.waits.push(WaitWatch {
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
  fn check_waits(&mut self, changed: bool) {
    if self.waits.is_empty() {
      return;
    }
    let mut waits = std::mem::take(&mut self.waits);
    waits.retain_mut(|wait| {
      if !changed && wait.begun {
        return !wait.events.is_closed();
      }
      self.advance_wait(wait)
    });
    self.waits = waits;
  }

  /// Reports what changed in the wait's set; false once it has ended.
  fn advance_wait(&self, wait: &mut WaitWatch) -> bool {
    // Where each task stands, before anything is built for the client:
    // most checks find nothing to report.
    let standings: Vec<Standing> = wait
      .ids
      .iter()
      .map(|id| self.wait_standing(wait.cond, *id))
      .collect();
    if !wait.begun {
      wait.begun = true;
      let tasks: Vec<WaitTask> = wait
        .ids
        .iter()
        .zip(&standings)
        .map(|(id, standing)| self.wait_task(wait.cond, *id, None, *standing))
        .collect();
      if wait.events.send(WaitEvent::Set(tasks.clone())).is_err() {
        return false;
      }
      wait.last = tasks.into_iter().map(|t| (t.info.id, t)).collect();
    } else {
      for (id, standing) in wait.ids.iter().zip(&standings) {
        let last = wait.last.get(id);
        if last.is_some_and(|last| self.wait_task_same(last, *id, *standing)) {
          continue;
        }
        let task = self.wait_task(wait.cond, *id, last, *standing);
        if wait
          .events
          .send(WaitEvent::Changed(Box::new(task.clone())))
          .is_err()
        {
          return false;
        }
        wait.last.insert(*id, task);
      }
    }
    match wait_verdict(wait.cond, &standings) {
      Some(verdict) => {
        // The set as it ends, and why each failed task is (not) running.
        let mut last = std::mem::take(&mut wait.last);
        let mut tasks: Vec<WaitTask> = wait
          .ids
          .iter()
          .zip(&standings)
          .map(|(id, standing)| {
            last.remove(id).unwrap_or_else(|| {
              self.wait_task(wait.cond, *id, None, *standing)
            })
          })
          .collect();
        for task in &mut tasks {
          if task.mark == WaitMark::Failed && !task.removed {
            task.why = self.explain(task.info.id);
          }
        }
        let quitting = self.quitting;
        let _ = wait.events.send(WaitEvent::Done {
          verdict,
          tasks,
          quitting,
        });
        false
      }
      None => !wait.events.is_closed(),
    }
  }

  /// Where one task of a wait stands now.
  fn wait_standing(&self, cond: WaitCond, id: TaskId) -> Standing {
    let Some(task) = self.tasks.get(&id) else {
      // A removed task never gets ready; it is no longer running either.
      let mark = match cond {
        WaitCond::Ready => WaitMark::Failed,
        WaitCond::Exit | WaitCond::Down => WaitMark::Met,
      };
      return Standing {
        mark,
        removed: true,
      };
    };
    let running = task.state.is_active();
    let is_live = task.live;
    let mark = match cond {
      WaitCond::Ready if task.is_satisfied() => WaitMark::Met,
      WaitCond::Ready if !is_live => WaitMark::Failed,
      WaitCond::Ready => WaitMark::Pending,
      WaitCond::Exit if running || is_live => WaitMark::Pending,
      WaitCond::Exit if self.ended_badly(task) => WaitMark::Failed,
      WaitCond::Exit => WaitMark::Met,
      // It won't go down by itself: something wants it running.
      WaitCond::Down if is_live => WaitMark::Failed,
      WaitCond::Down if running => WaitMark::Pending,
      WaitCond::Down if task.stop_timed_out => WaitMark::Failed,
      WaitCond::Down => WaitMark::Met,
    };
    Standing {
      mark,
      removed: false,
    }
  }

  /// Whether a task stands as it was last reported; a client hears of
  /// it again only when it doesn't.
  fn wait_task_same(
    &self,
    last: &WaitTask,
    id: TaskId,
    standing: Standing,
  ) -> bool {
    if last.mark != standing.mark || last.removed != standing.removed {
      return false;
    }
    match self.tasks.get(&id) {
      // A removed task's info is how it last was.
      None => true,
      Some(task) => {
        last.info.state == task.state
          && last.info.reason == task.reason()
          && last.info.wanted == task.wanted
          && last.info.live == task.live
          && last.info.path == task.path
          && last.info.label == task.label
      }
    }
  }

  /// One task of a wait as the client hears of it. A removed task keeps
  /// the info it was `last` reported with.
  fn wait_task(
    &self,
    cond: WaitCond,
    id: TaskId,
    last: Option<&WaitTask>,
    standing: Standing,
  ) -> WaitTask {
    let Standing { mark, removed } = standing;
    if removed {
      let info = match last {
        Some(last) => last.info.clone(),
        None => TaskInfo {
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
        },
      };
      return WaitTask {
        info,
        mark,
        blocked_by: None,
        removed: true,
        why: None,
      };
    }
    let blocked_by = match cond {
      WaitCond::Ready | WaitCond::Exit if mark == WaitMark::Failed => {
        let root = self.dead_root(id);
        (root != id).then(|| self.name(root))
      }
      WaitCond::Ready | WaitCond::Exit | WaitCond::Down => None,
    };
    WaitTask {
      info: self.info(id).expect("task is there"),
      mark,
      blocked_by,
      removed: false,
      why: None,
    }
  }

  /// How a task with no process, that won't start again by itself,
  /// ended: badly when its run failed, its stop was given up on, or it
  /// is wanted but held back by a dep that won't get ready.
  fn ended_badly(&self, task: &TaskHandle) -> bool {
    match task.state {
      TaskState::Exited(info) | TaskState::Backoff(info) => !info.success(),
      TaskState::Done(_) => false,
      TaskState::Idle => task.stop_timed_out || task.wanted,
      TaskState::Starting
      | TaskState::Running
      | TaskState::Ready
      | TaskState::Stopping => false,
    }
  }

  /// The task at the root of why `id` is not live: itself, when nothing
  /// wants it or its run has ended, else the first dep in list order its
  /// dependents can't count on, followed down.
  fn dead_root(&self, id: TaskId) -> TaskId {
    let Some(task) = self.tasks.get(&id) else {
      return id;
    };
    if !task.wanted || task.has_ended() {
      return id;
    }
    let mut deps: Vec<TaskId> =
      self.edges.get(&id).into_iter().flatten().copied().collect();
    deps.sort_by_cached_key(|dep| self.list_key(*dep));
    for dep in deps {
      if !self.tasks.get(&dep).is_some_and(|t| t.dependable()) {
        return self.dead_root(dep);
      }
    }
    id
  }

  fn name(&self, id: TaskId) -> String {
    match self.tasks.get(&id) {
      Some(task) => task_name(id, &task.space, task.path.as_ref()),
      None => task_name(id, &TaskSpaceId::default_space(), None),
    }
  }

  // ---- Intent ----

  /// Sets the task's pin as a verb asks. The latest wish replaces what
  /// was saved, so it clears the saved pin (ORCHESTRATION.md "Up").
  fn set_pin(&mut self, task_id: TaskId, pinned: bool) {
    if let Some(task) = self.tasks.get_mut(&task_id) {
      task.saved_pin = false;
    }
    if pinned {
      self.add_edge(INIT_TASK_ID, task_id);
    } else {
      self.remove_edge(INIT_TASK_ID, task_id);
    }
  }

  fn cmd_start(&mut self, task_id: TaskId) {
    self.set_pin(task_id, true);
    self.demand(task_id, true);
  }

  /// `up` for one task of its set: pin it and demand its closure, but a
  /// done job stays done, even this one.
  fn cmd_up(&mut self, task_id: TaskId) {
    self.set_pin(task_id, true);
    self.demand(task_id, false);
  }

  /// A start demands what it needs, down through the deps: vetoed tasks
  /// are released and dead deps revived, so the pull is never blocked by
  /// an earlier stop or crash. Done jobs stay done, except `task_id`
  /// itself when `rerun_done` (a start that targets it); one that stays
  /// done needs none of its deps, so the demand stops there.
  fn demand(&mut self, task_id: TaskId, rerun_done: bool) {
    let mut demanded = vec![task_id];
    let mut seen = HashSet::from([task_id]);
    let mut i = 0;
    while let Some(&id) = demanded.get(i) {
      i += 1;
      let Some(task) = self.tasks.get_mut(&id) else {
        continue;
      };
      // Had the failed start's stop already landed, this demand would
      // revive the task; so it lands in Idle instead.
      let revived = std::mem::take(&mut task.start_failed);
      let state = task.state;
      if revived {
        // It is no longer a run that has ended.
        self.state_changed = true;
        self.enqueue(id);
      }
      self.set_vetoed(id, false);
      let revive = match state {
        TaskState::Backoff(_) | TaskState::Exited(_) => true,
        TaskState::Done(_) => rerun_done && id == task_id,
        TaskState::Idle
        | TaskState::Starting
        | TaskState::Running
        | TaskState::Ready
        | TaskState::Stopping => false,
      };
      if revive {
        self.set_state(id, TaskState::Idle);
      }
      if matches!(state, TaskState::Done(_)) && !revive {
        continue;
      }
      for dep in self.edges.get(&id).into_iter().flatten() {
        if seen.insert(*dep) {
          demanded.push(*dep);
        }
      }
    }
  }

  fn set_vetoed(&mut self, task_id: TaskId, value: bool) {
    let Some(task) = self.tasks.get_mut(&task_id) else {
      return;
    };
    if task.vetoed == value {
      return;
    }
    task.vetoed = value;
    self.enqueue(task_id);
  }

  fn cmd_stop(&mut self, task_id: TaskId) {
    self.set_pin(task_id, false);
    self.stop_if_active(task_id);
  }

  fn cmd_kill(&mut self, task_id: TaskId) {
    self.set_pin(task_id, false);
    let Some(task) = self.tasks.get(&task_id) else {
      return;
    };
    match task.state {
      TaskState::Starting | TaskState::Running | TaskState::Ready => {
        self.set_state(task_id, TaskState::Stopping);
        self.hard_kill(task_id);
      }
      TaskState::Stopping => {
        // Already stopping gracefully: kill now.
        self.hard_kill(task_id);
      }
      TaskState::Idle
      | TaskState::Backoff(_)
      | TaskState::Done(_)
      | TaskState::Exited(_) => (),
    }
  }

  fn cmd_veto(&mut self, task_id: TaskId) {
    self.set_pin(task_id, false);
    self.set_vetoed(task_id, true);
  }

  fn cmd_restart(&mut self, task_id: TaskId) {
    self.cmd_start(task_id);
    self.stop_if_active(task_id);
  }

  fn stop_if_active(&mut self, task_id: TaskId) {
    let Some(task) = self.tasks.get(&task_id) else {
      return;
    };
    match task.state {
      TaskState::Starting | TaskState::Running | TaskState::Ready => {
        self.stop_task(task_id, false);
      }
      TaskState::Idle
      | TaskState::Stopping
      | TaskState::Backoff(_)
      | TaskState::Done(_)
      | TaskState::Exited(_) => (),
    }
  }

  // ---- Edges ----

  fn add_edge(&mut self, from: TaskId, to: TaskId) {
    if from == to || to == INIT_TASK_ID {
      log::warn!("Invalid edge: {:?} -> {:?}", from, to);
      return;
    }
    if !self.tasks.contains_key(&to)
      || (from != INIT_TASK_ID && !self.tasks.contains_key(&from))
    {
      log::warn!("Edge endpoint is not registered: {:?} -> {:?}", from, to);
      return;
    }
    if self.edges.entry(from).or_default().insert(to) {
      self.redges.entry(to).or_default().insert(from);
      // Whether `from` is live turns on its deps.
      self.state_changed = true;
      let parent_holds =
        from == INIT_TASK_ID || self.tasks.get(&from).is_some_and(|t| t.holds);
      let parent_active = from != INIT_TASK_ID
        && self.tasks.get(&from).is_some_and(|t| t.state.is_active());
      if let Some(task) = self.tasks.get_mut(&to) {
        if parent_holds {
          task.wanted_parents += 1;
        }
        if parent_active {
          task.active_dependents += 1;
        }
      }
    }
    // `to`'s wanted may change (new parent);
    self.enqueue(to);
    // `from`'s supported may change (new dependency).
    self.enqueue(from);
  }

  fn remove_edge(&mut self, from: TaskId, to: TaskId) {
    let removed = match self.edges.get_mut(&from) {
      Some(set) => {
        let removed = set.remove(&to);
        if set.is_empty() {
          self.edges.remove(&from);
        }
        removed
      }
      None => false,
    };
    if removed {
      self.state_changed = true;
      if let Some(set) = self.redges.get_mut(&to) {
        set.remove(&from);
        if set.is_empty() {
          self.redges.remove(&to);
        }
      }
      let parent_holds =
        from == INIT_TASK_ID || self.tasks.get(&from).is_some_and(|t| t.holds);
      let parent_active = from != INIT_TASK_ID
        && self.tasks.get(&from).is_some_and(|t| t.state.is_active());
      if let Some(task) = self.tasks.get_mut(&to) {
        if parent_holds {
          task.wanted_parents -= 1;
        }
        if parent_active {
          task.active_dependents -= 1;
        }
      }
    }
    self.enqueue(to);
    self.enqueue(from);
  }

  // ---- Reconciliation ----

  fn enqueue(&mut self, id: TaskId) {
    if id != INIT_TASK_ID
      && self.tasks.contains_key(&id)
      && self.in_queue.insert(id)
    {
      self.dirty.push_back(id);
    }
  }

  fn pop_dirty(&mut self) -> Option<TaskId> {
    let id = self.dirty.pop_front()?;
    self.in_queue.remove(&id);
    Some(id)
  }

  /// Re-evaluate every task that requires `id`: their `supported` reads
  /// `id`'s `supported` and satisfied state.
  fn enqueue_parents(&mut self, id: TaskId) {
    if let Some(parents) = self.redges.get(&id) {
      let parents: Vec<TaskId> = parents.iter().copied().collect();
      for p in parents {
        self.enqueue(p);
      }
    }
  }

  /// Complete the current step: apply queued effects and reconcile until
  /// both are exhausted. Effects are applied before any driving, so a
  /// stop decided by the reconciler can never overtake an exit the task
  /// already reported (a job's success must land in Done, not Idle).
  ///
  /// Termination relies on: drives are the only Idle -> Starting source,
  /// and self-exits (and the stop of a failed start) land in
  /// Backoff/Done/Exited, which only timers (arriving as later messages)
  /// can leave. A restart mode that retries
  /// within the same step would loop here.
  fn settle(&mut self) {
    let budget = self.tasks.len() * 16 + 64;
    let mut steps = 0;
    loop {
      if let Some((task_id, effect)) = self.pending_effects.pop_front() {
        match effect {
          TaskEffect::Started => self.on_task_started(task_id),
          TaskEffect::Ready => self.on_task_ready(task_id),
          TaskEffect::Stopped(info) => self.on_task_stopped(task_id, info),
        }
      } else if !self.dirty.is_empty() {
        self.reconcile_round();
      } else {
        break;
      }
      steps += 1;
      if steps > budget {
        // Keep the queues: the work continues on the next message
        // instead of leaving the caches silently stale.
        log::warn!("Settle did not finish after {} steps", steps);
        return;
      }
    }
    #[cfg(debug_assertions)]
    self.debug_check_invariants();
  }

  /// One reconcile round: propagate caches to a fixed point, then drive
  /// the affected tasks against that snapshot.
  fn reconcile_round(&mut self) {
    let mut to_drive: Vec<TaskId> = Vec::new();
    let mut seen: HashSet<TaskId> = HashSet::new();
    while let Some(id) = self.pop_dirty() {
      if seen.insert(id) {
        to_drive.push(id);
      }
      self.recompute_caches(id);
    }
    for id in to_drive {
      self.drive_task(id);
    }
  }

  /// Recompute one task's cached `wanted`/`holds`/`supported`/`live` from
  /// its neighbors' caches, propagating any change outward.
  fn recompute_caches(&mut self, id: TaskId) {
    if !self.tasks.contains_key(&id) {
      return;
    }

    let new_wanted = self.compute_wanted(id);
    if self.tasks[&id].wanted != new_wanted {
      self.tasks.get_mut(&id).unwrap().wanted = new_wanted;
      // Whether a task is live turns on it.
      self.state_changed = true;
      self.untold.insert(id);
    }

    let task = &self.tasks[&id];
    let new_holds = task.wanted && !task.has_ended();
    if task.holds != new_holds {
      self.tasks.get_mut(&id).unwrap().holds = new_holds;
      // Its deps count it among the tasks that hold them.
      if let Some(deps) = self.edges.get(&id) {
        let deps: Vec<TaskId> = deps.iter().copied().collect();
        for dep in deps {
          if let Some(t) = self.tasks.get_mut(&dep) {
            if new_holds {
              t.wanted_parents += 1;
            } else {
              t.wanted_parents -= 1;
            }
          }
          self.enqueue(dep);
        }
      }
    }

    let new_supported = self.compute_supported(id);
    if self.tasks[&id].supported != new_supported {
      self.tasks.get_mut(&id).unwrap().supported = new_supported;
      // Parents' `supported` is computed from this one.
      self.enqueue_parents(id);
    }

    let new_live = self.compute_live(id);
    if self.tasks[&id].live != new_live {
      self.tasks.get_mut(&id).unwrap().live = new_live;
      // Waits turn on it.
      self.state_changed = true;
      self.untold.insert(id);
      // Parents' `live` is computed from this one.
      self.enqueue_parents(id);
    }
  }

  /// Move a single task toward its intent, given its cached `supported`.
  fn drive_task(&mut self, id: TaskId) {
    let task = self.tasks.get(&id).expect("queued id live");
    let state = task.state;
    if task.supported {
      match state {
        TaskState::Idle => self.start_task(id),
        TaskState::Starting
        | TaskState::Running
        | TaskState::Ready
        | TaskState::Stopping
        | TaskState::Backoff(_)
        | TaskState::Done(_)
        | TaskState::Exited(_) => (),
      }
    } else {
      match state {
        TaskState::Starting | TaskState::Running | TaskState::Ready => {
          // Ordered shutdown: dependents go down first.
          if !self.has_active_dependent(id) {
            self.stop_task(id, false);
          }
        }
        TaskState::Backoff(_) => {
          // Cancel a pending retry.
          self.set_state(id, TaskState::Idle);
        }
        TaskState::Idle
        | TaskState::Stopping
        | TaskState::Done(_)
        | TaskState::Exited(_) => (),
      }
    }
  }

  /// Whether `id` should be up: reachable from a pin through non-vetoed
  /// tasks whose runs are not over. Reads the counted parents that hold
  /// it (a pin counts as one).
  fn compute_wanted(&self, id: TaskId) -> bool {
    if self.quitting {
      return false;
    }
    let task = self.tasks.get(&id).expect("queued id live");
    !task.vetoed && task.wanted_parents > 0
  }

  /// Whether `id` may run right now: wanted, with every dependency supported
  /// and currently satisfied. A run that has ended, a done job's say, needs
  /// no more of its deps. Reads only the cached `supported`/state of
  /// immediate dependencies.
  fn compute_supported(&self, id: TaskId) -> bool {
    let task = self.tasks.get(&id).expect("queued id live");
    if !task.wanted {
      return false;
    }
    if task.has_ended() {
      return true;
    }
    let Some(deps) = self.edges.get(&id) else {
      return true;
    };
    deps.iter().all(|d| {
      self
        .tasks
        .get(d)
        .is_some_and(|t| t.supported && t.is_satisfied())
    })
  }

  /// Whether `id` will run, or keep running, without anyone acting:
  /// wanted, its run not over, and every dependency dependable.
  /// Reads only the cached `live`/state of immediate dependencies.
  fn compute_live(&self, id: TaskId) -> bool {
    let task = self.tasks.get(&id).expect("queued id live");
    if !task.wanted || task.has_ended() {
      return false;
    }
    let Some(deps) = self.edges.get(&id) else {
      return true;
    };
    deps
      .iter()
      .all(|d| self.tasks.get(d).is_some_and(|t| t.dependable()))
  }

  fn has_active_dependent(&self, task_id: TaskId) -> bool {
    self
      .tasks
      .get(&task_id)
      .is_some_and(|t| t.active_dependents > 0)
  }

  fn no_active_tasks(&self) -> bool {
    self.tasks.values().all(|task| !task.state.is_active())
  }

  /// Oracle: recompute `wanted`/`supported` from scratch and assert the
  /// incrementally-maintained caches agree. Debug builds only.
  #[cfg(debug_assertions)]
  fn debug_check_invariants(&self) {
    let wanted = self.oracle_wanted_set();
    let supported = self.oracle_supported_set(&wanted);
    let mut live = HashMap::new();
    for (id, task) in &self.tasks {
      debug_assert_eq!(
        task.live,
        self.oracle_live(*id, &wanted, &supported, &mut live),
        "cached live disagrees with oracle for {:?}",
        id
      );
      debug_assert_eq!(
        task.wanted,
        wanted.contains(id),
        "cached wanted disagrees with oracle for {:?}",
        id
      );
      debug_assert_eq!(
        task.supported,
        supported.contains(id),
        "cached supported disagrees with oracle for {:?}",
        id
      );
      debug_assert_eq!(
        task.holds,
        task.wanted && !task.has_ended(),
        "cached holds disagrees for {:?}",
        id
      );
      let mut wanted_parents = 0;
      let mut active_dependents = 0;
      if let Some(parents) = self.redges.get(id) {
        for p in parents {
          if *p == INIT_TASK_ID {
            wanted_parents += 1;
            continue;
          }
          if let Some(t) = self.tasks.get(p) {
            if t.holds {
              wanted_parents += 1;
            }
            if t.state.is_active() {
              active_dependents += 1;
            }
          }
        }
      }
      debug_assert_eq!(
        task.wanted_parents, wanted_parents,
        "wanted_parents counter disagrees with oracle for {:?}",
        id
      );
      debug_assert_eq!(
        task.active_dependents, active_dependents,
        "active_dependents counter disagrees with oracle for {:?}",
        id
      );
    }
  }

  #[cfg(debug_assertions)]
  fn oracle_wanted_set(&self) -> HashSet<TaskId> {
    let mut wanted = HashSet::new();
    if self.quitting {
      return wanted;
    }
    let mut seen: HashSet<TaskId> = HashSet::from([INIT_TASK_ID]);
    let mut stack = vec![INIT_TASK_ID];
    while let Some(from) = stack.pop() {
      // A run that has ended lets its deps go.
      if self.tasks.get(&from).is_some_and(|t| t.has_ended()) {
        continue;
      }
      let Some(tos) = self.edges.get(&from) else {
        continue;
      };
      for to in tos {
        if !seen.insert(*to) {
          continue;
        }
        let Some(task) = self.tasks.get(to) else {
          continue;
        };
        if task.vetoed {
          continue;
        }
        wanted.insert(*to);
        stack.push(*to);
      }
    }
    wanted
  }

  #[cfg(debug_assertions)]
  fn oracle_supported_set(&self, wanted: &HashSet<TaskId>) -> HashSet<TaskId> {
    let mut memo: HashMap<TaskId, bool> = HashMap::new();
    for id in self.tasks.keys() {
      self.oracle_supported(*id, wanted, &mut memo);
    }
    memo
      .into_iter()
      .filter_map(|(id, ok)| if ok { Some(id) } else { None })
      .collect()
  }

  #[cfg(debug_assertions)]
  fn oracle_supported(
    &self,
    id: TaskId,
    wanted: &HashSet<TaskId>,
    memo: &mut HashMap<TaskId, bool>,
  ) -> bool {
    if let Some(ok) = memo.get(&id) {
      return *ok;
    }
    let mut ok = wanted.contains(&id);
    let ended = self.tasks.get(&id).is_some_and(|t| t.has_ended());
    if ok
      && !ended
      && let Some(deps) = self.edges.get(&id)
    {
      for dep in deps {
        if !self.oracle_supported(*dep, wanted, memo)
          || !self.tasks.get(dep).is_some_and(|t| t.is_satisfied())
        {
          ok = false;
          break;
        }
      }
    }
    memo.insert(id, ok);
    ok
  }

  #[cfg(debug_assertions)]
  fn oracle_live(
    &self,
    id: TaskId,
    wanted: &HashSet<TaskId>,
    supported: &HashSet<TaskId>,
    memo: &mut HashMap<TaskId, bool>,
  ) -> bool {
    if let Some(live) = memo.get(&id) {
      return *live;
    }
    let live = wanted.contains(&id)
      && self.tasks.get(&id).is_some_and(|task| !task.has_ended())
      && self.edges.get(&id).is_none_or(|deps| {
        deps.iter().all(|dep| {
          let satisfied = self.tasks.get(dep).is_some_and(|t| t.is_satisfied());
          (satisfied && supported.contains(dep))
            || self.oracle_live(*dep, wanted, supported, memo)
        })
      });
    memo.insert(id, live);
    live
  }

  // ---- Driving tasks ----

  fn start_task(&mut self, task_id: TaskId) {
    let now = self.now;
    let task = self.tasks.get_mut(&task_id).expect("driven id live");
    task.last_start = Some(now);
    // A run starts from the definition as it is now.
    let changed = match task.next.take() {
      Some(next) => task.adopt(*next),
      None => false,
    };
    let run = task.def.as_ref().map(|def| {
      Box::new(Run {
        spec: def.spec().clone(),
        path: task.path.clone(),
      })
    });
    if changed {
      self.notify_changed(task_id);
    }
    self.set_state(task_id, TaskState::Starting);
    self.send_cmd(task_id, TaskCmd::Start(run));
  }

  /// `start_failed`: the stop lands as a failed exit (see `land_stop`).
  fn stop_task(&mut self, task_id: TaskId, start_failed: bool) {
    self.set_state(task_id, TaskState::Stopping);
    let task = self.tasks.get_mut(&task_id).expect("driven id live");
    task.start_failed = start_failed;
    let grace = task.stop_timeout;
    self.schedule_state_timeout(task_id, grace);
    self.send_cmd(task_id, TaskCmd::Stop);
  }

  /// Not ready within the ready timeout: stop it; the stop lands as a
  /// failed exit.
  fn fail_start(&mut self, task_id: TaskId) {
    log::info!("Task {:?} was not ready in time; stopping it", task_id);
    self.stop_task(task_id, true);
  }

  fn hard_kill(&mut self, task_id: TaskId) {
    let task = self.tasks.get_mut(&task_id).expect("driven id live");
    task.killed = true;
    // Manual bump: the stop grace's timer is replaced by the kill wait's.
    task.epoch += 1;
    self.send_cmd(task_id, TaskCmd::Kill);
    self.schedule_state_timeout(task_id, KILL_WAIT);
  }

  fn send_cmd(&mut self, task_id: TaskId, cmd: TaskCmd) {
    #[cfg(test)]
    match &cmd {
      TaskCmd::Start(_) => self.sent.push((task_id, SentCmd::Start)),
      TaskCmd::Stop => self.sent.push((task_id, SentCmd::Stop)),
      TaskCmd::Kill => self.sent.push((task_id, SentCmd::Kill)),
      TaskCmd::Msg(_) | TaskCmd::Freeze(_) | TaskCmd::Thaw => (),
    }
    let mut fx = Effects::new();
    if let Some(task) = self.tasks.get_mut(&task_id) {
      task.task.handle_cmd(cmd, &mut fx);
    }
    self.queue_effects(task_id, &mut fx);
  }

  /// Sets the timer on the task's current state, at its current epoch.
  fn schedule_state_timeout(&mut self, task_id: TaskId, delay: Duration) {
    if let Some(task) = self.tasks.get_mut(&task_id) {
      task.deadline = Some(self.now + delay);
      self.timer_changes.push(task_id);
    }
  }

  fn on_state_timeout(&mut self, task_id: TaskId, epoch: u64) {
    let Some(task) = self.tasks.get_mut(&task_id) else {
      return;
    };
    if task.epoch != epoch {
      return;
    }
    // This timer has run out.
    task.deadline = None;
    self.timer_changes.push(task_id);
    let task = &self.tasks[&task_id];
    match task.state {
      TaskState::Backoff(_) => {
        // Retry delay is over; the reconciler restarts it if still wanted.
        self.set_state(task_id, TaskState::Idle);
      }
      TaskState::Stopping => {
        if task.killed {
          // The task ignored a hard kill for a full grace period; stop
          // waiting so the graph (and quit) can make progress. Land like
          // any completed stop: the reconciler restarts the task if it is
          // still wanted (a Start during the grace must not be lost). The
          // real process may be leaked.
          log::warn!("Task {:?} did not stop after kill; giving up", task_id);
          let start_failed = task.start_failed;
          self.land_stop(task_id, ExitInfo::error());
          // Remembered until the next state change, so that `ls` and a
          // wait on it don't take the stop for a clean one.
          if !start_failed
            && let Some(task) = self.tasks.get_mut(&task_id)
            && task.state == TaskState::Idle
          {
            task.stop_timed_out = true;
            self.state_changed = true;
          }
        } else {
          // The stop was ignored for the whole grace period: hard-kill.
          self.hard_kill(task_id);
        }
      }
      TaskState::Running => {
        // Only a ready timeout is armed in Running.
        if task.ready.timeout().is_some() {
          self.fail_start(task_id);
        }
      }
      TaskState::Idle
      | TaskState::Starting
      | TaskState::Ready
      | TaskState::Done(_)
      | TaskState::Exited(_) => (),
    }
  }

  // ---- Task reports ----

  fn on_task_started(&mut self, task_id: TaskId) {
    let Some(task) = self.tasks.get(&task_id) else {
      return;
    };
    match task.state {
      TaskState::Starting => {
        let state = task.started_state();
        let timeout = task.ready.timeout();
        self.set_state(task_id, state);
        if state == TaskState::Running
          && let Some(timeout) = timeout
        {
          self.schedule_state_timeout(task_id, timeout);
        }
      }
      TaskState::Idle
      | TaskState::Running
      | TaskState::Ready
      | TaskState::Stopping
      | TaskState::Backoff(_)
      | TaskState::Done(_)
      | TaskState::Exited(_) => {
        log::debug!("Ignoring started report in {:?}", task.state);
      }
    }
  }

  fn on_task_ready(&mut self, task_id: TaskId) {
    let Some(task) = self.tasks.get(&task_id) else {
      return;
    };
    match task.state {
      TaskState::Running => self.set_state(task_id, TaskState::Ready),
      TaskState::Idle
      | TaskState::Starting
      | TaskState::Ready
      | TaskState::Stopping
      | TaskState::Backoff(_)
      | TaskState::Done(_)
      | TaskState::Exited(_) => {
        log::debug!("Ignoring ready report in {:?}", task.state);
      }
    }
  }

  fn on_task_stopped(&mut self, task_id: TaskId, info: ExitInfo) {
    let now = self.now;
    let Some(task) = self.tasks.get_mut(&task_id) else {
      return;
    };
    match task.state {
      TaskState::Stopping => self.land_stop(task_id, info),
      TaskState::Starting | TaskState::Running | TaskState::Ready => {
        // Only a start that got up (ready, or running for a job) and
        // stayed up ends the backoff; one that never got ready counts,
        // however long it ran.
        let uptime = task.last_start.map(|t| now.duration_since(t));
        if task.state.is_up(task.kind)
          && uptime.is_some_and(|t| t > BACKOFF_RESET)
        {
          task.attempts = 0;
        }
        self.land_exit(task_id, info);
      }
      TaskState::Idle
      | TaskState::Backoff(_)
      | TaskState::Done(_)
      | TaskState::Exited(_) => {
        log::debug!("Ignoring stop report in {:?}", task.state);
      }
    }
  }

  /// A commanded stop lands in Idle; the reconciler decides what happens
  /// next from intent. The stop of a failed start lands as a failed exit.
  fn land_stop(&mut self, task_id: TaskId, info: ExitInfo) {
    let Some(task) = self.tasks.get(&task_id) else {
      return;
    };
    if task.start_failed {
      let info = ExitInfo {
        ready_timeout: true,
        ..info
      };
      self.land_exit(task_id, info);
    } else {
      self.end_run(task_id, info, true);
      self.set_state(task_id, TaskState::Idle);
    }
  }

  /// Records how the run ended, and tells of it ahead of the state it
  /// lands in.
  fn end_run(&mut self, task_id: TaskId, info: ExitInfo, asked: bool) {
    let Some(task) = self.tasks.get_mut(&task_id) else {
      return;
    };
    let end = RunEnd {
      run: task.runs,
      info,
      asked,
    };
    task.last = Some(end);
    self.notify_task(task_id, TaskNotify::RunEnded(end));
  }

  /// The task ended on its own (or failed to start): a job's success is
  /// done; else it backs off and retries if its restart mode says so, or
  /// stays exited.
  fn land_exit(&mut self, task_id: TaskId, info: ExitInfo) {
    self.end_run(task_id, info, false);
    let Some(task) = self.tasks.get_mut(&task_id) else {
      return;
    };
    let state = task.exit_state(info);
    let delay = match state {
      TaskState::Backoff(_) => {
        task.attempts += 1;
        Some(backoff_delay(task.attempts))
      }
      TaskState::Idle
      | TaskState::Starting
      | TaskState::Running
      | TaskState::Ready
      | TaskState::Stopping
      | TaskState::Done(_)
      | TaskState::Exited(_) => None,
    };
    self.set_state(task_id, state);
    if let Some(delay) = delay {
      self.schedule_state_timeout(task_id, delay);
    }
  }

  // ---- State / bookkeeping ----

  fn set_state(&mut self, task_id: TaskId, state: TaskState) {
    let Some(task) = self.tasks.get_mut(&task_id) else {
      return;
    };
    if task.state == state {
      return;
    }
    let was_satisfied = task.is_satisfied();
    let was_active = task.state.is_active();
    #[cfg(test)]
    let (old_state, start_failed) = (task.state, task.start_failed);
    task.state = state;
    task.epoch += 1;
    if state == TaskState::Starting {
      task.runs += 1;
    }
    let run = task.runs;
    task.killed = false;
    task.start_failed = false;
    task.stop_timed_out = false;
    // The epoch bump ended whatever timer was running.
    if task.deadline.take().is_some() {
      self.timer_changes.push(task_id);
    }
    self.state_changed = true;
    self.untold.insert(task_id);
    let now_satisfied = task.is_satisfied();

    #[cfg(test)]
    self
      .transitions
      .push((task_id, old_state, state, start_failed));
    match state {
      TaskState::Starting => {
        self.notify_task(task_id, TaskNotify::RunStarted(run))
      }
      TaskState::Ready => self.notify_task(task_id, TaskNotify::RunReady(run)),
      TaskState::Idle
      | TaskState::Running
      | TaskState::Stopping
      | TaskState::Backoff(_)
      | TaskState::Done(_)
      | TaskState::Exited(_) => (),
    }
    self.enqueue(task_id);
    if was_satisfied != now_satisfied {
      // Dependents' `supported` depends on whether this task is satisfied.
      self.enqueue_parents(task_id);
    }
    if was_active != state.is_active() {
      // The shutdown gate counts active dependents on each dependency.
      let now_active = state.is_active();
      if let Some(deps) = self.edges.get(&task_id) {
        let deps: Vec<TaskId> = deps.iter().copied().collect();
        for dep in deps {
          if let Some(t) = self.tasks.get_mut(&dep) {
            if now_active {
              t.active_dependents += 1;
            } else {
              t.active_dependents -= 1;
            }
          }
          self.enqueue(dep);
        }
      }
    }
  }

  fn remove_task(&mut self, task_id: TaskId) {
    let Some(mut handle) = self.tasks.remove(&task_id) else {
      return;
    };
    self.logs.remove_task(task_id);
    self.state_changed = true;
    if handle.deadline.is_some() {
      self.timer_changes.push(task_id);
    }
    // Queued ids must be live when reconciliation drives them.
    if self.in_queue.remove(&task_id) {
      self.dirty.retain(|d| *d != task_id);
    }
    if handle.state.is_active() {
      let mut fx = Effects::new();
      handle.task.handle_cmd(TaskCmd::Kill, &mut fx);
    }
    if let Some(path) = &handle.path {
      let key = TaskKey::new(handle.space.clone(), path.clone());
      self.ns.remove(&key);
    }
    self.unindex_tags(task_id, &handle.tags);

    let held = handle.holds;
    let was_active = handle.state.is_active();
    if let Some(deps) = self.edges.remove(&task_id) {
      for dep in deps {
        if let Some(set) = self.redges.get_mut(&dep) {
          set.remove(&task_id);
        }
        if let Some(t) = self.tasks.get_mut(&dep) {
          if held {
            t.wanted_parents -= 1;
          }
          if was_active {
            t.active_dependents -= 1;
          }
        }
        // A lost parent may make the dependency no longer wanted.
        self.enqueue(dep);
      }
    }
    if let Some(dependents) = self.redges.remove(&task_id) {
      for from in dependents {
        if let Some(set) = self.edges.get_mut(&from) {
          set.remove(&task_id);
        }
        // A lost dependency changes the dependent's `supported`.
        self.enqueue(from);
      }
    }

    self.notify_subscribers(
      task_id,
      handle.space,
      handle.path,
      TaskNotify::Removed,
    );
  }

  fn set_task_label(&mut self, task_id: TaskId, label: Option<String>) {
    let Some(task) = self.tasks.get_mut(&task_id) else {
      return;
    };
    if task.label == label {
      return;
    }
    let next = task.next.as_mut().and_then(|next| next.def.as_mut());
    for def in task.def.iter_mut().chain(next) {
      let here = def.labeled(label.clone());
      if let Ok(labeled) = Def::new(def.base().clone(), here) {
        *def = labeled;
      }
    }
    task.label = label;
    self.state_changed = true;
    self.notify_changed(task_id);
  }

  /// Brings the edges of the tasks made from definitions in line with the
  /// deps those say, whatever changed: a dep has its edge while a task is
  /// at its path. One that would close a cycle is left without.
  fn relink(&mut self) {
    let mut declared: Vec<(TaskId, Vec<TaskId>)> = self
      .tasks
      .iter()
      .filter_map(|(id, task)| {
        let deps = task.def()?.flat().deps();
        Some((*id, deps.iter().filter_map(|dep| self.dep(dep)).collect()))
      })
      .collect();
    declared.sort_unstable();
    for (id, deps) in &declared {
      let edges = self.edges.get(id).into_iter().flatten();
      let gone: Vec<TaskId> =
        edges.copied().filter(|dep| !deps.contains(dep)).collect();
      for dep in gone {
        self.remove_edge(*id, dep);
      }
    }
    for (id, deps) in declared {
      for dep in deps {
        if self
          .edges
          .get(&id)
          .is_some_and(|edges| edges.contains(&dep))
        {
          continue;
        }
        if self.requires(dep, id) {
          log::warn!(
            "{} does not wait for {}, which needs it",
            self.name(id),
            self.name(dep)
          );
          continue;
        }
        self.add_edge(id, dep);
      }
    }
  }

  /// The task a definition's dep names, if it is there.
  fn dep(&self, dep: &str) -> Option<TaskId> {
    let key = dep.parse::<Target>().ok()?.selector().ok()?;
    self.matching_ids(&key).into_iter().next()
  }

  /// Refuses the deps a definition has that it did not have before (`was`)
  /// when there is no such task, or it needs the task (`of`) itself.
  fn check_new_deps(
    &self,
    of: Option<TaskId>,
    was: &[String],
    now: &[String],
  ) -> Result<(), RegisterError> {
    let new: Vec<String> = now
      .iter()
      .filter(|dep| !was.contains(dep))
      .cloned()
      .collect();
    let selectors = crate::command::dep_keys(&new)
      .map_err(|err| RegisterError::Invalid(err.to_string()))?;
    for dep in self.matching_deps(&selectors)? {
      if of.is_some_and(|of| self.requires(dep, of)) {
        return Err(RegisterError::DepCycle(self.name(dep)));
      }
    }
    Ok(())
  }

  /// Tells of each task whose state, `wanted`, or `live` changed, as
  /// the graph settled.
  fn notify_untold(&mut self) {
    for id in std::mem::take(&mut self.untold) {
      let Some(task) = self.tasks.get(&id) else {
        continue;
      };
      let (space, path) = (task.space.clone(), task.path.clone());
      let notify = TaskNotify::StateChanged(task.state);
      self.notify_subscribers(id, space, path, notify);
    }
  }

  /// Tells the subscribers what the task is called now, and what it is.
  fn notify_changed(&mut self, task_id: TaskId) {
    let Some(task) = self.tasks.get(&task_id) else {
      return;
    };
    let (space, path) = (task.space.clone(), task.path.clone());
    let notify = TaskNotify::Changed {
      label: task.label.clone(),
      kind: task.kind,
    };
    self.notify_subscribers(task_id, space, path, notify);
  }

  /// Whether `from` is `to` or needs it, directly or through others.
  fn requires(&self, from: TaskId, to: TaskId) -> bool {
    self.closure(from).contains(&to)
  }

  /// The task and every task it needs, each once, nearest first.
  fn closure(&self, task_id: TaskId) -> Vec<TaskId> {
    let mut closure = vec![task_id];
    let mut seen: HashSet<TaskId> = HashSet::from([task_id]);
    let mut i = 0;
    while i < closure.len() {
      for dep in self.edges.get(&closure[i]).into_iter().flatten() {
        if seen.insert(*dep) {
          closure.push(*dep);
        }
      }
      i += 1;
    }
    closure
  }

  /// The tasks the selectors match, each once, refused when one matches
  /// nothing.
  fn matching_deps(
    &self,
    selectors: &[TaskSelector],
  ) -> Result<Vec<TaskId>, RegisterError> {
    let mut deps = Vec::new();
    for selector in selectors {
      let ids = self.matching_ids(selector);
      if ids.is_empty() {
        return Err(RegisterError::MissingDep(selector.clone()));
      }
      for id in ids {
        if !deps.contains(&id) {
          deps.push(id);
        }
      }
    }
    Ok(deps)
  }

  /// What an update makes of a task's definition, or why it is refused.
  fn updated(
    &self,
    task_id: TaskId,
    update: &TaskUpdate,
  ) -> Result<Def, RegisterError> {
    let now = self.tasks.get(&task_id).and_then(TaskHandle::def);
    // A task with no definition has none to change.
    let now = now.ok_or(RegisterError::NoDefinition)?;
    if update.was.as_ref().is_some_and(|was| was != now.here()) {
      return Err(RegisterError::Changed);
    }
    let def = Def::new(now.base().clone(), update.here.clone())
      .map_err(|err| RegisterError::Invalid(format!("{err:#}")))?;
    let (was, deps) = (now.flat().deps(), def.flat().deps());
    self.check_new_deps(Some(task_id), was, deps)?;
    Ok(def)
  }

  /// Gives a task its config entry as it is now for its base.
  fn rebase(
    &mut self,
    sender: TaskId,
    to: Rebase,
  ) -> Result<(), RegisterError> {
    if !self.can_mutate(sender, to.id) {
      return Err(RegisterError::Changed);
    }
    let now = self.tasks.get(&to.id).ok_or(RegisterError::Changed)?.def();
    let def = now
      .ok_or(RegisterError::NoDefinition)?
      .rebase(to.base)
      .map_err(|err| RegisterError::Invalid(format!("{err:#}")))?;
    self.set_def(to.id, def, Some(to.origin));
    Ok(())
  }

  /// Redefines a task, leaving its edges to the caller (`relink`); with
  /// `origin`, it comes from there from now on.
  fn set_def(&mut self, task_id: TaskId, def: Def, origin: Option<Source>) {
    let Some(task) = self.tasks.get_mut(&task_id) else {
      return;
    };
    if let Some(origin) = origin {
      task.origin = Some(origin);
    }
    let spec = def.spec().clone();
    let same = task.def().is_some_and(|now| now.spec() == def.spec());
    // A run, under way or ended, goes on as it started: the new
    // definition is the next one's.
    let next = NextRun::of(def);
    if same {
      // It runs the same, whoever says so now.
      match &mut task.next {
        Some(was) => was.def = next.def,
        None => task.def = next.def,
      }
    } else if task.state == TaskState::Idle {
      task.adopt(next);
      task.next = None;
    } else {
      task.next = Some(Box::new(next));
    }
    // What happens around its runs follows at once.
    task.restart = spec.autorestart;
    task.label = spec.label.clone();
    // Its restart mode and kind decide whether its run has ended.
    self.state_changed = true;
    self.set_tags(task_id, spec.all_tags());
    self.notify_changed(task_id);
    self.enqueue(task_id);
  }

  /// Gives a task its tags, with `dynamic` when it is the runner's own:
  /// a definition the config does not have.
  fn set_tags(&mut self, task_id: TaskId, mut tags: Vec<String>) {
    let Some(task) = self.tasks.get_mut(&task_id) else {
      return;
    };
    tags.retain(|tag| tag != DYNAMIC_TAG);
    if task.def().is_some() && task.origin.is_none() {
      tags.push(DYNAMIC_TAG.to_string());
    }
    let old = std::mem::replace(&mut task.tags, tags.clone());
    self.state_changed |= old != tags;
    self.unindex_tags(task_id, &old);
    self.index_tags(task_id, &tags);
  }

  /// Puts a task under its tags in the tag index.
  fn index_tags(&mut self, task_id: TaskId, tags: &[String]) {
    for tag in tags {
      self.tags.entry(tag.clone()).or_default().insert(task_id);
    }
  }

  /// Takes a task out from under its tags in the tag index.
  fn unindex_tags(&mut self, task_id: TaskId, tags: &[String]) {
    for tag in tags {
      if let Some(set) = self.tags.get_mut(tag) {
        set.remove(&task_id);
        if set.is_empty() {
          self.tags.remove(tag);
        }
      }
    }
  }

  /// Moves the tasks and folders at or under a path, and tells each
  /// one's subscribers: `Moved` to those who see it before and after,
  /// `Removed` and `Added` to those who see it on one side only. A dep
  /// on one that moves follows it.
  fn move_tasks(&mut self, req: &MoveTask) -> Result<usize, MoveError> {
    let moved = self
      .ns
      .move_node(&req.space, &req.from, &req.to, &req.place)?;
    self.state_changed |= !moved.is_empty();
    for m in &moved {
      if let Some(task) = self.tasks.get_mut(&m.id) {
        task.path = Some(m.to.clone());
      } else if let Some(folder) = self.folders.get_mut(&m.id) {
        folder.path = m.to.clone();
      }
    }
    if req.from != req.to {
      let key = |path: &TaskPath| {
        TaskKey::new(req.space.clone(), path.clone()).to_string()
      };
      self.rename_deps(
        &moved.iter().map(|m| (key(&m.from), key(&m.to))).collect(),
      );
      self.relink();
    }
    for m in &moved {
      let mut before = HashSet::new();
      self.ns.collect(
        &TaskKey::new(req.space.clone(), m.from.clone()),
        &mut before,
      );
      let mut now = HashSet::new();
      self
        .ns
        .collect(&TaskKey::new(req.space.clone(), m.to.clone()), &mut now);
      let after = self
        .ns
        .before(&TaskKey::new(req.space.clone(), m.to.clone()));
      let Some(added) = self.added_at(m.id, &req.space, &m.to) else {
        continue;
      };
      let gone: HashSet<TaskId> = before.difference(&now).copied().collect();
      let new: HashSet<TaskId> = now.difference(&before).copied().collect();
      let kept: HashSet<TaskId> = now.intersection(&before).copied().collect();
      self.deliver(m.id, TaskNotify::Removed, gone);
      self.deliver(m.id, added, new);
      self.deliver(
        m.id,
        TaskNotify::Moved {
          path: Some(m.to.clone()),
          after,
        },
        kept,
      );
    }
    Ok(moved.len())
  }

  /// Sets the deps that name a moved task to where it is now.
  fn rename_deps(&mut self, moved: &HashMap<String, String>) {
    let mut renamed = Vec::new();
    for (id, task) in &mut self.tasks {
      let next = task.next.as_mut().and_then(|next| next.def.as_mut());
      for def in task.def.iter_mut().chain(next) {
        let deps = def.flat().deps();
        if !deps.iter().any(|dep| moved.contains_key(dep)) {
          continue;
        }
        let now = deps.iter().map(|dep| moved.get(dep).unwrap_or(dep).clone());
        let mut here = def.here().clone();
        here.deps = Field::Set(Deps::new(now.collect()));
        // Moved back: the base says it.
        here.settle("deps", def.base());
        if let Ok(now) = Def::new(def.base().clone(), here) {
          *def = now;
          renamed.push(*id);
        }
      }
    }
    for id in renamed {
      self.notify_changed(id);
    }
  }

  fn alloc_id(&self) -> TaskId {
    TaskId(
      self
        .next_task_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    )
  }

  /// Registers a copy of a task made from a definition: the copy has its
  /// definition and deps, or those asked for, and is the runner's own.
  fn duplicate(
    &mut self,
    task_id: TaskId,
    req: &DuplicateRequest,
  ) -> Result<(), RegisterError> {
    let task = &self.tasks[&task_id];
    let (Some(make_copy), Some(def)) = (task.make_copy.clone(), task.def())
    else {
      return Err(RegisterError::NoDefinition);
    };
    let deps = def.flat();
    let here = match &req.here {
      Some(here) => here.clone(),
      None => def.labeled(req.label.clone()),
    };
    let mut def = Def::new(def.base().clone(), here)
      .map_err(|err| RegisterError::Invalid(format!("{err:#}")))?;
    let chooses_log = req
      .here
      .as_ref()
      .and_then(|here| here.log.value())
      .is_some_and(|log| log.file.value().is_some());
    if !chooses_log {
      def = Def::new(def.base().clone(), def.for_copy())
        .map_err(|err| RegisterError::Invalid(format!("{err:#}")))?;
    }
    self.check_new_deps(None, deps.deps(), def.flat().deps())?;
    let new_id = self.alloc_id();
    let key = match (&req.path, &task.path) {
      (Some(path), _) => Some(TaskKey::new(task.space.clone(), path.clone())),
      (None, Some(path)) => TaskPath::new(format!("{}_{}", path, new_id.0))
        .ok()
        .map(|path| TaskKey::new(task.space.clone(), path)),
      (None, None) => TaskPath::new(new_id.0.to_string())
        .ok()
        .map(TaskKey::default_space),
    };
    let mut copy = make_copy(new_id, key, def).map_err(|err| {
      log::warn!("Can't copy task {}: {err:#}", task_id.0);
      RegisterError::NoDefinition
    })?;
    copy.def.place = task.path.clone().map_or(Place::Last, Place::After);
    copy.def.pinned = req.start;
    self.register_task_with_id(new_id, copy.def, copy.factory, None)
  }

  fn describe(&self, task_id: TaskId) -> Option<TaskDescription> {
    let task = self.tasks.get(&task_id)?;
    Some(TaskDescription {
      info: self.info(task_id)?,
      def: task.def().cloned(),
      origin: task.origin.clone(),
    })
  }

  fn info(&self, id: TaskId) -> Option<TaskInfo> {
    let task = self.tasks.get(&id)?;
    Some(TaskInfo {
      id,
      space: task.space.clone(),
      path: task.path.clone(),
      label: task.label.clone(),
      kind: task.kind,
      state: task.state,
      reason: task.reason(),
      wanted: task.wanted,
      live: task.live,
      runs: task.runs,
      last: task.last,
      vt: task.vt.clone(),
    })
  }

  // ---- Reads ----

  /// The folders in a space, in list order.
  fn folders(&self, space: &TaskSpaceId) -> Vec<FolderInfo> {
    let mut folders: Vec<(Vec<usize>, FolderInfo)> = self
      .folders
      .iter()
      .filter(|(_, folder)| folder.space == *space)
      .map(|(id, folder)| {
        let key = TaskKey::new(space.clone(), folder.path.clone());
        let position =
          self.ns.position(space, &folder.path).unwrap_or_default();
        let info = FolderInfo {
          id: *id,
          space: folder.space.clone(),
          path: folder.path.clone(),
          after: self.ns.before(&key),
          settings: folder.settings.clone(),
        };
        (position, info)
      })
      .collect();
    folders.sort_by(|(a, _), (b, _)| a.cmp(b));
    folders.into_iter().map(|(_, info)| info).collect()
  }

  fn list_tasks(&self, selector: &TaskSelector) -> Vec<TaskInfo> {
    let mut tasks: Vec<TaskInfo> = self
      .matching_ids(selector)
      .into_iter()
      .filter_map(|id| self.info(id))
      .collect();
    tasks.sort_by_cached_key(|task| self.list_key(task.id));
    tasks
  }

  /// Sorts tasks into list order: the tasks with a path as their space
  /// lists them, space after space, then the others by id.
  fn list_key(&self, id: TaskId) -> ListKey<'_> {
    let place = self.tasks.get(&id).and_then(|task| {
      let path = task.path.as_ref()?;
      Some((&task.space, self.ns.position(&task.space, path)?))
    });
    (place.is_none(), place, id)
  }

  fn tasks_with_tag(&self, space: &SpaceSelector, tag: &str) -> Vec<TaskId> {
    let Some(set) = self.tags.get(tag) else {
      return Vec::new();
    };
    set
      .iter()
      .filter(|id| match space {
        SpaceSelector::One(space) => {
          self.tasks.get(id).is_some_and(|t| t.space == *space)
        }
        SpaceSelector::Any => true,
      })
      .copied()
      .collect()
  }

  fn matching_ids(&self, selector: &TaskSelector) -> Vec<TaskId> {
    match selector {
      TaskSelector::Id(id) => match self.tasks.contains_key(id) {
        true => vec![*id],
        false => Vec::new(),
      },
      TaskSelector::Glob(space, pattern) => self.ns.glob(space, pattern),
      TaskSelector::Tag(space, tag) => self.tasks_with_tag(space, tag),
    }
  }

  /// `up`'s set: the selector's matches and every task with a saved pin,
  /// each once, that the sender may change. The saved pins take one pass
  /// over the tasks: `up` is a user's command, not a per-event path.
  fn up_set(&self, sender: TaskId, selector: &TaskSelector) -> Vec<TaskId> {
    let mut ids = self.mutable_matching_ids(sender, selector);
    let matched: HashSet<TaskId> = ids.iter().copied().collect();
    let mut saved: Vec<TaskId> = self
      .tasks
      .iter()
      .filter(|(id, task)| {
        task.saved_pin && !matched.contains(id) && self.can_mutate(sender, **id)
      })
      .map(|(id, _)| *id)
      .collect();
    saved.sort_unstable();
    ids.extend(saved);
    ids
  }

  fn mutable_matching_ids(
    &self,
    sender: TaskId,
    selector: &TaskSelector,
  ) -> Vec<TaskId> {
    self
      .matching_ids(selector)
      .into_iter()
      .filter(|id| self.can_mutate(sender, *id))
      .collect()
  }

  fn explain(&self, task_id: TaskId) -> Option<TaskExplain> {
    let task = self.tasks.get(&task_id)?;
    let name = |id: TaskId| self.name(id);
    let pinned = self
      .redges
      .get(&task_id)
      .is_some_and(|s| s.contains(&INIT_TASK_ID));
    let mut required_by: Vec<TaskId> = self
      .redges
      .get(&task_id)
      .into_iter()
      .flatten()
      .copied()
      .filter(|from| *from != INIT_TASK_ID)
      .collect();
    required_by.sort_by_cached_key(|id| self.list_key(*id));
    let mut deps: Vec<TaskId> = self
      .edges
      .get(&task_id)
      .into_iter()
      .flatten()
      .copied()
      .collect();
    deps.sort_by_cached_key(|id| self.list_key(*id));
    let required_by = required_by.into_iter().map(name).collect();
    let deps = deps
      .into_iter()
      .map(|dep| {
        let task = self.tasks.get(&dep);
        DepExplain {
          name: name(dep),
          state: task.map_or(TaskState::Idle, |t| t.state),
          reason: task.and_then(|t| t.reason()),
          wanted: task.is_some_and(|t| t.wanted),
          live: task.is_some_and(|t| t.live),
          satisfied: task.is_some_and(|t| t.is_satisfied()),
        }
      })
      .collect();
    Some(TaskExplain {
      id: task_id,
      name: name(task_id),
      state: task.state,
      reason: task.reason(),
      wanted: task.wanted,
      live: task.live,
      supported: task.supported,
      vetoed: task.vetoed,
      pinned,
      saved_pin: task.saved_pin,
      required_by,
      deps,
      attempts: task.attempts,
    })
  }

  /// Effects are queued, never applied mid-step: a reconcile pass in
  /// progress can never be invalidated from underneath.
  fn queue_effects(&mut self, task_id: TaskId, fx: &mut Effects) {
    for effect in fx.drain() {
      self.pending_effects.push_back((task_id, effect));
    }
  }

  // ---- Upgrade freeze ----

  fn begin_freeze(
    &mut self,
    reply: tokio::sync::oneshot::Sender<Result<KernelSnapshot, String>>,
  ) {
    if self.frozen.is_some() {
      let _ = reply.send(Err("a freeze is already in progress".to_string()));
      return;
    }
    // Quit is deferred while frozen, so this holds for the whole freeze.
    if self.quitting {
      let _ = reply.send(Err("the runner is shutting down".to_string()));
      return;
    }
    self.freeze(FreezeReply::Rpc(reply));
  }

  /// Freezes so the graph can be saved before the quit stops anything.
  /// Returns the freeze number to time out on.
  fn begin_quit_freeze(&mut self) -> u64 {
    self.freeze(FreezeReply::Quit);
    self.freezes
  }

  fn freeze(&mut self, reply: FreezeReply) {
    self.freezes += 1;
    let number = self.freezes;
    let ids: Vec<TaskId> = self.tasks.keys().copied().collect();
    let mut dead = None;
    for id in &ids {
      let mut fx = Effects::new();
      if let Some(task) = self.tasks.get_mut(id) {
        task.task.handle_cmd(TaskCmd::Freeze(number), &mut fx);
      }
      for effect in fx.drain() {
        // Tasks answer through the queue. A report here comes from a task
        // whose handler is gone: nothing will ever answer for it.
        match &effect {
          TaskEffect::Stopped(_) => dead = dead.or(Some(*id)),
          TaskEffect::Started | TaskEffect::Ready => (),
        }
        self.pending_effects.push_back((*id, effect));
      }
    }
    let reply = match (dead, reply) {
      (Some(id), FreezeReply::Rpc(reply)) => {
        let task = &self.tasks[&id];
        let name = task_name(id, &task.space, task.path.as_ref());
        let _ = reply.send(Err(format!(
          "task {name} can't be carried across: its handler has stopped"
        )));
        None
      }
      // A dead handler never answers; the quit goes on without saving.
      (Some(id), FreezeReply::Quit) => {
        log::warn!("Not saving the tasks: task {:?} has stopped", id);
        None
      }
      (None, reply) => Some(reply),
    };
    self.frozen = Some(Frozen {
      number,
      reply,
      waiting: ids.into_iter().collect(),
      snapshots: HashMap::new(),
      deferred: Vec::new(),
    });
  }

  fn on_task_frozen(
    &mut self,
    task_id: TaskId,
    number: u64,
    snapshot: snap::ProcessTask,
  ) {
    let Some(frozen) = self.frozen.as_mut() else {
      log::debug!("Ignoring TaskFrozen from {:?} outside a freeze", task_id);
      return;
    };
    if frozen.number != number || !frozen.waiting.remove(&task_id) {
      return;
    }
    frozen.snapshots.insert(task_id, snapshot);
  }

  /// Answers a complete freeze. A quit's freeze hands its snapshot back
  /// for saving instead.
  fn finish_freeze_if_complete(&mut self) -> Option<KernelSnapshot> {
    let frozen = self.frozen.as_mut()?;
    if !frozen.waiting.is_empty() {
      return None;
    }
    let reply = frozen.reply.take()?;
    let processes = std::mem::take(&mut frozen.snapshots);
    let snapshot = self.snapshot(processes);
    match reply {
      FreezeReply::Rpc(reply) => {
        let _ = reply.send(Ok(snapshot));
        None
      }
      FreezeReply::Quit => Some(snapshot),
    }
  }

  /// The longest the stops of a quit can take: each active task gets its
  /// grace, then the hard kill's wait, and a task stops only after its
  /// active dependents, so the bound is the heaviest chain of deps.
  fn stop_within(&self) -> Duration {
    let mut chains = HashMap::new();
    self
      .tasks
      .keys()
      .map(|&id| self.chain(id, &mut chains))
      .max()
      .unwrap_or_default()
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
    let own = match self.tasks.get(&id) {
      Some(task) if task.state.is_active() => task.stop_timeout + KILL_WAIT,
      Some(_) | None => Duration::ZERO,
    };
    let deps = match self.edges.get(&id) {
      Some(deps) => deps
        .iter()
        .map(|&dep| self.chain(dep, chains))
        .max()
        .unwrap_or_default(),
      None => Duration::ZERO,
    };
    chains.insert(id, own + deps);
    own + deps
  }

  /// Whether the current freeze belongs to a quit.
  fn freezing_for_quit(&self) -> bool {
    match &self.frozen {
      Some(frozen) => match frozen.reply {
        Some(FreezeReply::Quit) => true,
        Some(FreezeReply::Rpc(_)) | None => false,
      },
      None => false,
    }
  }

  fn thaw(&mut self) -> Vec<KernelMessage> {
    let Some(frozen) = self.frozen.take() else {
      return Vec::new();
    };
    let ids: Vec<TaskId> = self.tasks.keys().copied().collect();
    for id in ids {
      self.send_cmd(id, TaskCmd::Thaw);
    }
    frozen.deferred
  }

  /// Everything in the graph, in the current snapshot schema. The
  /// processes are the tasks' own `TaskFrozen` answers.
  fn snapshot(
    &self,
    mut processes: HashMap<TaskId, snap::ProcessTask>,
  ) -> KernelSnapshot {
    let mut tasks: Vec<snap::Task> = Vec::with_capacity(processes.len());
    for (id, task) in &self.tasks {
      let (Some(process), Some(def)) = (processes.remove(id), task.def())
      else {
        continue;
      };
      let state = match task.state {
        TaskState::Idle => snap::TaskState::Idle {},
        TaskState::Starting => snap::TaskState::Starting {},
        TaskState::Running => snap::TaskState::Running {},
        TaskState::Ready => snap::TaskState::Ready {},
        TaskState::Stopping => snap::TaskState::Stopping {},
        TaskState::Backoff(info) => snap::TaskState::Backoff(info.into()),
        TaskState::Done(info) => snap::TaskState::Done(info.into()),
        TaskState::Exited(info) => snap::TaskState::Exited(info.into()),
      };
      tasks.push(snap::Task {
        id: id.0,
        space: task.space.as_str().to_string(),
        path: task.path.as_ref().map(|path| path.as_str().to_string()),
        pinned: self
          .redges
          .get(id)
          .is_some_and(|set| set.contains(&INIT_TASK_ID)),
        state,
        vetoed: task.vetoed,
        killed: task.killed,
        start_failed: task.start_failed,
        stop_timed_out: task.stop_timed_out,
        saved_pin: task.saved_pin,
        attempts: task.attempts,
        last_start_secs_ago: task
          .last_start
          .map(|start| self.now.saturating_duration_since(start).as_secs()),
        runs: task.runs,
        last: task.last.map(Into::into),
        timer_ms: task.deadline.map(|deadline| {
          deadline.saturating_duration_since(self.now).as_millis() as u64
        }),
        base: def.base().entry(),
        changes: def.here().changes(),
        // The run under way when it started from an older definition.
        run_spec: task
          .next
          .as_ref()
          .and(task.def.as_ref())
          .map(|def| def.flat().entry()),
        origin: task.origin.clone(),
        process,
      });
    }
    // In list order: a resume lists the tasks as it finds them here.
    tasks.sort_by_cached_key(|task| self.list_key(TaskId(task.id)));
    let mut folders: Vec<(Vec<usize>, snap::Folder)> = self
      .folders
      .iter()
      .map(|(id, folder)| {
        let key = TaskKey::new(folder.space.clone(), folder.path.clone());
        let position = self
          .ns
          .position(&folder.space, &folder.path)
          .unwrap_or_default();
        let saved = snap::Folder {
          id: id.0,
          space: folder.space.as_str().to_string(),
          path: folder.path.as_str().to_string(),
          after: self.ns.before(&key).map(|id| id.0),
          collapsed: folder.settings.collapsed,
          origin: folder.settings.origin.clone(),
        };
        (position, saved)
      })
      .collect();
    folders.sort_by(|(a, x), (b, y)| (&x.space, a).cmp(&(&y.space, b)));
    KernelSnapshot {
      next_task_id: self
        .next_task_id
        .load(std::sync::atomic::Ordering::Relaxed),
      tasks,
      folders: folders.into_iter().map(|(_, folder)| folder).collect(),
    }
  }

  fn notify_task(&mut self, from: TaskId, notify: TaskNotify) {
    let Some(task) = self.tasks.get(&from) else {
      return;
    };
    let (space, path) = (task.space.clone(), task.path.clone());
    self.notify_subscribers(from, space, path, notify);
  }

  fn notify_subscribers(
    &mut self,
    from: TaskId,
    from_space: TaskSpaceId,
    from_path: Option<TaskPath>,
    notify: TaskNotify,
  ) {
    let mut targets = HashSet::new();
    if let Some(path) = &from_path {
      self.ns.collect(
        &TaskKey::new(from_space.clone(), path.clone()),
        &mut targets,
      );
    }
    self.deliver(from, notify, targets);
  }

  /// What is listed right before a task or folder.
  fn listed_before(&self, id: TaskId) -> Option<TaskId> {
    let (space, path) = match self.tasks.get(&id) {
      Some(task) => (task.space.clone(), task.path.clone()?),
      None => {
        let folder = self.folders.get(&id)?;
        (folder.space.clone(), folder.path.clone())
      }
    };
    self.ns.before(&TaskKey::new(space, path))
  }

  fn deliver(
    &mut self,
    from: TaskId,
    notify: TaskNotify,
    targets: HashSet<TaskId>,
  ) {
    if targets.is_empty() {
      return;
    }
    let (now, after) = match notify {
      TaskNotify::Removed
      | TaskNotify::Bell
      | TaskNotify::Notify { .. }
      | TaskNotify::Progress(_)
      | TaskNotify::RunStarted(_)
      | TaskNotify::RunReady(_)
      | TaskNotify::RunEnded(_) => (None, None),
      TaskNotify::FolderAdded { .. } => (None, self.listed_before(from)),
      _ => (self.describe(from).map(Box::new), self.listed_before(from)),
    };
    for listener_id in targets {
      if let Some(sender) = self.listeners.get(&listener_id) {
        let heard = Heard::Notify {
          from,
          notify: notify.clone(),
          now: now.clone(),
          after,
        };
        if sender.send(heard).is_err() {
          self.drop_listener(listener_id);
        }
      }
    }
  }
}

/// A wait's verdict, once it is in: `ready` and `down` fail as soon as a
/// task fails, and are met once every task is; `exit` waits for every
/// task, then fails if any of them did.
fn wait_verdict(cond: WaitCond, standings: &[Standing]) -> Option<WaitVerdict> {
  let any = |mark| standings.iter().any(|standing| standing.mark == mark);
  let (failed, pending) = (any(WaitMark::Failed), any(WaitMark::Pending));
  match cond {
    WaitCond::Ready | WaitCond::Down if failed => Some(WaitVerdict::Failed),
    _ if pending => None,
    _ if failed => Some(WaitVerdict::Failed),
    _ => Some(WaitVerdict::Met),
  }
}

pub struct Kernel {
  graph: Graph,
  sender: UnboundedSender<KernelMessage>,
  receiver: UnboundedReceiver<KernelMessage>,
  /// What a thaw handed back, handled before anything newer.
  replay: VecDeque<KernelMessage>,
  /// Set by a runner: a quit first freezes and saves the graph.
  save: Option<SaveFn>,
  /// True from the first quit on, before any task stops: a runner takes
  /// no new clients from then (`quitting`).
  quit_begun: tokio::sync::watch::Sender<bool>,
}

/// How long a quit waits for every task to freeze before giving up on
/// saving.
pub const SAVE_TIMEOUT: Duration = Duration::from_secs(10);

/// One timer per task, kept matching the graph's `deadline`s; each is
/// tagged with the epoch it was set at (ORCHESTRATION.md "State timers").
struct StateTimers {
  queue: DelayQueue<(TaskId, u64)>,
  keys: HashMap<TaskId, (u64, delay_queue::Key)>,
}

impl StateTimers {
  fn new() -> Self {
    Self {
      queue: DelayQueue::new(),
      keys: HashMap::new(),
    }
  }

  /// For each task whose timer changed: none without a deadline, else
  /// one at the task's epoch. A timer already at that epoch is the same
  /// one, since a deadline is set at most once per epoch.
  fn update(&mut self, graph: &mut Graph) {
    for task_id in graph.take_timer_changes() {
      let timer = graph.timer(task_id);
      if let (Some((armed, _)), Some((epoch, _))) =
        (self.keys.get(&task_id), timer)
        && *armed == epoch
      {
        continue;
      }
      if let Some((_, key)) = self.keys.remove(&task_id) {
        self.queue.remove(&key);
      }
      if let Some((epoch, delay)) = timer {
        let key = self.queue.insert((task_id, epoch), delay);
        self.keys.insert(task_id, (epoch, key));
      }
    }
  }

  fn poll_expired(
    &mut self,
    cx: &mut Context<'_>,
  ) -> Poll<Option<(TaskId, u64)>> {
    let Poll::Ready(expired) = self.queue.poll_expired(cx) else {
      return Poll::Pending;
    };
    Poll::Ready(expired.map(|expired| {
      let (task_id, epoch) = expired.into_inner();
      self.keys.remove(&task_id);
      (task_id, epoch)
    }))
  }
}

impl Kernel {
  pub fn new() -> Self {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let graph = Graph::new(sender.clone());
    Self {
      graph,
      sender,
      receiver,
      replay: VecDeque::new(),
      save: None,
      quit_begun: tokio::sync::watch::Sender::new(false),
    }
  }

  /// Becomes true when a quit begins, saving first or not.
  pub fn quitting(&self) -> tokio::sync::watch::Receiver<bool> {
    self.quit_begun.subscribe()
  }

  pub fn context(&self) -> TaskContext {
    self.graph.context()
  }

  /// Every quit then saves the graph first, so the next start brings the
  /// tasks back.
  pub fn save_on_quit(&mut self, save: SaveFn) {
    self.save = Some(save);
  }

  #[cfg(test)]
  pub fn register_task(
    &mut self,
    def: TaskDef,
    factory: impl FnOnce(TaskContext) -> Box<dyn Task> + 'static,
  ) -> TaskId {
    let task_id = self.graph.alloc_id();
    let _ =
      self
        .graph
        .register_task_with_id(task_id, def, Box::new(factory), None);
    task_id
  }

  /// Installs a task before the kernel starts processing untrusted messages.
  #[cfg(test)]
  pub fn register_task_registration(
    &mut self,
    registration: super::kernel_message::TaskRegistration,
  ) -> Result<(), RegisterError> {
    self.graph.register_task_with_id(
      registration.task_id,
      registration.def,
      registration.factory,
      None,
    )
  }

  /// Rebuilds the graph from an upgrade snapshot before `run`. Each task
  /// comes with the registration its kind built from the snapshot, and
  /// its saved lifecycle state; a task without one (added from the config
  /// since the snapshot) starts idle. They are listed in the order given.
  #[cfg_attr(windows, allow(dead_code))]
  pub fn restore(
    &mut self,
    next_task_id: usize,
    tasks: Vec<(Option<&snap::Task>, Registration)>,
  ) -> anyhow::Result<()> {
    self
      .graph
      .next_task_id
      .store(next_task_id, std::sync::atomic::Ordering::Relaxed);
    self.graph.now = Instant::now();
    let ids: Vec<TaskId> = tasks
      .iter()
      .map(|(_, registration)| match registration {
        Registration::Task(registration) => registration.task_id,
        Registration::Folder(def) => def.id,
      })
      .collect();
    let results = self.graph.register_tasks(tasks);
    for (id, result) in ids.into_iter().zip(results) {
      result
        .map_err(|err| anyhow::anyhow!("restoring task {}: {err}", id.0))?;
    }
    Ok(())
  }

  pub async fn run(mut self) {
    // Made here, in the runtime whose clock it follows.
    let mut timers = StateTimers::new();
    let seq = self.graph.logs.seq();
    self.after_dispatch(&mut timers, seq);
    loop {
      // Deferred messages take one turn each, as if they had arrived
      // right after the thaw.
      let msg = match self.replay.pop_front() {
        Some(msg) => msg,
        None => tokio::select! {
          msg = self.receiver.recv() => match msg {
            Some(msg) => msg,
            None => {
              log::debug!("Kernel receiver returned None.");
              break;
            }
          },
          Some((task_id, epoch)) =
            std::future::poll_fn(|cx| timers.poll_expired(cx)) =>
          {
            KernelMessage {
              from: INIT_TASK_ID,
              command: KernelCommand::StateTimeout(task_id, epoch),
            }
          }
        },
      };
      self.graph.now = Instant::now();
      let seq = self.graph.logs.seq();
      if self.dispatch(msg) {
        break;
      }
      self.after_dispatch(&mut timers, seq);
      if self.graph.quitting && self.graph.no_active_tasks() {
        break;
      }
    }
    log::debug!("After kernel loop.");
  }

  /// Settles and sets timers; skipped while frozen so nothing drives.
  fn after_dispatch(&mut self, timers: &mut StateTimers, seq: u64) {
    if self.graph.frozen.is_some() {
      return;
    }
    self.graph.settle();
    self.graph.notify_untold();
    let changed = std::mem::take(&mut self.graph.state_changed);
    if changed {
      self.graph.check_set_watches(seq);
    }
    self.graph.check_waits(changed);
    timers.update(&mut self.graph);
  }

  /// Returns true when the loop should exit at once (a second quit).
  fn dispatch(&mut self, msg: KernelMessage) -> bool {
    let for_quit = self.graph.freezing_for_quit();
    let Some(frozen) = self.graph.frozen.as_mut() else {
      return self.dispatch_now(msg);
    };
    match msg.command {
      // Facts about what a task did before it froze, and reads.
      KernelCommand::TaskStarted
      | KernelCommand::TaskReady
      | KernelCommand::TaskStopped(_)
      | KernelCommand::TaskBell
      | KernelCommand::TaskNotify { .. }
      | KernelCommand::TaskProgress(_)
      | KernelCommand::Query(..)
      | KernelCommand::Freeze(_)
      | KernelCommand::TaskFrozen(..)
      | KernelCommand::FreezeTimeout(_)
      | KernelCommand::Thaw => (),
      // The quit under way covers this one; replaying it after the save
      // would read as a second quit and skip the graceful stop. The save
      // ends within its timeout, and while frozen the chain only shrinks.
      KernelCommand::Quit if for_quit => return false,
      KernelCommand::QuitWithin { save: true, reply } if for_quit => {
        let _ = reply.send(SAVE_TIMEOUT + self.graph.stop_within());
        return false;
      }
      // Drops the save under way.
      KernelCommand::QuitWithoutSave
      | KernelCommand::QuitWithin { save: false, .. }
        if for_quit => {}
      // Intent and delivery wait for the thaw (or die with this image).
      KernelCommand::Quit
      | KernelCommand::QuitWithoutSave
      | KernelCommand::QuitWithin { .. }
      | KernelCommand::RegisterTask(..)
      | KernelCommand::RegisterTasks(..)
      | KernelCommand::Act(..)
      | KernelCommand::Unpin(..)
      | KernelCommand::Remove(..)
      | KernelCommand::DropFolder(..)
      | KernelCommand::SetFolder(..)
      | KernelCommand::SetLabel(..)
      | KernelCommand::Duplicate(..)
      | KernelCommand::Update(..)
      | KernelCommand::Rebase(..)
      | KernelCommand::Move(..)
      | KernelCommand::TaskMsg(..)
      | KernelCommand::Listen(..)
      | KernelCommand::WatchSet(..)
      | KernelCommand::Wait(..)
      | KernelCommand::StateTimeout(..) => {
        frozen.deferred.push(msg);
        return false;
      }
    }
    self.dispatch_now(msg)
  }

  /// Begins a quit, saving first when asked and a save is set up, and
  /// answers `reply` with the longest the runner can take to exit, read
  /// from the graph the quit begins on (ORCHESTRATION.md "Quit bound").
  /// Returns true when the loop should exit at once (a second quit).
  fn quit(
    &mut self,
    save: bool,
    reply: Option<tokio::sync::oneshot::Sender<Duration>>,
  ) -> bool {
    self.quit_begun.send_replace(true);
    if save && self.save.is_some() && !self.graph.quitting {
      if let Some(reply) = reply {
        let _ = reply.send(SAVE_TIMEOUT + self.graph.stop_within());
      }
      let number = self.graph.begin_quit_freeze();
      let sender = self.sender.clone();
      tokio::spawn(async move {
        tokio::time::sleep(SAVE_TIMEOUT).await;
        let _ = sender.send(KernelMessage {
          from: INIT_TASK_ID,
          command: KernelCommand::FreezeTimeout(number),
        });
      });
      return false;
    }
    // Drops a save a quit has begun.
    if self.graph.freezing_for_quit() {
      self.replay.extend(self.graph.thaw());
    }
    let at_once = self.graph.begin_quit();
    if let Some(reply) = reply {
      let within = if at_once {
        Duration::ZERO
      } else {
        self.graph.stop_within()
      };
      let _ = reply.send(within);
    }
    at_once
  }

  fn dispatch_now(&mut self, msg: KernelMessage) -> bool {
    if let KernelCommand::Quit
    | KernelCommand::QuitWithoutSave
    | KernelCommand::QuitWithin { .. } = &msg.command
    {
      // What stopped a runner is otherwise nowhere to be found.
      let by = match msg.from {
        INIT_TASK_ID => "a client or hook".to_string(),
        from => self.graph.name(from),
      };
      log::info!("Quit asked by {by}");
    }
    match msg.command {
      KernelCommand::Quit => {
        if self.quit(true, None) {
          return true;
        }
      }
      KernelCommand::QuitWithoutSave => {
        if self.quit(false, None) {
          return true;
        }
      }
      KernelCommand::QuitWithin { save, reply } => {
        if self.quit(save, Some(reply)) {
          return true;
        }
      }

      KernelCommand::RegisterTask(registration, ack) => {
        let registered =
          if self.graph.can_register(msg.from, &registration.def.space) {
            self.graph.register_task_with_id(
              registration.task_id,
              registration.def,
              registration.factory,
              None,
            )
          } else {
            Err(RegisterError::ReservedSpace(registration.def.space))
          };
        let _ = ack.send(registered);
      }
      KernelCommand::RegisterTasks(registrations, ack) => {
        let mut refused = Vec::with_capacity(registrations.len());
        let mut allowed = Vec::with_capacity(registrations.len());
        for registration in registrations {
          let space = match &registration {
            Registration::Task(registration) => &registration.def.space,
            Registration::Folder(def) => &def.space,
          };
          if self.graph.can_register(msg.from, space) {
            refused.push(None);
            allowed.push((None, registration));
          } else {
            refused.push(Some(RegisterError::ReservedSpace(space.clone())));
          }
        }
        let mut registered = self.graph.register_tasks(allowed).into_iter();
        let results = refused
          .into_iter()
          .map(|refused| match refused {
            Some(err) => Err(err),
            None => registered.next().expect("one result for each task"),
          })
          .collect();
        let _ = ack.send(results);
      }
      KernelCommand::Act(verb, selector, ack) => {
        let ids = self.graph.act(verb, msg.from, &selector);
        if let Some(ack) = ack {
          let _ = ack.send(ids.len());
        }
      }
      KernelCommand::Unpin(selector, ack) => {
        let ids = self.graph.mutable_matching_ids(msg.from, &selector);
        for id in &ids {
          self.graph.set_pin(*id, false);
        }
        if let Some(ack) = ack {
          let _ = ack.send(ids.len());
        }
      }
      KernelCommand::Remove(selector, ack) => {
        let (tasks, folders) = self.graph.removal(msg.from, &selector);
        for id in &tasks {
          self.graph.remove_task(*id);
        }
        for id in &folders {
          self.graph.remove_folder(*id);
        }
        if let Some(ack) = ack {
          let _ = ack.send(tasks.len() + folders.len());
        }
      }
      KernelCommand::DropFolder(id, ack) => {
        let dropped = self.graph.can_mutate_folder(msg.from, id)
          && self.graph.remove_folder(id);
        if let Some(ack) = ack {
          let _ = ack.send(usize::from(dropped));
        }
      }
      KernelCommand::SetFolder(id, settings, ack) => {
        let set = self.graph.can_mutate_folder(msg.from, id)
          && self.graph.set_folder(id, settings);
        if let Some(ack) = ack {
          let _ = ack.send(usize::from(set));
        }
      }
      KernelCommand::SetLabel(selector, label, ack) => {
        let ids = self.graph.mutable_matching_ids(msg.from, &selector);
        for id in &ids {
          self.graph.set_task_label(*id, label.clone());
        }
        if let Some(ack) = ack {
          let _ = ack.send(ids.len());
        }
      }
      KernelCommand::Duplicate(selector, req, reply) => {
        let ids = self.graph.mutable_matching_ids(msg.from, &selector);
        let result = if req.here.is_some() && ids.len() != 1 {
          // Moved or gone: not the task the copy was made from.
          Err(RegisterError::Changed)
        } else {
          ids
            .iter()
            .try_for_each(|id| self.graph.duplicate(*id, &req))
            .map(|()| ids.len())
        };
        let _ = reply.send(result);
      }
      KernelCommand::Update(selector, update, reply) => {
        let ids = self.graph.mutable_matching_ids(msg.from, &selector);
        // Checked and resolved for every match before any changes, so a
        // refusal changes nothing.
        let resolved: Result<Vec<_>, _> =
          if update.was.is_some() && ids.is_empty() {
            // Moved or gone: not the task it was made from either.
            Err(RegisterError::Changed)
          } else {
            let updated =
              |id: &TaskId| Ok((*id, self.graph.updated(*id, &update)?));
            ids.iter().map(updated).collect()
          };
        let result = resolved.map(|resolved| {
          let count = resolved.len();
          for (id, def) in resolved {
            self.graph.set_def(id, def, None);
          }
          self.graph.relink();
          for id in ids.into_iter().filter(|_| update.restart_running) {
            if self.graph.tasks[&id].state.is_active() {
              self.graph.cmd_restart(id);
            }
          }
          count
        });
        let _ = reply.send(result);
      }
      KernelCommand::Rebase(tasks, reply) => {
        let rebase = |task| self.graph.rebase(msg.from, task);
        let results = tasks.into_iter().map(rebase).collect();
        self.graph.relink();
        let _ = reply.send(results);
      }
      KernelCommand::Move(req, reply) => {
        let result = if self.graph.can_register(msg.from, &req.space) {
          self.graph.move_tasks(&req)
        } else {
          Err(MoveError::NotFound(req.from.clone()))
        };
        let _ = reply.send(result);
      }

      KernelCommand::TaskMsg(task_id, m) => {
        self.graph.send_cmd(task_id, TaskCmd::Msg(m));
      }

      KernelCommand::Query(query) => self.handle_query(query),

      KernelCommand::TaskStarted => self.graph.on_task_started(msg.from),
      KernelCommand::TaskReady => self.graph.on_task_ready(msg.from),
      KernelCommand::TaskStopped(info) => {
        self.graph.on_task_stopped(msg.from, info)
      }
      KernelCommand::TaskBell => {
        self.graph.notify_task(msg.from, TaskNotify::Bell);
      }
      KernelCommand::TaskNotify {
        title,
        body,
        urgency,
      } => {
        self.graph.notify_task(
          msg.from,
          TaskNotify::Notify {
            title,
            body,
            urgency,
          },
        );
      }
      KernelCommand::TaskProgress(progress) => {
        self
          .graph
          .notify_task(msg.from, TaskNotify::Progress(progress));
      }

      KernelCommand::StateTimeout(task_id, epoch) => {
        self.graph.on_state_timeout(task_id, epoch)
      }

      KernelCommand::Listen(id, path, mode, sender) => {
        self.graph.listen(id, path, mode, sender);
      }
      KernelCommand::WatchSet(selectors, sender) => {
        self.graph.watch_set(selectors, sender);
      }
      KernelCommand::Wait(request) => self.graph.begin_wait(msg.from, *request),

      KernelCommand::Freeze(reply) => self.graph.begin_freeze(reply),
      KernelCommand::TaskFrozen(number, snapshot) => {
        self.graph.on_task_frozen(msg.from, number, snapshot)
      }
      KernelCommand::FreezeTimeout(number) => {
        let timed_out = self.graph.freezing_for_quit()
          && self
            .graph
            .frozen
            .as_ref()
            .is_some_and(|f| f.number == number);
        if timed_out {
          log::warn!("Not saving the tasks: a task did not freeze in time");
          self.replay.extend(self.graph.thaw());
          return self.graph.begin_quit();
        }
      }
      KernelCommand::Thaw => self.replay.extend(self.graph.thaw()),
    }
    if let Some(snapshot) = self.graph.finish_freeze_if_complete() {
      if let Some(save) = self.save.as_mut()
        && let Err(err) = save(snapshot)
      {
        log::warn!("Not saving the tasks: {err}");
      }
      self.replay.extend(self.graph.thaw());
      return self.graph.begin_quit();
    }
    false
  }

  fn handle_query(&self, query: KernelQuery) {
    match query {
      KernelQuery::ListTasks(selector, reply) => {
        let _ = reply.send(self.graph.list_tasks(&selector));
      }
      KernelQuery::Explain(selector, reply) => {
        let explains = self
          .graph
          .matching_ids(&selector)
          .into_iter()
          .filter_map(|id| self.graph.explain(id))
          .collect();
        let _ = reply.send(explains);
      }
      KernelQuery::Folders(space, reply) => {
        let _ = reply.send(self.graph.folders(&space));
      }
      KernelQuery::Describe(selector, reply) => {
        let mut ids = self.graph.matching_ids(&selector);
        ids.sort_by_cached_key(|id| self.graph.list_key(*id));
        let described = ids
          .into_iter()
          .filter_map(|id| self.graph.describe(id))
          .collect();
        let _ = reply.send(described);
      }
    }
  }
}

#[cfg(test)]
#[path = "kernel_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "kernel_prop.rs"]
mod kernel_prop;
