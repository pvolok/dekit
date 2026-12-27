//! The runners a console shows: each one's tasks in the list, under ids
//! of the list's own, and under a group named for the runner when the
//! list shows every runner; the others on this machine found as they
//! start; and what the config of each would change, kept current.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;

use crate::config::config::Config;
use crate::config::tui::EventBinding;
use crate::console::{
  action::Action,
  app::{EventWhat, TaskEvent},
  keymap::Ran,
  link::{Link, RunnerEvent, is_code, socket_connector},
  modal::reload::change_counts,
  state::ConfigStatus,
  task_tree::Node,
  task_view::TaskView,
  ui_header::runner_name,
};
use crate::kernel::{
  task::{ExitInfo, TaskId, TaskKind, TaskState},
  task_path::{TaskPath, path_name, unique},
};
use crate::protocol::{
  RpcRequest, RpcState, RpcTaskInfo, codes, rpc::RpcListed,
};
use crate::reload::{Plan, ReloadResult};
use crate::runner::{RunnerSpec, lockfile};
use crate::target::Target;
use crate::tasks_diff::TasksDiff;

use super::{App, AppMsg, Ended, list_path};

/// How often the console looks for runners started since.
const TICK: Duration = Duration::from_secs(2);
/// How long a change to the config's files settles before it is read:
/// an editor's save can be several writes. A burst of changes to the
/// tasks is compared once too.
const SETTLE: Duration = Duration::from_millis(50);
/// How long a runner that could not be shown waits to be tried again.
const RETRY: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct RunnerId(pub(crate) u64);

pub struct Runner {
  pub id: RunnerId,
  pub link: Link,
  /// The runner's dekit version, as it last said.
  pub version: String,
  /// Set once it is gone, until it is let go.
  pub lost: Option<Lost>,
  /// The group its tasks are under; empty when its tasks are at the top.
  pub name: String,
  /// The folder in the list that its group is, while it has one.
  pub folder: Option<TaskId>,
  /// The list's id of each of its tasks and folders, by its own.
  local: HashMap<TaskId, TaskId>,
  /// Its list order, kept as the runner says it changes.
  order: Order,
  /// What its config would change, by the list's ids.
  pub status: ConfigStatus,
  status_dirty: bool,
  status_running: bool,
  /// Its list being followed; aborted when it stops being shown.
  watch: tokio::task::AbortHandle,
  /// Its path to select once its list comes in.
  select: Option<String>,
}

/// Why a runner is gone, unless it quit.
pub struct Lost(pub Option<String>);

/// A runner's list order, by its own ids: what each task and folder is
/// listed right after, none for the first.
#[derive(Default)]
struct Order(HashMap<TaskId, Option<TaskId>>);

impl Order {
  fn after(&self, id: TaskId) -> Option<Option<TaskId>> {
    self.0.get(&id).copied()
  }

  /// Lists `id` right after `after`, as the runner does: what was listed
  /// right after `after` is listed after `id` now.
  fn place(&mut self, id: TaskId, after: Option<TaskId>) {
    self.unplace(id);
    if let Some(next) = self.next_of(after) {
      self.0.insert(next, Some(id));
    }
    self.0.insert(id, after);
  }

  /// Takes `id` out: what was listed right after it is listed after what
  /// it was.
  fn unplace(&mut self, id: TaskId) {
    let Some(was) = self.0.remove(&id) else {
      return;
    };
    if let Some(next) = self.next_of(Some(id)) {
      self.0.insert(next, was);
    }
  }

  /// What is listed right after `after`, or first for none.
  fn next_of(&self, after: Option<TaskId>) -> Option<TaskId> {
    (self.0.iter())
      .find(|(_, listed)| **listed == after)
      .map(|(id, _)| *id)
  }
}

impl App {
  pub(super) fn runner(&self, id: RunnerId) -> Option<&Runner> {
    self.runners.iter().find(|runner| runner.id == id)
  }

  fn runner_mut(&mut self, id: RunnerId) -> Option<&mut Runner> {
    self.runners.iter_mut().find(|runner| runner.id == id)
  }

  fn alloc(&mut self) -> TaskId {
    self.next_id += 1;
    TaskId(self.next_id)
  }

  /// Shows a runner: in the list by name, whatever order the runners
  /// answer in, its group collapsed unless it is the first shown.
  /// `select` is its path to select.
  pub(super) fn add_runner(
    &mut self,
    link: Link,
    select: Option<String>,
  ) -> RunnerId {
    self.next_runner += 1;
    let id = RunnerId(self.next_runner);
    let key = list_key(&link);
    let at = (self.runners).partition_point(|r| list_key(&r.link) <= key);
    let (name, folder) = match self.state.all_projects {
      true => {
        let base = base_name(&link);
        let names: Vec<&str> =
          self.runners.iter().map(|r| r.name.as_str()).collect();
        let name = unique(&base, |name| names.contains(&name));
        (name, Some(self.alloc()))
      }
      false => (String::new(), None),
    };
    if let (Some(folder), Ok(path)) = (folder, TaskPath::new(name.as_str())) {
      let after = at.checked_sub(1).and_then(|at| self.runners[at].folder);
      let collapsed = !self.runners.is_empty();
      self.state.tasks.add_folder(folder, path, after, collapsed);
    }
    let tx = self.tx.clone();
    let watch = link.watch(move |event| {
      let _ = tx.send(AppMsg::Runner(id, event));
    });
    let runner = Runner {
      id,
      version: link.hello().version.clone(),
      link,
      lost: None,
      name,
      folder,
      local: HashMap::new(),
      order: Order::default(),
      status: ConfigStatus::default(),
      status_dirty: true,
      status_running: false,
      watch,
      select,
    };
    self.runners.insert(at, runner);
    id
  }

  /// Shows a runner opened by hand: one the console opened on, or picked
  /// to be shown. It is a project used recently, as one shown because it
  /// runs is not.
  pub(super) fn open_runner(
    &mut self,
    link: Link,
    select: Option<String>,
  ) -> RunnerId {
    if let Some(spec) = link.runner().cloned() {
      tokio::task::spawn_blocking(move || crate::runner::recent::touch(&spec));
    }
    self.add_runner(link, select)
  }

  /// Shows a runner picked to be shown, selecting it: in place of the one
  /// shown unless the list shows every runner.
  fn show_runner(&mut self, link: Link) {
    if !self.state.all_projects {
      for id in self.runners.iter().map(|r| r.id).collect::<Vec<_>>() {
        self.drop_runner(id);
      }
      self.open_runner(link, None);
      return;
    }
    let id = self.open_runner(link, None);
    self.select_runner(id);
  }

  /// Selects a runner's group, open, when the list shows every runner.
  fn select_runner(&mut self, id: RunnerId) {
    if self.state.all_projects
      && let Some(runner) = self.runner(id)
    {
      let name = runner.name.clone();
      self.state.tasks.select_path(&name);
      self.state.tasks.expand();
    }
  }

  /// Shows a runner started again, by a link to it, as what it was shown
  /// as before.
  pub(super) fn relink(&mut self, id: RunnerId, link: Link) {
    let focused = self.focused().is_some_and(|runner| runner.id == id);
    let select = self.selected_remote().filter(|_| focused);
    self.drop_runner(id);
    let id = self.add_runner(link, select);
    if focused {
      self.select_runner(id);
    }
  }

