//! The tasks and folders, whole: every change goes through here to the
//! parts that keep them, and what the orchestrator decides goes out to
//! the tasks.
//!
//! - [`Orchestrator`]: what runs, and when.
//! - [`Tree`]: where each is listed and what it is called.
//! - [`Definitions`]: what the tasks are made from.
//! - [`Listeners`]: who is told of what happens.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use tokio::sync::mpsc::UnboundedSender;
use tokio_util::task::TaskTracker;

use super::definitions::{Definition, Definitions, invalid};
use super::deps::{Cycle, Put};
use super::kernel_message::{
  DepExplain, DuplicateRequest, FolderDef, FolderSettings, Heard,
  KernelMessage, MoveError, MoveTask, Now, Place, Rebase, RegisterError,
  Registration, Reload, Reloaded, ScreenHandle, SetTask, TaskContext,
  TaskDescription, TaskExplain, TaskInfo, TaskRegistration, TaskSelector,
  TaskUpdate, Verb,
};
use super::listeners::Listeners;
use super::logs::LogStore;
use super::orchestrator::{Orchestrator, Output};
use super::phase::{Node, RunPolicy};
use super::saved;
use super::sub_trie::ListenerId;
use super::task::{
  Effects, ExitInfo, Run, Task, TaskCmd, TaskDef, TaskId, TaskNotify,
  TaskReport, TaskState,
};
use super::task_key::TaskKey;
use super::task_path::TaskPath;
use super::tree::Tree;
use crate::config::task::DYNAMIC_TAG;
use crate::spec::{Def, Source};
use crate::target::Target;
use crate::upgrade::snapshot as snap;

/// The deps `now` has that `was` does not.
fn new_deps<'a>(was: &Def, now: &'a Def) -> impl Iterator<Item = &'a String> {
  let was = was.flat().deps();
  now.flat().deps().iter().filter(|dep| !was.contains(dep))
}

fn dep_key(dep: &str) -> Result<TaskKey, RegisterError> {
  let key = dep.parse::<Target>().and_then(|target| target.key());
  key.map_err(|err| RegisterError::BadDep(format!("dep '{dep}': {err}")))
}

/// What a task made from `def` waits for.
fn dep_keys(def: &Def) -> Vec<TaskKey> {
  let deps = def.flat().deps().iter();
  deps.filter_map(|dep| dep_key(dep).ok()).collect()
}

/// A task as its registration says.
fn put_of(id: TaskId, def: &TaskDef) -> Put {
  let path = def.path.clone();
  Put {
    id,
    key: path.map(|path| TaskKey::new(def.space.clone(), path)),
    deps: (def.next.as_ref().or(def.def.as_ref())).map_or(vec![], dep_keys),
  }
}

type Factory = Box<dyn FnOnce(TaskContext) -> Box<dyn Task>>;

/// The task itself, and its screen.
struct Handler {
  task: Box<dyn Task>,
  vt: Option<ScreenHandle>,
}

/// A command the kernel sent to a task, logged for the property harness.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SentCmd {
  Start,
  Stop,
  Kill,
}

pub struct Graph {
  sender: UnboundedSender<KernelMessage>,
  next_task_id: Arc<AtomicUsize>,
  logs: Arc<LogStore>,
  /// Everything running that is a part of a task (`TaskContext::spawn`).
  spawned: TaskTracker,

  handlers: HashMap<TaskId, Handler>,
  pub(super) orch: Orchestrator,
  tree: Tree,
  definitions: Definitions,
  listeners: Listeners,
  /// Whether a task was added, removed, moved, renamed, retagged, or
  /// redefined since the last `tell_settled`.
  changed: bool,

  /// Every command sent to a task, for the property harness to check
  /// that commands are never silently swallowed.
  #[cfg(test)]
  pub sent: Vec<(TaskId, SentCmd)>,
}

impl Graph {
  pub fn new(sender: UnboundedSender<KernelMessage>) -> Self {
    Self {
      sender,
      next_task_id: Arc::new(AtomicUsize::new(1)),
      logs: Arc::default(),
      spawned: TaskTracker::new(),
      handlers: HashMap::new(),
      orch: Orchestrator::new(),
      tree: Tree::default(),
      definitions: Definitions::default(),
      listeners: Listeners::default(),
      changed: false,
      #[cfg(test)]
      sent: Vec::new(),
    }
  }

