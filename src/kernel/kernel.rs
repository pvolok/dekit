//! The runner's message loop: takes one message at a time, lets the graph
//! settle, then tells the watches and waits and sets the timers. Also what
//! goes around the graph as a whole: freezing it, saving it, quitting.

use std::{
  collections::{HashMap, HashSet, VecDeque},
  task::{Context, Poll},
  time::{Duration, Instant},
};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio_util::time::{DelayQueue, delay_queue};

use super::graph::Graph;
use super::kernel_message::{
  Ack, KernelCommand, KernelMessage, KernelQuery, KernelSnapshot, MoveError,
  RegisterError, Registration, SpaceSelector, TaskContext, WaitCond, WaitOn,
  WaitRequest,
};
use super::saved;
use super::set_watches::SetWatches;
use super::task::{INIT_TASK_ID, TaskCmd, TaskId, TaskNotify};
#[cfg(test)]
use super::task::{Task, TaskDef};
use super::waits::Waits;
use crate::upgrade::snapshot as snap;

/// Writes the graph somewhere the next start finds it.
pub type SaveFn = Box<dyn FnMut(KernelSnapshot) -> Result<(), String> + Send>;

/// Every task told to freeze: which of them still owe their snapshot,
/// what the others answered, and every message deferred meanwhile.
struct Frozen {
  /// Tasks echo it, so an answer to an earlier, timed-out freeze is not
  /// taken for this one.
  number: u64,
  purpose: FreezePurpose,
  waiting: HashSet<TaskId>,
  snapshots: HashMap<TaskId, snap::ProcessTask>,
  deferred: VecDeque<KernelMessage>,
}

enum FreezePurpose {
  /// The snapshot goes to an upgrade, and the freeze lasts until it is
  /// thawed. The reply is taken once answered.
  Upgrade(Option<oneshot::Sender<Result<KernelSnapshot, String>>>),
  /// The snapshot goes to the save callback, then the runner quits.
  Quit,
}

pub struct Kernel {
  graph: Graph,
  sets: SetWatches,
  waits: Waits,
  frozen: Option<Frozen>,
  /// Freezes begun so far; numbers them.
  freezes: u64,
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

/// How long a quit waits for the tasks to freeze: one that has not is
/// saved without its screen.
pub const SAVE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the kernel's end waits for the handlers' own: one may be stuck
/// writing its log.
const END_TIMEOUT: Duration = Duration::from_secs(2);

/// One timer per task, kept matching the phases' deadlines; each is
/// tagged with the epoch it was set at.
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
    for task_id in graph.orch.take_timer_changes() {
      let timer = graph.orch.timer(task_id);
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
      sets: SetWatches::default(),
      waits: Waits::default(),
      frozen: None,
      freezes: 0,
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
    self.graph.context(INIT_TASK_ID)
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
    let _ = self.graph.register(task_id, def, Box::new(factory), None);
    task_id
  }

  /// Installs a task before the kernel starts processing untrusted messages.
  #[cfg(test)]
  pub fn register_task_registration(
    &mut self,
    registration: super::kernel_message::TaskRegistration,
  ) -> Result<(), RegisterError> {
    self.graph.register(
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
    let ids: Vec<TaskId> = tasks
      .iter()
      .map(|(_, registration)| match registration {
        Registration::Task(registration) => registration.task_id,
        Registration::Folder(def) => def.id,
      })
      .collect();
    let results = self.graph.restore(next_task_id, tasks);
    for (id, result) in ids.into_iter().zip(results) {
      result
        .map_err(|err| anyhow::anyhow!("restoring task {}: {err}", id.0))?;
    }
    Ok(())
  }

  pub async fn run(mut self) {
    // Made here, in the runtime whose clock it follows.
    let mut timers = StateTimers::new();
    let seq = self.graph.logs().seq();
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
      self.graph.orch.now = Instant::now();
      let seq = self.graph.logs().seq();
      if self.dispatch(msg) {
        break;
      }
      self.after_dispatch(&mut timers, seq);
      if self.graph.quitting() && self.graph.orch.no_active_tasks() {
        break;
      }
    }
    log::debug!("After kernel loop.");

    // With the graph gone every handler ends: it lets go of its process,
    // and its log gets the last lines.
    let spawned = self.graph.spawned().clone();
    drop(self);
    spawned.close();
    if tokio::time::timeout(END_TIMEOUT, spawned.wait())
      .await
      .is_err()
    {
      log::warn!("Left {} parts of tasks running.", spawned.len());
    }
  }