  /// Stops showing a runner.
  pub(super) fn drop_runner(&mut self, id: RunnerId) {
    let Some(at) = self.runners.iter().position(|runner| runner.id == id)
    else {
      return;
    };
    let runner = self.runners.remove(at);
    runner.watch.abort();
    for local in runner.local.values() {
      self.state.tasks.remove(*local);
    }
    if let Some(folder) = runner.folder {
      self.state.tasks.remove(folder);
    }
    self.sync_status();
  }

  /// Why a runner is gone, if it is: more than its link could tell.
  pub(super) fn explain_lost(&mut self, id: RunnerId, why: String) {
    let runner = self.runner_mut(id);
    if let Some(lost) = runner.and_then(|runner| runner.lost.as_mut()) {
      *lost = Lost(Some(why));
    }
  }

  /// Stops showing the runners that are gone, and leaves once none is
  /// shown. In an update a runner can be gone only for the time being.
  pub(super) fn let_go(&mut self) {
    if self.is_updating() {
      return;
    }
    let mut last = None;
    while let Some(runner) = self.runners.iter_mut().find(|r| r.lost.is_some())
    {
      let id = runner.id;
      let why = runner.lost.take().and_then(|Lost(why)| why);
      let name = runner.link.runner();
      let name = name.map_or("the runner".to_string(), runner_name);
      self.drop_runner(id);
      match &why {
        Some(why) => self.toast(format!("Lost {name}: {why}"), true),
        None => self.toast(format!("{name} stopped."), false),
      }
      last = why.or(last);
    }
    if self.runners.is_empty() {
      let why = last.unwrap_or_else(|| "the runner stopped".into());
      self.exit(Ended::Closed(why));
    }
  }

  /// The runner the selection is in, or the first.
  pub(super) fn focused(&self) -> Option<&Runner> {
    let selected = match self.state.tasks.selected() {
      Some((_, Node::Task(task))) => Some(task.runner),
      Some((path, Node::Group(_))) => {
        self.runner_at(path.as_str()).map(|(runner, _)| runner)
      }
      None => None,
    };
    selected
      .and_then(|id| self.runner(id))
      .or(self.runners.first())
  }

  /// The runner a path in the list is in, and the path on it: none for
  /// its group.
  pub(super) fn runner_at(
    &self,
    path: &str,
  ) -> Option<(RunnerId, Option<String>)> {
    if !self.state.all_projects {
      let runner = self.runners.first()?;
      return Some((runner.id, (!path.is_empty()).then(|| path.to_string())));
    }
    let (name, rest) = match path.split_once('/') {
      Some((name, rest)) => (name, Some(rest.to_string())),
      None => (path, None),
    };
    let runner = self.runners.iter().find(|runner| runner.name == name)?;
    Some((runner.id, rest))
  }

  /// The paths of a runner's tasks, as it has them.
  pub(super) fn remote_paths(&self, runner: RunnerId) -> Vec<String> {
    self
      .state
      .tasks
      .iter()
      .filter(|task| task.runner == runner)
      .filter_map(|task| self.remote_path(task))
      .collect()
  }

  /// The task's path on its runner.
  pub(super) fn remote_path(&self, task: &TaskView) -> Option<String> {
    let runner = self.runner(task.runner)?;
    match runner.name.is_empty() {
      true => Some(task.path.to_string()),
      false => task
        .path
        .as_str()
        .strip_prefix(&format!("{}/", runner.name))
        .map(str::to_string),
    }
  }

  /// The selected path, as its runner has it: none for a runner's group.
  /// Until the runner's list comes in, the path to select then.
  pub(super) fn selected_remote(&self) -> Option<String> {
    if let Some(path) = self.focused().and_then(|r| r.select.as_ref()) {
      return Some(path.clone());
    }
    match self.state.tasks.selected()? {
      (_, Node::Task(task)) => self.remote_path(task),
      (path, Node::Group(_)) => self.runner_at(path.as_str())?.1,
    }
  }

  /// Where a runner's path is in the list.
  pub(super) fn local_path(
    &self,
    runner: RunnerId,
    remote: &str,
  ) -> Option<TaskPath> {
    list_path(&self.runner(runner)?.name, remote)
  }

  /// The selected task, or every task in the selected group, on its
  /// runner.
  pub(super) fn selected_target(&self) -> Option<(RunnerId, Target)> {
    match self.state.tasks.selected()? {
      (_, Node::Task(task)) => Some((task.runner, Target::Id(task.remote))),
      (path, Node::Group(_)) => {
        let (runner, rest) = self.runner_at(path.as_str())?;
        let glob = match rest {
          Some(rest) => format!("{rest}/**"),
          None => "**".to_string(),
        };
        Some((runner, Target::glob(&glob)))
      }
    }
  }

  /// The list's id for what a runner lists after: in the runner's own
  /// group, its folder when it is listed first there.
  fn local_after(
    &self,
    runner: &Runner,
    after: Option<TaskId>,
  ) -> Option<TaskId> {
    match after {
      Some(after) => runner.local.get(&after).copied().or(runner.folder),
      None => runner.folder,
    }
  }

  pub(super) fn runner_event(&mut self, id: RunnerId, event: RunnerEvent) {
    if self.runner(id).is_none() {
      return;
    }
    match event {
      RunnerEvent::Tasks(tasks) => {
        self.replace_tasks(id, tasks.tasks, tasks.folders);
        self.touch_status(id);
      }
      RunnerEvent::Task(listed) => self.upsert_task(id, *listed),
      RunnerEvent::Removed(remote) => {
        let local = self.runner_mut(id).and_then(|runner| {
          runner.order.unplace(remote);
          runner.local.remove(&remote)
        });
        if let Some(local) = local {
          self.state.tasks.remove(local);
        }
        self.touch_status(id);
      }
      RunnerEvent::Folder(folder) => self.upsert_folder(id, folder),
      RunnerEvent::ConfigChanged => self.touch_status(id),
      RunnerEvent::Bell(remote) => {
        self.task_event(id, remote, EventWhat::Bell);
      }
      RunnerEvent::Notify(ev) => {
        self.task_event(id, ev.id, EventWhat::Notify(ev.notify));
      }
      RunnerEvent::Exit(ev) => {
        self.task_event(id, ev.id, EventWhat::Exit(ev.end));
      }
      RunnerEvent::Progress(ev) => {
        let local = self
          .runner(id)
          .and_then(|runner| runner.local.get(&ev.id).copied());
        if let Some(local) = local {
          let progress = ev.progress.map(Into::into);
          self
            .state
            .tasks
            .update(local, |task| task.progress = progress);
        }
      }
      RunnerEvent::Version(version) => {
        if let Some(runner) = self.runner_mut(id) {
          runner.version = version;
        }
      }
      RunnerEvent::Lost(why) => {
        if let Some(runner) = self.runner_mut(id) {
          runner.lost = Some(Lost(why));
        }
      }
    }
  }