  /// What the task with this id sends to the kernel with.
  pub fn context(&self, id: TaskId) -> TaskContext {
    TaskContext::new(
      self.next_task_id.clone(),
      self.logs.clone(),
      self.spawned.clone(),
      id,
      self.sender.clone(),
    )
  }

  // ---- Reads ----

  pub fn spawned(&self) -> &TaskTracker {
    &self.spawned
  }

  pub fn logs(&self) -> &LogStore {
    &self.logs
  }

  pub fn tree(&self) -> &Tree {
    &self.tree
  }

  pub fn node(&self, id: TaskId) -> Option<&Node> {
    self.orch.node(id)
  }

  pub fn definitions(&self) -> impl Iterator<Item = (TaskId, &Definition)> {
    self.definitions.iter()
  }

  pub fn definition(&self, id: TaskId) -> Option<&Definition> {
    self.definitions.get(id)
  }

  pub fn pinned(&self, id: TaskId) -> bool {
    self.orch.pinned(id)
  }

  /// What a task requires, in list order.
  pub fn deps(&self, id: TaskId) -> Vec<TaskId> {
    let mut deps: Vec<TaskId> = self.orch.deps(id).collect();
    self.tree.sort(&mut deps);
    deps
  }

  pub fn quitting(&self) -> bool {
    self.orch.quitting()
  }

  pub fn now(&self) -> Instant {
    self.orch.now
  }

  pub fn next_task_id(&self) -> usize {
    self.next_task_id.load(Ordering::Relaxed)
  }

  pub fn info(&self, id: TaskId) -> Option<TaskInfo> {
    let node = self.orch.node(id)?;
    let task = self.tree.task(id)?;
    Some(TaskInfo {
      id,
      space: task.space.clone(),
      path: task.path.clone(),
      label: task.label.clone(),
      kind: node.policy.kind,
      state: node.state(),
      reason: node.phase.reason(),
      wanted: node.wanted,
      live: node.live,
      runs: node.runs,
      last: node.last,
      vt: self.handlers.get(&id)?.vt.clone(),
    })
  }

  pub fn describe(&self, id: TaskId) -> Option<TaskDescription> {
    let definition = self.definitions.get(id);
    Some(TaskDescription {
      info: self.info(id)?,
      def: definition.map(|definition| definition.now().clone()),
      origin: definition.and_then(|definition| definition.origin.clone()),
    })
  }

  pub fn explain(&self, id: TaskId) -> Option<TaskExplain> {
    let node = self.orch.node(id)?;
    let mut required_by: Vec<TaskId> = self.orch.dependents(id).collect();
    self.tree.sort(&mut required_by);
    let dep = |id: TaskId| {
      let node = self.orch.node(id)?;
      Some(DepExplain {
        name: self.tree.name(id),
        state: node.state(),
        reason: node.phase.reason(),
        wanted: node.wanted,
        live: node.live,
        satisfied: node.is_satisfied(),
      })
    };
    Some(TaskExplain {
      id,
      name: self.tree.name(id),
      state: node.state(),
      reason: node.phase.reason(),
      wanted: node.wanted,
      live: node.live,
      supported: node.supported,
      vetoed: node.vetoed,
      pinned: self.orch.pinned(id),
      saved_pin: node.saved_pin,
      required_by: required_by
        .into_iter()
        .map(|id| self.tree.name(id))
        .collect(),
      deps: self.deps(id).into_iter().filter_map(dep).collect(),
      attempts: node.attempts,
    })
  }

  /// The tasks a selector matches, in list order.
  pub fn listed(&self, selector: &TaskSelector) -> Vec<TaskId> {
    let mut ids = self.tree.matching(selector);
    self.tree.sort(&mut ids);
    ids
  }

  /// The tasks `selectors` match, each once, in list order.
  pub fn set_of(&self, selectors: &[TaskSelector]) -> Vec<SetTask> {
    let matching = selectors.iter().flat_map(|s| self.tree.matching(s));
    let ids: HashSet<TaskId> = matching.collect();
    let mut ids: Vec<TaskId> = ids.into_iter().collect();
    self.tree.sort(&mut ids);
    let task = |id: TaskId| {
      let state = self.orch.node(id)?.state();
      Some(SetTask {
        id,
        name: self.tree.name(id),
        active: state.is_active() || matches!(state, TaskState::Backoff(_)),
      })
    };
    ids.into_iter().filter_map(task).collect()
  }