  /// Settles, tells what changed, and sets timers; skipped while frozen
  /// so nothing drives.
  fn after_dispatch(&mut self, timers: &mut StateTimers, seq: u64) {
    if self.frozen.is_some() {
      return;
    }
    self.graph.settle();
    let changed = self.graph.tell_settled();
    if changed {
      self.sets.check(&self.graph, seq);
    }
    self.waits.check(&self.graph, changed);
    timers.update(&mut self.graph);
  }

  /// Returns true when the loop should exit at once (a second quit).
  fn dispatch(&mut self, msg: KernelMessage) -> bool {
    match self.frozen {
      Some(_) => self.dispatch_frozen(msg),
      None => self.dispatch_now(msg),
    }
  }

  fn dispatch_frozen(&mut self, msg: KernelMessage) -> bool {
    let for_quit = self.freezing_for_quit();
    match msg.command {
      // Facts about what a task did before it froze, and reads.
      KernelCommand::Report(..)
      | KernelCommand::HandlerGone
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
        let _ = reply.send(SAVE_TIMEOUT + self.graph.orch.stop_within());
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
        if let Some(frozen) = &mut self.frozen {
          frozen.deferred.push_back(msg);
        }
        return false;
      }
    }
    self.dispatch_now(msg)
  }

  fn dispatch_now(&mut self, msg: KernelMessage) -> bool {
    let KernelMessage { from, command } = msg;
    match command {
      KernelCommand::Quit => return self.quit(from, true, None),
      KernelCommand::QuitWithoutSave => return self.quit(from, false, None),
      KernelCommand::QuitWithin { save, reply } => {
        return self.quit(from, save, Some(reply));
      }

      KernelCommand::RegisterTask(registration, ack) => {
        let _ = ack.send(self.graph.add(from, registration));
      }
      KernelCommand::RegisterTasks(batch, ack) => {
        let batch = batch.into_iter().map(|one| (None, one)).collect();
        let _ = ack.send(self.graph.register_all(Some(from), batch));
      }
      KernelCommand::Act(verb, selector, ack) => {
        let ids = self.graph.act(verb, from, &selector);
        answer(ack, ids.len());
      }
      KernelCommand::Remove(selector, ack) => {
        answer(ack, self.graph.remove(from, &selector));
      }
      KernelCommand::DropFolder(id, ack) => {
        let dropped = self.graph.tree().can_mutate(from, id)
          && self.graph.remove_folder(id);
        answer(ack, usize::from(dropped));
      }
      KernelCommand::SetFolder(id, settings, ack) => {
        let set = self.graph.tree().can_mutate(from, id)
          && self.graph.set_folder(id, settings);
        answer(ack, usize::from(set));
      }
      KernelCommand::SetLabel(selector, label, ack) => {
        let ids = self.graph.tree().mutable_matching(from, &selector);
        for id in &ids {
          self.graph.set_label(*id, label.clone());
        }
        answer(ack, ids.len());
      }
      KernelCommand::Duplicate(selector, req, reply) => {
        let ids = self.graph.tree().mutable_matching(from, &selector);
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
        let ids = self.graph.tree().mutable_matching(from, &selector);
        let result = self.graph.update(&ids, &update).map(|()| ids.len());
        let _ = reply.send(result);
      }
      KernelCommand::Rebase(tasks, reply) => {
        let _ = reply.send(self.graph.rebase(from, tasks));
      }
      KernelCommand::Move(req, reply) => {
        let result = match self.graph.tree().can_register(from, &req.space) {
          true => self.graph.move_tasks(&req),
          false => Err(MoveError::NotFound(req.from.clone())),
        };
        let _ = reply.send(result);
      }

      KernelCommand::TaskMsg(id, msg) => {
        self.graph.send(id, TaskCmd::Msg(msg));
      }

      KernelCommand::Query(query) => self.handle_query(query),

      KernelCommand::Report(run, report) => {
        self.graph.report(from, run, report);
      }
      KernelCommand::HandlerGone => {
        self.graph.handler_gone(from);
        if let Some(frozen) = &mut self.frozen {
          frozen.waiting.remove(&from);
        }
      }
      KernelCommand::TaskBell => self.graph.notify(from, TaskNotify::Bell),
      KernelCommand::TaskNotify {
        title,
        body,
        urgency,
      } => {
        let notify = TaskNotify::Notify {
          title,
          body,
          urgency,
        };
        self.graph.notify(from, notify);
      }
      KernelCommand::TaskProgress(progress) => {
        self.graph.notify(from, TaskNotify::Progress(progress));
      }

      KernelCommand::StateTimeout(id, epoch) => {
        self.graph.orch.on_timeout(id, epoch);
      }

      KernelCommand::Listen(key, sender) => {
        self.graph.listen(key, sender);
      }
      KernelCommand::WatchSet(selectors, sender) => {
        self.sets.begin(&self.graph, selectors, sender);
      }
      KernelCommand::Wait(request) => self.begin_wait(from, *request),

      KernelCommand::Freeze(reply) => self.begin_upgrade(reply),
      KernelCommand::TaskFrozen(number, snapshot) => {
        self.on_task_frozen(from, number, *snapshot);
      }
      KernelCommand::FreezeTimeout(number) => {
        if let Some(frozen) = &mut self.frozen
          && frozen.number == number
        {
          for id in frozen.waiting.drain() {
            let name = self.graph.tree().name(id);
            log::warn!("Saving {name} without its screen: it did not freeze");
          }
        }
      }
      // A quit's freeze ends once it has saved: this is of an upgrade that
      // failed, or came too late to begin.
      KernelCommand::Thaw => {
        if !self.freezing_for_quit() {
          self.thaw();
        }
      }
    }
    self.finish_freeze()
  }

  /// Fixes a wait's set; a verb it carries out is part of this step.
  fn begin_wait(&mut self, from: TaskId, request: WaitRequest) {
    let WaitRequest { on, cond, events } = request;
    let mut ids = match on {
      WaitOn::Matches(selector) => {
        let ids = self.graph.tree().matching(&selector);
        let wanted =
          |id: &TaskId| self.graph.node(*id).is_some_and(|node| node.wanted);
        // `wait '**'` asks after what should run; a set of tasks nobody
        // wants stays whole, so that it fails saying so.
        if cond == WaitCond::Ready && ids.iter().any(wanted) {
          ids.into_iter().filter(wanted).collect()
        } else {
          ids
        }
      }
      WaitOn::Ids(ids) => ids,
      WaitOn::Act(verb, selector) => self.graph.act(verb, from, &selector),
    };
    self.graph.tree().sort(&mut ids);
    self.waits.begin(cond, ids, events);
  }

  // ---- Quit ----

  /// Begins a quit, saving first when asked and a save is set up, and
  /// answers `reply` with the longest the runner can take to exit, read
  /// from the graph the quit begins on. Returns true when the loop should
  /// exit at once (a second quit).
  fn quit(
    &mut self,
    from: TaskId,
    save: bool,
    reply: Option<oneshot::Sender<Duration>>,
  ) -> bool {
    // What stopped a runner is otherwise nowhere to be found.
    let by = match from {
      INIT_TASK_ID => "a client or hook".to_string(),
      from => self.graph.tree().name(from),
    };
    log::info!("Quit asked by {by}");
    self.quit_begun.send_replace(true);
    let answer = |within: Duration| {
      if let Some(reply) = reply {
        let _ = reply.send(within);
      }
    };
    if save && self.begin_save() {
      answer(SAVE_TIMEOUT + self.graph.orch.stop_within());
      return self.finish_freeze();
    }
    // Drops a save a quit has begun, or could not.
    if self.freezing_for_quit() {
      self.thaw();
    }
    let at_once = self.graph.orch.begin_quit();
    answer(match at_once {
      true => Duration::ZERO,
      false => self.graph.orch.stop_within(),
    });
    at_once
  }

  /// Freezes so the graph can be saved before the quit stops anything.
  /// Returns whether it will be.
  fn begin_save(&mut self) -> bool {
    if self.save.is_none() || self.graph.quitting() {
      return false;
    }
    self.freeze(FreezePurpose::Quit);
    let number = self.freezes;
    let sender = self.sender.clone();
    tokio::spawn(async move {
      tokio::time::sleep(SAVE_TIMEOUT).await;
      let _ = sender.send(KernelMessage {
        from: INIT_TASK_ID,
        command: KernelCommand::FreezeTimeout(number),
      });
    });
    true
  }

  // ---- Freeze ----

  fn begin_upgrade(
    &mut self,
    reply: oneshot::Sender<Result<KernelSnapshot, String>>,
  ) {
    // Quit is deferred while frozen, so this holds for the whole freeze.
    let refused = if self.frozen.is_some() {
      Some("a freeze is already in progress")
    } else if self.graph.quitting() {
      Some("the runner is shutting down")
    } else {
      None
    };
    if let Some(why) = refused {
      let _ = reply.send(Err(why.to_string()));
      return;
    }
    self.freeze(FreezePurpose::Upgrade(Some(reply)));
  }

  fn freeze(&mut self, purpose: FreezePurpose) {
    self.freezes += 1;
    let waiting = self.graph.freeze(self.freezes);
    self.frozen = Some(Frozen {
      number: self.freezes,
      purpose,
      waiting,
      snapshots: HashMap::new(),
      deferred: VecDeque::new(),
    });
  }

  fn on_task_frozen(
    &mut self,
    id: TaskId,
    number: u64,
    snapshot: snap::ProcessTask,
  ) {
    let Some(frozen) = self.frozen.as_mut() else {
      log::debug!("Ignoring TaskFrozen from {:?} outside a freeze", id);
      return;
    };
    if frozen.number == number && frozen.waiting.remove(&id) {
      frozen.snapshots.insert(id, snapshot);
    }
  }

  /// Takes what the tasks reported before they froze. Once every task has
  /// answered, hands the snapshot on: to the upgrade, or to the save
  /// callback, and then the quit goes on. Returns true when the loop
  /// should exit at once.
  fn finish_freeze(&mut self) -> bool {
    let Some(frozen) = self.frozen.as_mut() else {
      return false;
    };
    self.graph.take_reports();
    if !frozen.waiting.is_empty() {
      return false;
    }
    let snapshots = std::mem::take(&mut frozen.snapshots);
    match &mut frozen.purpose {
      FreezePurpose::Upgrade(reply) => {
        if let Some(reply) = reply.take() {
          let _ = reply.send(Ok(saved::snapshot(&self.graph, snapshots)));
        }
        false
      }
      FreezePurpose::Quit => {
        if let Some(save) = self.save.as_mut()
          && let Err(err) = save(saved::snapshot(&self.graph, snapshots))
        {
          log::warn!("Not saving the tasks: {err}");
        }
        self.thaw();
        self.graph.orch.begin_quit()
      }
    }
  }

  /// Whether the current freeze belongs to a quit.
  fn freezing_for_quit(&self) -> bool {
    match &self.frozen {
      Some(frozen) => matches!(frozen.purpose, FreezePurpose::Quit),
      None => false,
    }
  }

  fn thaw(&mut self) {
    if let Some(mut frozen) = self.frozen.take() {
      self.graph.thaw();
      // They came before what an earlier thaw has left to handle.
      frozen.deferred.append(&mut self.replay);
      self.replay = frozen.deferred;
    }
  }

  // ---- Queries ----

  fn handle_query(&self, query: KernelQuery) {
    let graph = &self.graph;
    match query {
      KernelQuery::ListTasks(selector, reply) => {
        let ids = graph.listed(&selector).into_iter();
        let _ = reply.send(ids.filter_map(|id| graph.info(id)).collect());
      }
      KernelQuery::Explain(selector, reply) => {
        let ids = graph.tree().matching(&selector).into_iter();
        let _ = reply.send(ids.filter_map(|id| graph.explain(id)).collect());
      }
      KernelQuery::Folders(space, reply) => {
        let _ = reply.send(graph.tree().folders(&SpaceSelector::One(space)));
      }
      KernelQuery::Describe(selector, reply) => {
        let ids = graph.listed(&selector).into_iter();
        let _ = reply.send(ids.filter_map(|id| graph.describe(id)).collect());
      }
    }
  }
}

fn answer(ack: Ack, count: usize) {
  if let Some(ack) = ack {
    let _ = ack.send(count);
  }
}

#[cfg(test)]
#[path = "kernel_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "kernel_prop.rs"]
mod kernel_prop;

#[cfg(test)]
#[path = "list_prop.rs"]
mod list_prop;