  /// Runs what `tui.on` binds to what happened to a task, each binding
  /// whose `if` matches in turn.
  fn task_event(&mut self, id: RunnerId, remote: TaskId, what: EventWhat) {
    let task = (self.runner(id)).and_then(|runner| runner.local.get(&remote));
    let task = task.copied();
    let kind = task.and_then(|task| self.state.tasks.task(task));
    let kind = kind.map(|task| task.kind);
    let on = &self.config.tui.on;
    let bindings: Vec<&EventBinding> = match &what {
      // Only `task-exit` bindings have an `if`, and it needs the task.
      EventWhat::Exit(end) => {
        let Some(kind) = kind else {
          return;
        };
        let (ok, asked) = (end.ok(), end.asked());
        (on.task_exit.iter())
          .filter(|binding| binding.filter.matches(ok, asked, kind))
          .collect()
      }
      EventWhat::Bell => on.task_bell.iter().collect(),
      EventWhat::Notify(_) => on.task_notify.iter().collect(),
    };
    let actions: Vec<Action> =
      bindings.into_iter().map(|b| b.action.clone()).collect();
    let event = TaskEvent { task, what };
    for action in actions {
      self.run_action(action, &Ran::default(), Some(&event));
    }
  }

  fn add_task(&mut self, id: RunnerId, listed: RpcListed) {
    let RpcListed { info, after } = listed;
    let Some(path) = self.local_path(id, &info.path) else {
      log::warn!("no place in the list for '{}'", info.path);
      return;
    };
    let Some(runner) = self.runner(id) else {
      return;
    };
    let remote_after = after;
    let after = self.local_after(runner, after);
    let local = self.alloc();
    let moved = is_moved(&info);
    let view = TaskView {
      id: local,
      runner: id,
      remote: info.id,
      label: info.label,
      path: Arc::new(path),
      kind: task_kind(info.kind.as_deref()),
      status: task_state(&info.state),
      wanted: info.state.wanted,
      live: info.state.live,
      spec: info.spec,
      changes: info.changes,
      base: info.base,
      moved,
      origin: info.origin,
      attention: false,
      progress: info.progress.map(Into::into),
    };
    if let Some(runner) = self.runner_mut(id) {
      runner.local.insert(info.id, local);
      runner.order.place(info.id, remote_after);
    }
    self.state.tasks.add(view, after);
  }

  /// A task the runner lists: added when it is new, else changed, and
  /// moved when it is listed elsewhere now.
  fn upsert_task(&mut self, id: RunnerId, listed: RpcListed) {
    let Some(runner) = self.runner(id) else {
      return;
    };
    let Some(&local) = runner.local.get(&listed.info.id) else {
      self.add_task(id, listed);
      return self.touch_status(id);
    };
    let RpcListed { info, after } = listed;
    let path = self.local_path(id, &info.path);
    let shown = self.state.tasks.task(local).map(|task| task.path.clone());
    let moved = runner.order.after(info.id) != Some(after)
      || path.as_ref() != shown.as_deref();
    if moved && let Some(path) = path {
      let to = self.local_after(runner, after);
      self.state.tasks.move_task(local, path, to);
      if let Some(runner) = self.runner_mut(id) {
        runner.order.place(info.id, after);
      }
      self.touch_status(id);
    }
    self.change_task(id, info);
  }

  /// A folder the runner lists: added when it is new, else moved.
  fn upsert_folder(
    &mut self,
    id: RunnerId,
    folder: crate::protocol::rpc::RpcFolder,
  ) {
    let Some(path) = self.local_path(id, &folder.path) else {
      return;
    };
    let Some(runner) = self.runner(id) else {
      return;
    };
    let after = self.local_after(runner, folder.after);
    match runner.local.get(&folder.id).copied() {
      Some(local) => self.state.tasks.move_task(local, path, after),
      None => {
        let local = self.alloc();
        self
          .state
          .tasks
          .add_folder(local, path, after, folder.collapsed);
        if let Some(runner) = self.runner_mut(id) {
          runner.local.insert(folder.id, local);
        }
      }
    }
    if let Some(runner) = self.runner_mut(id) {
      runner.order.place(folder.id, folder.after);
    }
    self.touch_status(id);
  }

  fn change_task(&mut self, id: RunnerId, info: RpcTaskInfo) {
    let Some(local) = self.runner(id).and_then(|r| r.local.get(&info.id))
    else {
      return;
    };
    let local = *local;
    let mut redefined = false;
    self.state.tasks.update(local, |task| {
      task.moved = is_moved(&info);
      redefined = task.spec != info.spec
        || task.changes != info.changes
        || task.base != info.base
        || task.origin != info.origin
        || task.label != info.label;
      task.label = info.label;
      task.kind = task_kind(info.kind.as_deref());
      task.status = task_state(&info.state);
      task.wanted = info.state.wanted;
      task.live = info.state.live;
      task.spec = info.spec;
      task.changes = info.changes;
      task.base = info.base;
      task.origin = info.origin;
      task.progress = info.progress.map(Into::into);
    });
    if redefined {
      self.touch_status(id);
    }
  }

  /// The runner's list as it is, in place of what was known of it: the
  /// groups stay open or closed as they were, and the selection where
  /// it was.
  fn replace_tasks(
    &mut self,
    id: RunnerId,
    tasks: Vec<RpcListed>,
    folders: Vec<crate::protocol::rpc::RpcFolder>,
  ) {
    let selected = self
      .state
      .tasks
      .selected()
      .map(|(path, _)| path.to_string());
    let Some(runner) = self.runner(id) else {
      return;
    };
    let prefix = match runner.name.is_empty() {
      true => String::new(),
      false => format!("{}/", runner.name),
    };
    let attending: std::collections::HashSet<TaskId> = runner
      .local
      .iter()
      .filter(|(_, local)| {
        self.state.tasks.task(**local).is_some_and(|t| t.attention)
      })
      .map(|(remote, _)| *remote)
      .collect();
    let old: Vec<TaskId> = runner.local.values().copied().collect();
    self.state.tasks.seed(&prefix);
    for local in old {
      self.state.tasks.remove(local);
    }
    if let Some(runner) = self.runner_mut(id) {
      runner.local.clear();
      runner.order = Order::default();
    }
    for listed in in_list_order(tasks, folders) {
      match listed {
        Listed::Task(listed) => {
          let remote = listed.info.id;
          self.add_task(id, *listed);
          if attending.contains(&remote)
            && let Some(local) = self
              .runner(id)
              .and_then(|runner| runner.local.get(&remote).copied())
          {
            self.state.tasks.update(local, |task| task.attention = true);
          }
        }
        Listed::Folder(folder) => self.upsert_folder(id, folder),
      }
    }
    let first = self.runner_mut(id).and_then(|r| r.select.take());
    match first.and_then(|remote| self.local_path(id, &remote)) {
      Some(path) => self.state.tasks.select_path(path.as_str()),
      None => {
        if let Some(path) = selected {
          self.state.tasks.select_path(&path);
        }
      }
    }
  }

  /// Something the config is compared with changed on a runner.
  fn touch_status(&mut self, id: RunnerId) {
    if let Some(runner) = self.runner_mut(id) {
      runner.status_dirty = true;
    }
  }

  /// Compares each runner's config with its tasks again once its files or
  /// the tasks changed; at most one comparison at a time per runner.
  pub(super) fn refresh_status(&mut self) {
    let mut asked = Vec::new();
    for runner in &mut self.runners {
      if !runner.status_dirty
        || runner.status_running
        || runner.link.runner().is_none()
      {
        continue;
      }
      runner.status_dirty = false;
      runner.status_running = true;
      asked.push((runner.id, runner.link.clone()));
    }
    for (id, link) in asked {
      self.spawn(async move {
        tokio::time::sleep(SETTLE).await;
        let status = status(&link).await;
        move |app: &mut App| app.status_in(id, status)
      });
    }
  }