  // ---- Registration ----

  pub fn alloc_id(&self) -> TaskId {
    TaskId(self.next_task_id.fetch_add(1, Ordering::Relaxed))
  }

  /// Registers a task, refused when it can't go where it says or would
  /// have a task wait for itself. Nothing is made of a refused one.
  pub fn register(
    &mut self,
    id: TaskId,
    def: TaskDef,
    factory: Factory,
    saved: Option<&snap::Task>,
  ) -> Result<(), RegisterError> {
    let put = put_of(id, &def);
    if let Some(key) = &put.key {
      self.tree.check_free(key)?;
    }
    let checked = self.orch.check_deps(&[], vec![put])?;
    self.insert_task(id, def, factory, saved)?;
    self.orch.put(checked);
    Ok(())
  }

  /// `register`, leaving it to the caller to `put` it. `saved` is the
  /// lifecycle a restored task comes back in: in place before its edges
  /// are counted and its `Added` goes out, so nothing has to be corrected
  /// afterwards.
  fn insert_task(
    &mut self,
    id: TaskId,
    def: TaskDef,
    factory: Factory,
    saved: Option<&snap::Task>,
  ) -> Result<(), RegisterError> {
    if self.tree.contains(id) {
      return Err(RegisterError::IdTaken);
    }
    // A taken path refuses the whole registration, before the factory
    // runs, so a refused task spawns nothing.
    self
      .tree
      .insert(id, def.space, def.path, &def.place, def.label)?;
    self.logs.add_task(id);
    let task = factory(self.context(id));
    self.handlers.insert(id, Handler { task, vt: def.vt });

    let policy = RunPolicy {
      kind: def.kind,
      ready: def.ready,
      stop_timeout: def.stop_timeout,
    };
    let mut node = Node::new(policy, def.restart);
    node.saved_pin = def.saved_pin;
    if let Some(saved) = saved {
      saved::restore(&mut node, saved, self.orch.now);
    }
    self.orch.insert(id, node);
    if let Some(run) = def.def {
      let (next, origin) = (def.next, def.origin);
      self
        .definitions
        .insert(id, run, next, origin, def.make_copy);
    }
    self.set_tags(id, def.tags);
    self.changed = true;
    if def.pinned {
      self.orch.pin(id);
    }
    self.notify(id, TaskNotify::Added);
    Ok(())
  }

  /// Registers a task the sender asks for: what it waits for must be
  /// there, as for an update.
  pub fn add(
    &mut self,
    sender: TaskId,
    task: TaskRegistration,
  ) -> Result<(), RegisterError> {
    let TaskRegistration {
      task_id,
      def,
      factory,
    } = task;
    if !self.tree.can_register(sender, &def.space) {
      return Err(RegisterError::ReservedSpace(def.space));
    }
    if let Some(def) = &def.def {
      self.check_deps_there(def.flat().deps())?;
    }
    self.register(task_id, def, factory, None)
  }

  /// Registers the tasks and folders the sender may, each if none is
  /// given, as a runner has them when it starts; one result for each.
  pub fn register_all(
    &mut self,
    sender: Option<TaskId>,
    batch: Vec<(Option<&snap::Task>, Registration)>,
  ) -> Vec<Result<(), RegisterError>> {
    let (results, tasks) = self.insert_all(sender, batch);
    self.put_cut(tasks.into_iter().map(|id| self.put_of(id)).collect());
    results
  }