  fn status_in(
    &mut self,
    id: RunnerId,
    status: anyhow::Result<(usize, usize)>,
  ) {
    let status = match status {
      Ok((changes, here)) => ConfigStatus {
        broken: false,
        changes,
        here,
      },
      Err(err) => {
        if !is_code(&err, codes::BAD_CONFIG) {
          log::debug!("no config status: {err:#}");
        }
        ConfigStatus {
          broken: is_code(&err, codes::BAD_CONFIG),
          ..ConfigStatus::default()
        }
      }
    };
    if let Some(runner) = self.runner_mut(id) {
      runner.status = status;
      runner.status_running = false;
    }
    self.sync_status();
  }

  /// The status shown: that of the runner in focus.
  pub(super) fn sync_status(&mut self) {
    let focused = self.focused();
    self.state.config = ConfigStatus {
      broken: focused.is_some_and(|runner| runner.status.broken),
      changes: focused.map_or(0, |runner| runner.status.changes),
      here: focused.map_or(0, |runner| runner.status.here),
    };
    self.dirty = true;
  }

  /// Shows every running project, or goes back to the one the selection
  /// is in. The selection stays on what it was on.
  pub(super) fn toggle_all_projects(&mut self) {
    let Some(focused) = self.focused() else {
      return;
    };
    let link = focused.link.clone();
    let select = self.selected_remote();
    for id in self.runners.iter().map(|r| r.id).collect::<Vec<_>>() {
      self.drop_runner(id);
    }
    self.state.all_projects = !self.state.all_projects;
    self.add_runner(link, select);
    match self.state.all_projects {
      true => self.discovery = Some(discover(self.tx.clone())),
      false => {
        if let Some(discovery) = self.discovery.take() {
          discovery.abort();
        }
      }
    }
  }

  /// Shows the runner at `root`: its group, when it is shown already;
  /// otherwise it is connected to, started if it is not running, and
  /// shown in place of the one shown unless the list shows every runner.
  pub(super) fn switch_runner(&mut self, kind: &str, root: &str) {
    let Some(kind) = crate::runner::RunnerKind::from_name(kind) else {
      return self.toast(format!("No runner kind '{kind}'."), true);
    };
    let spec = match RunnerSpec::exact(kind, std::path::Path::new(root)) {
      Ok(spec) => spec,
      Err(err) => return self.toast(format!("{err:#}"), true),
    };
    match self.shown(&spec) {
      Some(id) => self.select_runner(id),
      None => self.connect(spec, true),
    }
  }

  /// Connects to a runner off the loop, and shows it once it answers;
  /// with `focus`, selects it then, starting it when it is not running.
  fn connect(&mut self, spec: RunnerSpec, focus: bool) {
    if !self.connecting.insert(spec.clone()) {
      return;
    }
    if focus {
      self.toast(format!("Opening {}…", runner_name(&spec)), false);
    }
    self.spawn(async move {
      let opened = async {
        let conn =
          crate::runner::socket::connect_client_socket(&spec, focus).await?;
        Link::open_with(
          Some(spec.clone()),
          socket_connector(spec.clone()),
          conn,
        )
        .await
      }
      .await;
      move |app: &mut App| {
        app.connecting.remove(&spec);
        match opened {
          Ok(link) if focus => app.show_runner(link),
          // Found while every runner was shown.
          Ok(link) => {
            if app.state.all_projects {
              app.add_runner(link, None);
            }
          }
          Err(err) => {
            app.failed.insert(spec.clone(), Instant::now());
            if focus {
              app.toast(format!("{}: {err:#}", runner_name(&spec)), true);
            } else {
              log::debug!("not showing {}: {err:#}", spec.root.display());
            }
          }
        }
      }
    });
  }

  /// The runners found running: each one not shown yet is shown.
  pub(super) fn found(&mut self, running: Vec<RunnerSpec>) {
    if !self.state.all_projects {
      return;
    }
    let now = Instant::now();
    self.failed.retain(|_, at| now.duration_since(*at) < RETRY);
    for spec in running {
      if self.shown(&spec).is_none() && !self.failed.contains_key(&spec) {
        self.connect(spec, false);
      }
    }
  }

  /// The runner of `spec`, if it is shown.
  pub(super) fn shown(&self, spec: &RunnerSpec) -> Option<RunnerId> {
    let mut runners = self.runners.iter();
    let runner = runners.find(|runner| runner.link.runner() == Some(spec));
    runner.map(|runner| runner.id)
  }
}

/// What a runner's group is named, unless another has the name.
fn base_name(link: &Link) -> String {
  link
    .runner()
    .map_or("runner".to_string(), |spec| path_name(&runner_name(spec)))
}

/// What the runners are listed by: the name in any case, then the root.
fn list_key(link: &Link) -> (String, Option<&Path>) {
  let root = link.runner().map(|spec| spec.root.as_path());
  (base_name(link).to_lowercase(), root)
}

/// Whether the task is at another path than its config entry.
fn is_moved(info: &RpcTaskInfo) -> bool {
  let origin = info.origin.as_ref();
  origin.is_some_and(|origin| !origin.is_at(Some(&info.path)))
}

/// How many changes the config has, and how many were made here; only
/// reads.
async fn status(link: &Link) -> anyhow::Result<(usize, usize)> {
  let (plan, diff) = config_changes(link).await?;
  Ok(change_counts(&plan, &diff))
}

/// What a reload has to offer, and what the tasks have otherwise than the
/// config; only reads.
pub(super) async fn config_changes(
  link: &Link,
) -> anyhow::Result<(Plan, TasksDiff)> {
  let dry = RpcRequest::Reload {
    apply: false,
    plan: None,
  };
  let (reload, diff): (ReloadResult, TasksDiff) =
    tokio::try_join!(link.ask(dry), link.ask(RpcRequest::TasksDiff {}))?;
  Ok((reload.plan, diff))
}

enum Listed {
  Task(Box<RpcListed>),
  Folder(crate::protocol::rpc::RpcFolder),
}

/// The tasks and folders of a `tasks` event in list order: each after the
/// one it is listed after.
fn in_list_order(
  tasks: Vec<RpcListed>,
  folders: Vec<crate::protocol::rpc::RpcFolder>,
) -> Vec<Listed> {
  let mut next: HashMap<Option<TaskId>, Vec<Listed>> = HashMap::new();
  for task in tasks {
    next
      .entry(task.after)
      .or_default()
      .push(Listed::Task(Box::new(task)));
  }
  for folder in folders {
    next
      .entry(folder.after)
      .or_default()
      .push(Listed::Folder(folder));
  }
  let mut ordered = Vec::new();
  let mut after = None;
  while let Some(mut listed) = next.remove(&after) {
    let first = listed.remove(0);
    if !listed.is_empty() {
      next.insert(after, listed);
    }
    after = Some(match &first {
      Listed::Task(task) => task.info.id,
      Listed::Folder(folder) => folder.id,
    });
    ordered.push(first);
  }
  // After what is not listed: last, as they came.
  let mut rest: Vec<(Option<TaskId>, Vec<Listed>)> = next.into_iter().collect();
  rest.sort_by_key(|(after, _)| after.map(|id| id.0));
  ordered.extend(rest.into_iter().flat_map(|(_, listed)| listed));
  ordered
}

/// A task state as the wire has it.
pub fn task_state(state: &RpcState) -> TaskState {
  let info = ExitInfo {
    code: state.exit_code,
    signal: state.signal,
    ready_timeout: state.reason.as_deref() == Some("ready_timeout"),
  };
  match state.state.as_str() {
    "starting" => TaskState::Starting,
    "running" => TaskState::Running,
    "ready" => TaskState::Ready,
    "stopping" => TaskState::Stopping,
    "backoff" => TaskState::Backoff(info),
    "done" => TaskState::Done(info),
    "exited" => TaskState::Exited(info),
    _ => TaskState::Idle,
  }
}

fn task_kind(kind: Option<&str>) -> TaskKind {
  match kind {
    Some("job") => TaskKind::Job,
    _ => TaskKind::Service,
  }
}

/// Tells the console each time the user config changes, as it reads
/// then.
pub(super) fn follow_user_config(tx: UnboundedSender<AppMsg>) {
  tokio::spawn(async move {
    let (changes, mut rx) = tokio::sync::watch::channel(0u64);
    let changes = Arc::new(changes);
    // Watches the files each read of the user config names, and goes
    // with the console.
    let made = tokio::task::spawn_blocking(move || {
      let config = Config::user();
      let watch = crate::config::watch::ConfigWatch::new(changes);
      let mut watch = watch
        .map_err(|err| log::warn!("Can't watch the user config: {err}"))
        .ok()?;
      watch.set(&config.watched);
      Some(watch)
    })
    .await;
    let Ok(Some(mut watch)) = made else { return };
    loop {
      tokio::select! {
        changed = rx.changed() => if changed.is_err() { break },
        () = tx.closed() => break,
      }
      tokio::time::sleep(SETTLE).await;
      let read = tokio::task::spawn_blocking(move || {
        let config = Config::user();
        watch.set(&config.watched);
        (watch, config)
      })
      .await;
      let Ok((kept, config)) = read else { break };
      watch = kept;
      if tx.send(AppMsg::UserConfig(Arc::new(config))).is_err() {
        break;
      }
    }
  });
}