  /// `register_all`, leaving it to the caller to `put` the tasks it
  /// returns. The folders go first, yet all are listed in the order given:
  /// a place is held for every path before the first is registered, and
  /// dropped again if what is at it is refused.
  fn insert_all(
    &mut self,
    sender: Option<TaskId>,
    batch: Vec<(Option<&snap::Task>, Registration)>,
  ) -> (Vec<Result<(), RegisterError>>, Vec<TaskId>) {
    let mut results = Vec::with_capacity(batch.len());
    let mut held = Vec::new();
    for (i, (_, registration)) in batch.iter().enumerate() {
      let (space, path, place) = registration.listed();
      if sender.is_none_or(|sender| self.tree.can_register(sender, space)) {
        results.push(Ok(()));
      } else {
        results.push(Err(RegisterError::ReservedSpace(space.clone())));
        continue;
      }
      if let Some(path) = path {
        let key = TaskKey::new(space.clone(), path.clone());
        self.tree.hold(&key, place);
        held.push((i, key));
      }
    }

    // The folders first: a task under one finds it there, and is listed
    // in it as it shows.
    let mut tasks = Vec::new();
    for (i, (saved, registration)) in batch.into_iter().enumerate() {
      match registration {
        _ if results[i].is_err() => (),
        Registration::Folder(def) => results[i] = self.insert_folder(def),
        Registration::Task(task) => tasks.push((i, saved, task)),
      }
    }
    let mut inserted = Vec::new();
    for (i, saved, task) in tasks {
      let id = task.task_id;
      results[i] = self.insert_task(id, task.def, task.factory, saved);
      if results[i].is_ok() {
        inserted.push(id);
      }
    }
    for (i, key) in held {
      if results[i].is_err() {
        self.tree.prune(&key);
      }
    }
    (results, inserted)
  }

  fn insert_folder(&mut self, def: FolderDef) -> Result<(), RegisterError> {
    let id = def.id;
    self.tree.insert_folder(def)?;
    self.notify(id, TaskNotify::Added);
    Ok(())
  }

  /// Rebuilds the graph from a snapshot, each task with the lifecycle it
  /// was saved in.
  pub fn restore(
    &mut self,
    next_task_id: usize,
    batch: Vec<(Option<&snap::Task>, Registration)>,
  ) -> Vec<Result<(), RegisterError>> {
    self.next_task_id.store(next_task_id, Ordering::Relaxed);
    self.orch.now = Instant::now();
    self.register_all(None, batch)
  }

  // ---- Removal ----

  /// Takes away what the selector matches that the sender may change (see
  /// `Tree::removal`); returns how many tasks and folders.
  pub fn remove(&mut self, sender: TaskId, selector: &TaskSelector) -> usize {
    let (tasks, folders) = self.tree.removal(sender, selector);
    for id in &tasks {
      self.remove_task(*id);
    }
    for id in &folders {
      self.remove_folder(*id);
    }
    tasks.len() + folders.len()
  }

  fn remove_task(&mut self, id: TaskId) {
    let Some(node) = self.orch.remove(id) else {
      return;
    };
    if let Some(mut handler) = self.handlers.remove(&id)
      && node.is_active()
    {
      handler.task.handle_cmd(TaskCmd::Kill, &mut Effects::new());
    }
    self.changed = true;
    self.logs.remove_task(id);
    self.definitions.remove(id);
    if let Some(key) = self.tree.remove(id) {
      self.deliver(id, TaskNotify::Removed, self.listeners.at(&key));
    }
  }

  /// Takes a folder away, leaving what is under it.
  fn remove_folder(&mut self, id: TaskId) -> bool {
    let Some(key) = self.tree.remove_folder(id) else {
      return false;
    };
    self.deliver(id, TaskNotify::Removed, self.listeners.at(&key));
    true
  }

  // ---- Edits ----

  /// Gives a folder what its entry says now.
  pub fn set_folder(&mut self, id: TaskId, settings: FolderSettings) -> bool {
    let set = self.tree.set_folder(id, settings);
    if set {
      self.notify(id, TaskNotify::Changed);
    }
    set
  }

  pub fn set_label(&mut self, id: TaskId, label: Option<String>) {
    if self.tree.set_label(id, label.clone()) {
      self.definitions.set_label(id, &label);
      self.changed = true;
      self.notify(id, TaskNotify::Changed);
    }
  }

  /// Gives a task its tags, with `dynamic` when it is the runner's own:
  /// a definition the config does not have.
  fn set_tags(&mut self, id: TaskId, mut tags: Vec<String>) {
    tags.retain(|tag| tag != DYNAMIC_TAG);
    let definition = self.definitions.get(id);
    if definition.is_some_and(|definition| definition.origin.is_none()) {
      tags.push(DYNAMIC_TAG.to_string());
    }
    self.changed |= self.tree.set_tags(id, tags);
  }