/// Looks for the runners on this machine every `TICK`, until aborted or
/// the console is gone.
pub(super) fn discover(
  tx: UnboundedSender<AppMsg>,
) -> tokio::task::AbortHandle {
  let discovery = tokio::spawn(async move {
    loop {
      let running = tokio::task::spawn_blocking(|| {
        lockfile::list_runners()
          .unwrap_or_default()
          .into_iter()
          .filter(|info| info.is_running)
          .map(|info| info.contents.spec())
          .collect::<Vec<_>>()
      })
      .await
      .unwrap_or_default();
      let msg = super::edit::ConsoleMsg::new(move |app| app.found(running));
      if tx.send(AppMsg::Post(msg)).is_err() {
        break;
      }
      tokio::time::sleep(TICK).await;
    }
  });
  discovery.abort_handle()
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The console follows the runner's list from its events: a task
  /// added in the middle, a change that moves nothing, a move, and a
  /// removal, as drawn.
  #[tokio::test]
  async fn the_list_follows_the_runners_events() {
    use crate::{
      command::{Command, execute},
      console::app::{Setup, Started, start},
      kernel::{
        kernel::Kernel,
        kernel_message::{KernelCommand, Place},
      },
      term::Geometry,
    };

    let kernel = Kernel::new();
    let pc = kernel.context();
    let kernel = tokio::spawn(kernel.run());
    let config = Arc::new(Config::make_default());
    let ctx =
      crate::dekit::server::ServerCtx::local(pc.clone(), config.clone());
    let link =
      Link::open(None, crate::mprocs::mprocs::local_connector(ctx)).await;
    let Started { screen, .. } = start(Setup {
      keymap: config.keymap.build(),
      config: config.clone(),
      geometry: Geometry::cells(80, 16),
      caps: Default::default(),
      links: vec![link.unwrap()],
      follow_user_config: false,
      view: Default::default(),
    });
    // The names down the list, as drawn.
    let listed = || {
      let frame = screen.load();
      (0..frame.size.height)
        .filter_map(|row| {
          let text = frame.row_text(row, 0, 30);
          ["alpha", "bravo", "xray", "renamed"]
            .into_iter()
            .find(|name| text.contains(name))
        })
        .collect::<Vec<_>>()
    };
    let shows = async |want: &[&str]| {
      for _ in 0..200 {
        if listed() == want {
          return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
      panic!("the list is {:?}, not {want:?}", listed());
    };
    let run = async |command: Command| {
      execute(&pc, &config, &command).await.unwrap();
    };
    let add = |path: &str, place: Place| Command::Add {
      target: Target::glob(path),
      spec: serde_yaml::from_str("{cmd: [sh, -c, 'true']}").unwrap(),
      place,
      start: false,
    };

    run(add("alpha", Place::Keep)).await;
    run(add("bravo", Place::Keep)).await;
    shows(&["alpha", "bravo"]).await;
    run(add("xray", Place::After(TaskPath::new("alpha").unwrap()))).await;
    shows(&["alpha", "xray", "bravo"]).await;
    // A change, as a rename is, leaves the task where it is.
    run(Command::Rename {
      target: Target::glob("bravo"),
      name: "renamed".to_string(),
    })
    .await;
    shows(&["alpha", "xray", "renamed"]).await;
    run(Command::Move {
      target: Target::glob("bravo"),
      to: None,
      place: Place::First,
    })
    .await;
    shows(&["renamed", "alpha", "xray"]).await;
    run(Command::Remove {
      target: Target::glob("xray"),
    })
    .await;
    shows(&["renamed", "alpha"]).await;

    pc.send(KernelCommand::Quit);
    tokio::time::timeout(Duration::from_secs(5), kernel)
      .await
      .unwrap()
      .unwrap();
  }

  /// What `tui.on` binds to a run's end runs when a run ends, on the
  /// task it ended for; a task that had ended before the console
  /// followed the runner sets nothing off.
  #[tokio::test]
  async fn a_run_ending_runs_its_bindings() {
    use crate::{
      config::tui::ExitFilter,
      console::{
        action::Action,
        app::{HostMsg, Setup, Started, start},
      },
      kernel::{
        kernel::Kernel,
        kernel_message::{KernelCommand, TaskRegistration, TaskSelector, Verb},
        task::{TaskCmd, TaskDef, TaskReport},
      },
      term::Geometry,
    };

    let kernel = Kernel::new();
    let pc = kernel.context();
    let task_id = pc.alloc_id();
    let def = TaskDef {
      path: Some(TaskPath::new("fails").unwrap()),
      ..Default::default()
    };
    // Each run starts, then ends on its own with 3.
    let _ack = pc.register_task(TaskRegistration::async_task(
      task_id,
      def,
      |ctx, mut receiver| async move {
        while let Some(cmd) = receiver.recv().await {
          if let TaskCmd::Start(run) = cmd {
            ctx.report(run.number, TaskReport::Started);
            ctx.report(run.number, TaskReport::Stopped(ExitInfo::code(3)));
          }
        }
      },
    ));
    let kernel = tokio::spawn(kernel.run());
    let start_it = || {
      pc.send(KernelCommand::Act(
        Verb::Start,
        TaskSelector::Id(task_id),
        None,
      ))
    };
    start_it();
    // That run is over before the console links.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while pc.list_tasks(TaskSelector::Id(task_id)).await[0]
      .last
      .is_none()
    {
      assert!(
        tokio::time::Instant::now() < deadline,
        "the run never ended"
      );
      tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let mut config = Config::make_default();
    config.tui.on.task_exit = vec![EventBinding {
      filter: ExitFilter {
        ok: Some(false),
        asked: Some(false),
        kind: None,
      },
      action: Action::Batch {
        cmds: vec![
          Action::Bell,
          Action::Notify {
            title: None,
            body: None,
            urgency: None,
          },
        ],
      },
    }];
    let config = Arc::new(config);
    let ctx =
      crate::dekit::server::ServerCtx::local(pc.clone(), config.clone());
    let link =
      Link::open(None, crate::mprocs::mprocs::local_connector(ctx)).await;
    let Started { mut host, .. } = start(Setup {
      keymap: config.keymap.build(),
      config: config.clone(),
      geometry: Geometry::cells(80, 16),
      caps: Default::default(),
      links: vec![link.unwrap()],
      follow_user_config: false,
      view: Default::default(),
    });
    // What the console tells the terminal, but the paints: `n` things,
    // or what it told by the time `wait` is up.
    let mut told = async |n: usize, wait: Duration| {
      let mut told = Vec::new();
      let deadline = tokio::time::Instant::now() + wait;
      while told.len() < n
        && let Ok(Some(msg)) =
          tokio::time::timeout_at(deadline, host.recv()).await
      {
        match msg {
          HostMsg::Bell => told.push("bell".to_string()),
          HostMsg::Notify { title, body, .. } => {
            told.push(format!("notify {title}: {body}"))
          }
          HostMsg::Paint | HostMsg::Copy(_) | HostMsg::Exit(_) => (),
        }
      }
      told
    };

    // The run that ended before is in the list it was sent, and sets off
    // nothing.
    assert_eq!(
      told(1, Duration::from_millis(300)).await,
      Vec::<String>::new()
    );
    start_it();
    assert_eq!(
      told(2, Duration::from_secs(5)).await,
      ["bell", "notify fails: Exited with code 3"]
    );

    pc.send(KernelCommand::Quit);
    tokio::time::timeout(Duration::from_secs(5), kernel)
      .await
      .unwrap()
      .unwrap();
  }

  /// A runner picked while the console shows one runner takes its place:
  /// the list is the new runner's alone, and the old one is no longer
  /// followed.
  #[tokio::test]
  async fn a_switch_shows_the_picked_runner_in_place() {
    use crate::{
      command::{Command, execute},
      console::app::{ConsoleMsg, Setup, Started, start},
      kernel::{
        kernel::Kernel,
        kernel_message::{KernelCommand, Place},
      },
      term::Geometry,
    };

    let config = Arc::new(Config::make_default());
    let add = |path: &str| Command::Add {
      target: Target::glob(path),
      spec: serde_yaml::from_str("{cmd: [sh, -c, 'true']}").unwrap(),
      place: Place::Keep,
      start: false,
    };
    let mut kernels = Vec::new();
    let mut links = Vec::new();
    let mut contexts = Vec::new();
    for task in ["alpha", "bravo"] {
      let kernel = Kernel::new();
      let pc = kernel.context();
      kernels.push(tokio::spawn(kernel.run()));
      execute(&pc, &config, &add(task)).await.unwrap();
      let ctx =
        crate::dekit::server::ServerCtx::local(pc.clone(), config.clone());
      let link =
        Link::open(None, crate::mprocs::mprocs::local_connector(ctx)).await;
      links.push(link.unwrap());
      contexts.push(pc);
    }
    let second = links.pop().unwrap();
    let Started { app, screen, .. } = start(Setup {
      keymap: config.keymap.build(),
      config: config.clone(),
      geometry: Geometry::cells(80, 16),
      caps: Default::default(),
      links,
      follow_user_config: false,
      view: Default::default(),
    });
    let listed = || {
      let frame = screen.load();
      (0..frame.size.height)
        .filter_map(|row| {
          let text = frame.row_text(row, 0, 30);
          ["alpha", "bravo", "xray"]
            .into_iter()
            .find(|name| text.contains(name))
        })
        .collect::<Vec<_>>()
    };
    let shows = async |want: &[&str]| {
      for _ in 0..200 {
        if listed() == want {
          return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
      panic!("the list is {:?}, not {want:?}", listed());
    };

    shows(&["alpha"]).await;
    let show = ConsoleMsg::new(move |app| app.show_runner(second));
    app.send(AppMsg::Post(show)).unwrap();
    shows(&["bravo"]).await;
    // A task added to the runner left is not shown.
    execute(&contexts[0], &config, &add("xray")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    shows(&["bravo"]).await;

    for (pc, kernel) in contexts.iter().zip(kernels) {
      pc.send(KernelCommand::Quit);
      tokio::time::timeout(Duration::from_secs(5), kernel)
        .await
        .unwrap()
        .unwrap();
    }
  }

  /// A runner shown again has an empty list at first: what was selected
  /// still counts as selected, for a console reopened right then.
  #[tokio::test]
  async fn the_selection_outlives_an_empty_list() {
    use crate::{
      command::{Command, execute},
      console::app::{ConsoleMsg, Setup, start},
      kernel::{
        kernel::Kernel,
        kernel_message::{KernelCommand, Place},
      },
      term::Geometry,
    };

    let config = Arc::new(Config::make_default());
    let kernel = Kernel::new();
    let pc = kernel.context();
    let kernel = tokio::spawn(kernel.run());
    for path in ["alpha", "bravo"] {
      let add = Command::Add {
        target: Target::glob(path),
        spec: serde_yaml::from_str("{cmd: [sh, -c, 'true']}").unwrap(),
        place: Place::Keep,
        start: false,
      };
      execute(&pc, &config, &add).await.unwrap();
    }
    let ctx =
      crate::dekit::server::ServerCtx::local(pc.clone(), config.clone());
    let link =
      Link::open(None, crate::mprocs::mprocs::local_connector(ctx)).await;
    let console = start(Setup {
      keymap: config.keymap.build(),
      config: config.clone(),
      geometry: Geometry::cells(80, 16),
      caps: Default::default(),
      links: vec![link.unwrap()],
      follow_user_config: false,
      view: crate::console::reopen::View {
        select: Some("bravo".to_string()),
        ..Default::default()
      },
    });
    let on_console = async |f: fn(&mut App) -> (usize, Option<String>)| {
      let (tx, rx) = tokio::sync::oneshot::channel();
      let msg = ConsoleMsg::new(move |app| drop(tx.send(f(app))));
      console.app.send(AppMsg::Post(msg)).unwrap();
      rx.await.unwrap()
    };
    let bravo = Some("bravo".to_string());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while on_console(|app| (app.state.tasks.iter().count(), None))
      .await
      .0
      < 2
    {
      assert!(tokio::time::Instant::now() < deadline, "no list came in");
      tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // All in one message, so no list comes in between.
    let shown_again = on_console(|app| {
      let runner = &app.runners[0];
      app.relink(runner.id, runner.link.clone());
      (app.state.tasks.iter().count(), app.selected_remote())
    });
    assert_eq!(shown_again.await, (0, bravo.clone()));
    // Under a group of its own too, and when shown again before its list
    // came in.
    let twice = on_console(|app| {
      app.state.all_projects = true;
      for _ in 0..2 {
        let runner = &app.runners[0];
        app.relink(runner.id, runner.link.clone());
      }
      (app.state.tasks.iter().count(), app.selected_remote())
    });
    assert_eq!(twice.await, (0, bravo));

    pc.send(KernelCommand::Quit);
    tokio::time::timeout(Duration::from_secs(5), kernel)
      .await
      .unwrap()
      .unwrap();
  }

  /// Showing every project puts each one's tasks under a row of its
  /// own, and going back shows the selected one's alone; the selection
  /// stays on its task both ways.
  #[tokio::test]
  async fn all_projects_toggles_and_keeps_the_selection() {
    use crate::{
      command::{Command, execute},
      console::{
        action::Action,
        app::{ConsoleMsg, Setup, Started, start},
        theme::Theme,
      },
      kernel::{
        kernel::Kernel,
        kernel_message::{KernelCommand, Place},
      },
      protocol::TermCaps,
      term::{Color, Geometry},
    };
    const NAMES: [&str; 5] = ["alpha", "xray", "bravo", "runner", "runner-2"];

    let config = Arc::new(Config::make_default());
    let add = |path: &str| Command::Add {
      target: Target::glob(path),
      spec: serde_yaml::from_str("{cmd: [sh, -c, 'true']}").unwrap(),
      place: Place::Keep,
      start: false,
    };
    let mut kernels = Vec::new();
    let mut links = Vec::new();
    let mut contexts = Vec::new();
    for tasks in [&["alpha", "xray"][..], &["bravo"]] {
      let kernel = Kernel::new();
      let pc = kernel.context();
      kernels.push(tokio::spawn(kernel.run()));
      for task in tasks {
        execute(&pc, &config, &add(task)).await.unwrap();
      }
      let ctx =
        crate::dekit::server::ServerCtx::local(pc.clone(), config.clone());
      let link =
        Link::open(None, crate::mprocs::mprocs::local_connector(ctx)).await;
      links.push(link.unwrap());
      contexts.push(pc);
    }
    let second = links.pop().unwrap();
    let caps = TermCaps::default();
    let selected_bg = Theme::resolve(config.tui.theme, caps.background)
      .block
      .selected_bg;
    let Started { app, screen, .. } = start(Setup {
      keymap: config.keymap.build(),
      config: config.clone(),
      geometry: Geometry::cells(80, 16),
      caps,
      links,
      follow_user_config: false,
      view: Default::default(),
    });
    // Each name down the list as drawn, '*' on the selected row.
    let drawn = || {
      let frame = screen.load();
      (1..frame.size.height)
        .filter_map(|row| {
          let text = frame.row_text(row, 0, 30);
          let name = NAMES.into_iter().find(|name| {
            text.split(['│', '─', ' ']).any(|word| word == *name)
          })?;
          let cell = frame.cell(row, 2)?;
          let selected = frame.style(cell).bg == Color::from(selected_bg);
          Some(format!("{name}{}", if selected { "*" } else { "" }))
        })
        .collect::<Vec<_>>()
    };
    let shows = async |want: &[&str]| {
      for _ in 0..200 {
        if drawn() == want {
          return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
      panic!("the list is {:?}, not {want:?}", drawn());
    };
    // No other runner on this machine is looked for.
    let toggle = || {
      AppMsg::Post(ConsoleMsg::new(|app| {
        app.toggle_all_projects();
        if let Some(discovery) = app.discovery.take() {
          discovery.abort();
        }
      }))
    };

    shows(&["alpha*", "xray"]).await;
    app.send(AppMsg::Action(Action::NextTask)).unwrap();
    shows(&["alpha", "xray*"]).await;
    app.send(toggle()).unwrap();
    shows(&["runner", "alpha", "xray*"]).await;
    let show = ConsoleMsg::new(move |app| app.show_runner(second));
    app.send(AppMsg::Post(show)).unwrap();
    shows(&["runner", "alpha", "xray", "runner-2*", "bravo"]).await;
    app.send(AppMsg::Action(Action::NextTask)).unwrap();
    shows(&["runner", "alpha", "xray", "runner-2", "bravo*"]).await;
    app.send(toggle()).unwrap();
    shows(&["bravo*"]).await;

    for (pc, kernel) in contexts.iter().zip(kernels) {
      pc.send(KernelCommand::Quit);
      tokio::time::timeout(Duration::from_secs(5), kernel)
        .await
        .unwrap()
        .unwrap();
    }
  }

  /// The projects are listed by name, whatever order their runners
  /// answer in, and one listed above the selection leaves it be.
  #[tokio::test]
  async fn projects_are_listed_by_name_whichever_answers_first() {
    use crate::{
      command::{Command, execute},
      console::app::{ConsoleMsg, Setup, Started, start},
      kernel::{
        kernel::Kernel,
        kernel_message::{KernelCommand, Place},
      },
      protocol::TermCaps,
      runner::RunnerKind,
      term::Geometry,
    };

    let config = Arc::new(Config::make_default());
    let kernel = Kernel::new();
    let pc = kernel.context();
    let kernel = tokio::spawn(kernel.run());
    let add = Command::Add {
      target: Target::glob("web"),
      spec: serde_yaml::from_str("{cmd: [sh, -c, 'true']}").unwrap(),
      place: Place::Keep,
      start: false,
    };
    execute(&pc, &config, &add).await.unwrap();
    let open = async |root: Option<&str>| {
      let ctx =
        crate::dekit::server::ServerCtx::local(pc.clone(), config.clone());
      let spec = root.map(|root| RunnerSpec {
        kind: RunnerKind::Project,
        root: root.into(),
      });
      let connector = crate::mprocs::mprocs::local_connector(ctx);
      Link::open(spec, connector).await.unwrap()
    };

    // Named "runner", as it has no root.
    let first = open(None).await;
    let Started { app, .. } = start(Setup {
      keymap: config.keymap.build(),
      config: config.clone(),
      geometry: Geometry::cells(80, 16),
      caps: TermCaps::default(),
      links: vec![first],
      follow_user_config: false,
      view: Default::default(),
    });
    // The root of each project down the list, the path selected, and
    // how many of the runners' lists are in, each with one task.
    let listed = async || {
      let (tx, rx) = tokio::sync::oneshot::channel();
      let ask = ConsoleMsg::new(move |app| {
        let tasks = &app.state.tasks;
        let roots = (0..tasks.row_count())
          .filter_map(|row| tasks.row(row))
          .filter(|(path, _)| path.depth() == 1)
          .filter_map(|(path, _)| app.runner_at(path.as_str()))
          .filter_map(|(id, _)| app.runner(id))
          .map(|runner| match runner.link.runner() {
            Some(spec) => spec.root.display().to_string(),
            None => runner.name.clone(),
          })
          .collect::<Vec<_>>();
        let selected = tasks.selected().map(|(path, _)| path.to_string());
        let _ = tx.send((roots, selected, tasks.iter().count()));
      });
      app.send(AppMsg::Post(ask)).unwrap();
      rx.await.unwrap()
    };
    // The same, once as many lists are in.
    let loaded = async |lists: usize| {
      for _ in 0..200 {
        let (roots, selected, count) = listed().await;
        if count == lists {
          return (roots, selected);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
      panic!("{lists} lists did not come in");
    };

    loaded(1).await;
    let toggle = ConsoleMsg::new(|app| {
      app.toggle_all_projects();
      // No other runner on this machine is looked for.
      if let Some(discovery) = app.discovery.take() {
        discovery.abort();
      }
    });
    app.send(AppMsg::Post(toggle)).unwrap();
    for root in ["/none/zulu", "/none/b/app", "/none/Bravo", "/none/a/App"] {
      let link = open(Some(root)).await;
      let show = ConsoleMsg::new(move |app| {
        app.add_runner(link, None);
      });
      app.send(AppMsg::Post(show)).unwrap();
    }

    let (roots, selected) = loaded(5).await;
    assert_eq!(
      roots,
      [
        "/none/a/App",
        "/none/b/app",
        "/none/Bravo",
        "runner",
        "/none/zulu"
      ]
    );
    assert_eq!(selected.as_deref(), Some("runner/web"));

    pc.send(KernelCommand::Quit);
    tokio::time::timeout(Duration::from_secs(5), kernel)
      .await
      .unwrap()
      .unwrap();
  }

  /// The console opens on its first row, a folder or a task, and a
  /// collapsed folder stays collapsed: wherever a folder's entry is.
  #[tokio::test]
  async fn the_console_opens_on_its_first_row() {
    // A path ending in '/' is a collapsed folder; a '*' marks the row
    // selected.
    let issue = ["docker", "ai/web", "tools/", "tools/cache"];
    opens(&issue, &["docker*", "ai", "web", "tools"]).await;
    opens(&["tools/", "tools/cache", "docker"], &["tools*", "docker"]).await;
  }

  /// Checks that a console on a runner listing `entries` in order draws
  /// the names `want` has down its list, '*' on the one selected.
  async fn opens(entries: &[&str], want: &[&str]) {
    use crate::{
      command::{Command, execute},
      console::{
        app::{Setup, Started, start},
        theme::Theme,
      },
      kernel::{
        kernel::Kernel,
        kernel_message::{
          FolderDef, FolderSettings, KernelCommand, Place, Registration,
        },
        task_key::TaskSpaceId,
      },
      protocol::TermCaps,
      term::{Color, Geometry},
    };
    const NAMES: [&str; 5] = ["docker", "ai", "web", "tools", "cache"];

    let kernel = Kernel::new();
    let pc = kernel.context();
    let kernel = tokio::spawn(kernel.run());
    let config = Arc::new(Config::make_default());
    for entry in entries {
      match entry.strip_suffix('/') {
        Some(path) => {
          let folder = Registration::Folder(FolderDef {
            id: pc.alloc_id(),
            space: TaskSpaceId::default_space(),
            path: TaskPath::new(path).unwrap(),
            place: Place::Last,
            settings: FolderSettings {
              collapsed: true,
              origin: None,
            },
          });
          let results = pc.register_tasks(vec![folder]).await.unwrap();
          assert!(results.iter().all(Result::is_ok), "{results:?}");
        }
        None => {
          let add = Command::Add {
            target: Target::glob(entry),
            spec: serde_yaml::from_str("{cmd: [sh, -c, 'true']}").unwrap(),
            place: Place::Keep,
            start: false,
          };
          execute(&pc, &config, &add).await.unwrap();
        }
      }
    }
    let ctx =
      crate::dekit::server::ServerCtx::local(pc.clone(), config.clone());
    let link =
      Link::open(None, crate::mprocs::mprocs::local_connector(ctx)).await;
    let caps = TermCaps::default();
    let selected_bg = Theme::resolve(config.tui.theme, caps.background)
      .block
      .selected_bg;
    let Started { screen, .. } = start(Setup {
      keymap: config.keymap.build(),
      config: config.clone(),
      geometry: Geometry::cells(80, 16),
      caps,
      links: vec![link.unwrap()],
      follow_user_config: false,
      view: Default::default(),
    });
    // Each name down the list as drawn, and whether its row is selected.
    let drawn = || {
      let frame = screen.load();
      (0..frame.size.height)
        .filter_map(|row| {
          let text = frame.row_text(row, 0, 30);
          let name = NAMES.into_iter().find(|name| {
            text.split(['│', ' ', '/', '…']).any(|word| word == *name)
          })?;
          let cell = frame.cell(row, 2)?;
          let selected = frame.style(cell).bg == Color::from(selected_bg);
          Some(format!("{name}{}", if selected { "*" } else { "" }))
        })
        .collect::<Vec<_>>()
    };
    let mut shown = drawn();
    for _ in 0..200 {
      if shown == want {
        break;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
      shown = drawn();
    }
    assert_eq!(shown, want, "listing {entries:?}");
    pc.send(KernelCommand::Quit);
    tokio::time::timeout(Duration::from_secs(5), kernel)
      .await
      .unwrap()
      .unwrap();
  }

  /// The order follows inserts, moves, and removals, so a task whose
  /// neighbour changed is not taken for moved.
  #[test]
  fn order_follows_its_changes() {
    let [a, b, x] = [TaskId(1), TaskId(2), TaskId(3)];
    let mut order = Order::default();
    order.place(a, None);
    order.place(b, Some(a));
    order.place(x, Some(a));
    assert_eq!(order.after(b), Some(Some(x)));
    order.unplace(x);
    assert_eq!(order.after(b), Some(Some(a)));
    // A move to the front: what was first follows it.
    order.place(b, None);
    assert_eq!(order.after(a), Some(Some(b)));
    assert_eq!(order.after(b), Some(None));
  }
  use crate::protocol::rpc::RpcFolder;

  fn listed(id: usize, after: Option<usize>) -> RpcListed {
    RpcListed {
      info: RpcTaskInfo {
        id: TaskId(id),
        path: format!("t{id}"),
        label: None,
        kind: None,
        state: RpcState {
          state: "idle".to_string(),
          exit_code: None,
          signal: None,
          reason: None,
          wanted: false,
          live: false,
        },
        spec: None,
        changes: None,
        base: None,
        origin: None,
        progress: None,
        run: 0,
        last: None,
      },
      after: after.map(TaskId),
    }
  }

  /// Tasks and folders come apart in a `tasks` event; each goes after
  /// the one it is listed after, whatever the order they came in.
  #[test]
  fn a_tasks_event_is_put_in_list_order() {
    let tasks = vec![listed(3, Some(2)), listed(1, None), listed(9, Some(7))];
    let folders = vec![RpcFolder {
      id: TaskId(2),
      path: "f".to_string(),
      after: Some(TaskId(1)),
      collapsed: false,
    }];
    let order: Vec<usize> = in_list_order(tasks, folders)
      .iter()
      .map(|listed| match listed {
        Listed::Task(task) => task.info.id.0,
        Listed::Folder(folder) => folder.id.0,
      })
      .collect();
    // 9 is after what is not listed: last.
    assert_eq!(order, [1, 2, 3, 9]);
  }

  #[test]
  fn a_wire_state_reads_back() {
    let state = |token: &str, code| RpcState {
      state: token.to_string(),
      exit_code: code,
      signal: None,
      reason: None,
      wanted: false,
      live: false,
    };
    assert_eq!(task_state(&state("ready", None)), TaskState::Ready);
    assert_eq!(
      task_state(&state("exited", Some(1))),
      TaskState::Exited(ExitInfo::code(1))
    );
    assert_eq!(task_state(&state("someday", None)), TaskState::Idle);
  }
}