  /// Changes each task in place. Checked and resolved for every one
  /// before any changes, so a refusal changes nothing.
  pub fn update(
    &mut self,
    ids: &[TaskId],
    update: &TaskUpdate,
  ) -> Result<(), RegisterError> {
    if update.was.is_some() && ids.is_empty() {
      // Moved or gone: not the task it was made from.
      return Err(RegisterError::Changed);
    }
    let resolved: Vec<(TaskId, Def)> = ids
      .iter()
      .map(|id| Ok((*id, self.updated(*id, update)?)))
      .collect::<Result<_, RegisterError>>()?;
    let put = |(id, def): &(TaskId, Def)| Put {
      id: *id,
      key: self.tree.key(*id),
      deps: dep_keys(def),
    };
    let puts = resolved.iter().map(put).collect();
    let checked = self.orch.check_deps(&[], puts)?;
    for (id, def) in resolved {
      self.set_def(id, def, None);
    }
    self.orch.put(checked);
    if update.restart_running {
      let active = |id: &TaskId| self.node(*id).is_some_and(Node::is_active);
      let active: Vec<TaskId> = ids.iter().copied().filter(active).collect();
      self.orch.act(Verb::Restart, &active);
    }
    Ok(())
  }

  fn updated(
    &self,
    id: TaskId,
    update: &TaskUpdate,
  ) -> Result<Def, RegisterError> {
    let definition = self.definitions.get(id);
    let definition = definition.ok_or(RegisterError::NoDefinition)?;
    let def = definition.updated(update)?;
    self.check_deps_there(new_deps(definition.now(), &def))?;
    Ok(def)
  }

  /// Carries out a reload, whole: refused, with no change, when a task
  /// would wait for itself after it.
  pub fn reload(
    &mut self,
    sender: TaskId,
    reload: Reload,
  ) -> Result<Reloaded, Cycle> {
    let rebased = |to: Rebase| {
      if self.tree.task(to.id).is_none() || !self.tree.can_mutate(sender, to.id)
      {
        return Err(RegisterError::Changed);
      }
      let definition = self.definitions.get(to.id);
      let definition = definition.ok_or(RegisterError::NoDefinition)?;
      let def = definition.now().rebase(to.base).map_err(invalid)?;
      Ok((to.id, def, to.origin))
    };
    let rebased: Vec<_> = reload.rebased.into_iter().map(rebased).collect();
    let added = reload.added.iter().filter_map(|added| match added {
      Registration::Task(task) => Some(put_of(task.task_id, &task.def)),
      Registration::Folder(_) => None,
    });
    let redefined = rebased.iter().flatten().map(|(id, def, _)| Put {
      id: *id,
      key: self.tree.key(*id),
      deps: dep_keys(def),
    });
    let puts = added.chain(redefined).collect();
    self.orch.check_deps(&reload.removed, puts)?;

    let removed = reload.removed.into_iter().map(|id| {
      let removed = self.tree.can_mutate(sender, id);
      if removed && self.tree.task(id).is_some() {
        self.remove_task(id);
      } else if removed {
        self.remove_folder(id);
      }
      removed
    });
    let removed = removed.collect();
    let added = reload.added.into_iter().map(|added| (None, added));
    let (added, mut put) = self.insert_all(Some(sender), added.collect());
    let redefine = |rebased: Result<(TaskId, Def, Source), RegisterError>| {
      let (id, def, origin) = rebased?;
      self.set_def(id, def, Some(origin));
      put.push(id);
      Ok(())
    };
    let rebased = rebased.into_iter().map(redefine).collect();
    // As it came out: what was refused by itself is not as it was checked.
    self.put_cut(put.into_iter().map(|id| self.put_of(id)).collect());
    Ok(Reloaded {
      removed,
      added,
      rebased,
    })
  }

  /// Redefines a task, leaving it to the caller to `put` it; with
  /// `origin`, it comes from there from now on.
  fn set_def(&mut self, id: TaskId, def: Def, origin: Option<Source>) {
    let spec = def.spec().clone();
    // A run, under way or ended, goes on as it started: the new
    // definition is the next one's.
    let state = self.orch.node(id).map(Node::state);
    let idle = state == Some(TaskState::Idle);
    if idle {
      self.orch.set_policy(id, RunPolicy::of(&def));
    }
    self.definitions.set(id, def, origin, idle);
    // What happens around its runs follows at once.
    self.orch.set_restart(id, spec.autorestart);
    self.tree.set_label(id, spec.label.clone());
    self.set_tags(id, spec.all_tags());
    self.changed = true;
    self.notify(id, TaskNotify::Changed);
  }

  /// Registers a copy of a task made from a definition: the copy has its
  /// definition and deps, or those asked for, and is the runner's own.
  pub fn duplicate(
    &mut self,
    id: TaskId,
    req: &DuplicateRequest,
  ) -> Result<(), RegisterError> {
    let no_definition = || RegisterError::NoDefinition;
    let definition = self.definitions.get(id).ok_or_else(no_definition)?;
    let make_copy = definition.make_copy.clone().ok_or_else(no_definition)?;
    let def = definition.copied(req)?;
    self.check_deps_there(new_deps(definition.now(), &def))?;

    let new_id = self.alloc_id();
    let task = self.tree.task(id).ok_or_else(no_definition)?;
    let place = task.path.clone().map_or(Place::Last, Place::After);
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
      log::warn!("Can't copy task {}: {err:#}", id.0);
      RegisterError::NoDefinition
    })?;
    copy.def.place = place;
    copy.def.pinned = req.start;
    self.register(new_id, copy.def, copy.factory, None)
  }

  /// Moves the tasks and folders at or under a path, and tells each
  /// one's listeners: `Moved` to those who hear of it before and after,
  /// `Removed` and `Added` to those who do on one side only. A dep on one
  /// that moves follows it. Refused, with no change, when a task would wait
  /// for itself after it.
  pub fn move_tasks(&mut self, req: &MoveTask) -> Result<usize, MoveError> {
    let key = |path: &TaskPath| TaskKey::new(req.space.clone(), path.clone());
    let mut redefined = Vec::new();
    if req.from != req.to {
      let moving = self.tree.moving(req)?;
      let names = |path: &TaskPath| key(path).to_string();
      let names = moving.iter().map(|m| (names(&m.from), names(&m.to)));
      let renamed = self.definitions.renamed(&names.collect());

      let mut puts: HashMap<TaskId, Put> = HashMap::new();
      for (id, renamed) in &renamed {
        let deps = dep_keys(renamed.now());
        puts.insert(
          *id,
          Put {
            deps,
            ..self.put_of(*id)
          },
        );
      }
      for m in moving.iter().filter(|m| self.tree.task(m.id).is_some()) {
        let put = puts.entry(m.id).or_insert_with(|| self.put_of(m.id));
        put.key = Some(key(&m.to));
      }
      let puts = puts.into_values().collect();
      let checked = self.orch.check_deps(&[], puts);
      self.orch.put(checked.map_err(MoveError::DepCycle)?);
      for (id, renamed) in renamed {
        self.definitions.set_renamed(id, renamed);
        redefined.push(id);
      }
    }
    let moved = self.tree.move_nodes(req)?;
    self.changed |= !moved.is_empty();
    for m in &moved {
      let before = self.listeners.at(&key(&m.from));
      let now = self.listeners.at(&key(&m.to));
      self.deliver(m.id, TaskNotify::Removed, &before - &now);
      self.deliver(m.id, TaskNotify::Added, &now - &before);
      self.deliver(m.id, TaskNotify::Moved, &now & &before);
    }
    // Only now: a listener places a task it is told of by what is before
    // it, which has to be where the listener has it too.
    for id in redefined {
      self.notify(id, TaskNotify::Changed);
    }
    Ok(moved.len())
  }

  // ---- Deps ----

  /// A task as its place and its definition say.
  fn put_of(&self, id: TaskId) -> Put {
    let definition = self.definitions.get(id);
    Put {
      id,
      key: self.tree.key(id),
      deps: definition.map_or(Vec::new(), |of| dep_keys(of.now())),
    }
  }

  /// Links tasks that are there already. A dep that would close a cycle is
  /// taken from the task: what a runner has saved is taken in as far as it
  /// makes sense.
  fn put_cut(&mut self, puts: Vec<Put>) {
    for (id, dep) in self.orch.put_cut(puts) {
      log::warn!(
        "{} no longer waits for {dep}, which waits for it",
        self.tree.name(id)
      );
      let is_it = |name: &str| dep_key(name).is_ok_and(|key| key == dep);
      self.definitions.drop_dep(id, is_it);
      self.changed = true;
      self.notify(id, TaskNotify::Changed);
    }
  }

  /// The edges are those the definitions say, between the tasks there are.
  #[cfg(test)]
  pub fn check_deps(&self) {
    self.orch.check_edges();
    for (id, _) in self.orch.nodes() {
      let deps = self.put_of(id).deps.into_iter();
      let said: HashSet<TaskId> =
        deps.filter_map(|dep| self.tree.at(&dep)).collect();
      assert_eq!(self.orch.deps(id).collect::<HashSet<_>>(), said, "{id:?}");
    }
  }

  /// Refuses a dep there is no task for.
  fn check_deps_there<'a>(
    &self,
    deps: impl IntoIterator<Item = &'a String>,
  ) -> Result<(), RegisterError> {
    let keys = deps.into_iter().map(|dep| dep_key(dep));
    let keys: Vec<TaskKey> = keys.collect::<Result<_, _>>()?;
    match keys.into_iter().find(|key| self.tree.at(key).is_none()) {
      Some(key) => Err(RegisterError::MissingDep(key)),
      None => Ok(()),
    }
  }

  // ---- Running ----

  /// Carries out `verb` on the selector's matches (for `up`, its set) that
  /// the sender may change, and returns the tasks it acted on.
  pub fn act(
    &mut self,
    verb: Verb,
    sender: TaskId,
    selector: &TaskSelector,
  ) -> Vec<TaskId> {
    let mut ids = self.tree.mutable_matching(sender, selector);
    if verb == Verb::Up {
      // Every task with a saved pin too. Finding them takes one pass over
      // the tasks: `up` is a user's command, not a per-event path.
      let matched: HashSet<TaskId> = ids.iter().copied().collect();
      let saved = self.orch.nodes().filter(|(id, node)| {
        node.saved_pin
          && !matched.contains(id)
          && self.tree.can_mutate(sender, *id)
      });
      let mut saved: Vec<TaskId> = saved.map(|(id, _)| id).collect();
      saved.sort_unstable();
      ids.extend(saved);
    }
    self.orch.act(verb, &ids);
    ids
  }

  /// Completes the current step: carries out what was decided, and lets
  /// the orchestrator go on from what the tasks answer, until there is
  /// nothing left to do.
  pub fn settle(&mut self) {
    let budget = self.handlers.len() * 16 + 64;
    let mut steps = 0;
    self.carry_out();
    while self.orch.step() {
      self.carry_out();
      steps += 1;
      if steps > budget {
        // What is queued stays: the work continues on the next message
        // instead of leaving the caches silently stale.
        log::warn!("Settle did not finish after {} steps", steps);
        return;
      }
    }
    #[cfg(debug_assertions)]
    self.orch.check_caches();
  }

  /// Applies what the tasks reported, and drives nothing: all there is to
  /// do while frozen.
  pub fn take_reports(&mut self) {
    while self.orch.take_report() {
      self.carry_out();
    }
  }

  /// Carries out what the orchestrator decided, in order.
  fn carry_out(&mut self) {
    while let Some(output) = self.orch.pop_output() {
      match output {
        Output::Start(id, run) => {
          let spec = self.definitions.start(id).map(|(def, redefined)| {
            if redefined {
              self.orch.set_policy(id, RunPolicy::of(def));
            }
            def.spec().clone()
          });
          let task = self.tree.task(id);
          let start = Run {
            number: run,
            spec,
            path: task.and_then(|task| task.path.clone()),
          };
          self.notify(id, TaskNotify::RunStarted(run));
          self.send(id, TaskCmd::Start(Box::new(start)));
        }
        Output::Stop(id) => self.send(id, TaskCmd::Stop),
        Output::Kill(id) => self.send(id, TaskCmd::Kill),
        Output::RunReady(id, run) => {
          self.notify(id, TaskNotify::RunReady(run));
        }
        Output::RunEnded(id, end) => {
          self.notify(id, TaskNotify::RunEnded(end));
        }
      }
    }
  }

  /// Gives a task a command; what it reports meanwhile is queued.
  pub fn send(&mut self, id: TaskId, cmd: TaskCmd) {
    #[cfg(test)]
    match &cmd {
      TaskCmd::Start(_) => self.sent.push((id, SentCmd::Start)),
      TaskCmd::Stop => self.sent.push((id, SentCmd::Stop)),
      TaskCmd::Kill => self.sent.push((id, SentCmd::Kill)),
      TaskCmd::Msg(_) | TaskCmd::Freeze(_) | TaskCmd::Thaw => (),
    }
    let mut fx = Effects::new();
    if let Some(handler) = self.handlers.get_mut(&id) {
      handler.task.handle_cmd(cmd, &mut fx);
    }
    for report in fx.drain() {
      self.orch.queue(id, report);
    }
  }

  /// What a task reports of the run with this number. The kernel may have
  /// given up on that run and started another since.
  pub fn report(&mut self, id: TaskId, run: u64, report: TaskReport) {
    match self.orch.node(id) {
      Some(node) if node.runs == run => self.orch.queue(id, report),
      Some(_) | None => log::debug!("Ignoring {report:?} of run {run}"),
    }
  }

  /// A task's handler is gone, and with it what it ran.
  pub fn handler_gone(&mut self, id: TaskId) {
    let end = TaskReport::Stopped(ExitInfo::error());
    self.orch.queue(id, end);
  }

  /// Tells every task to freeze; returns those that will answer. One whose
  /// handler is gone says that it has stopped instead.
  pub fn freeze(&mut self, number: u64) -> HashSet<TaskId> {
    let mut waiting = HashSet::new();
    for (id, handler) in &mut self.handlers {
      let mut fx = Effects::new();
      handler.task.handle_cmd(TaskCmd::Freeze(number), &mut fx);
      let mut reports = fx.drain().peekable();
      if reports.peek().is_none() {
        waiting.insert(*id);
      }
      for report in reports {
        self.orch.queue(*id, report);
      }
    }
    waiting
  }

  pub fn thaw(&mut self) {
    let ids: Vec<TaskId> = self.handlers.keys().copied().collect();
    for id in ids {
      self.send(id, TaskCmd::Thaw);
    }
  }

  // ---- Telling ----

  #[cfg(test)]
  pub fn listener_count(&self) -> usize {
    self.listeners.len()
  }

  /// Adds a listener: it is told what is there, in list order, then that
  /// it has been, then of each change.
  pub fn listen(&mut self, key: TaskKey, sender: UnboundedSender<Heard>) {
    let there = self.tree.at_or_under(&key);
    let id = self.listeners.add(key, sender);
    for from in there {
      self.deliver(from, TaskNotify::Added, HashSet::from([id]));
    }
    self.listeners.send(id, Heard::Caught);
  }

  /// Tells of each task whose phase, `wanted`, or `live` changed, as the
  /// graph settled. Returns whether anything did since the last call, that
  /// or another change, that a watch or a wait turns on.
  pub fn tell_settled(&mut self) -> bool {
    let untold = self.orch.take_untold();
    let changed = std::mem::take(&mut self.changed) || !untold.is_empty();
    for id in untold {
      self.notify(id, TaskNotify::StateChanged);
    }
    changed
  }

  /// Tells those who hear of the task or folder.
  pub fn notify(&mut self, from: TaskId, notify: TaskNotify) {
    if let Some(key) = self.tree.key(from) {
      self.deliver(from, notify, self.listeners.at(&key));
    }
  }

  fn deliver(
    &mut self,
    from: TaskId,
    notify: TaskNotify,
    listeners: HashSet<ListenerId>,
  ) {
    if listeners.is_empty() {
      return;
    }
    let (now, after) = match notify {
      TaskNotify::Added
      | TaskNotify::Moved
      | TaskNotify::Changed
      | TaskNotify::StateChanged => {
        let task = self.describe(from).map(|task| Now::Task(Box::new(task)));
        let now = task.or_else(|| {
          self
            .tree
            .folder(from)
            .map(|folder| Now::Folder(Box::new(folder)))
        });
        (now, self.tree.before(from))
      }
      TaskNotify::Removed
      | TaskNotify::Bell
      | TaskNotify::Notify { .. }
      | TaskNotify::Progress(_)
      | TaskNotify::RunStarted(_)
      | TaskNotify::RunReady(_)
      | TaskNotify::RunEnded(_) => (None, None),
    };
    for listener in listeners {
      let heard = Heard::Notify {
        from,
        notify: notify.clone(),
        now: now.clone(),
        after,
      };
      self.listeners.send(listener, heard);
    }
  }
}
