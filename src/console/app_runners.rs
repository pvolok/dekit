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
  tabs::{Tab, TabId},
  task_tree::{Node, TaskTree},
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ConfigStatus {
  Clean,
  Changed,
  Broken,
}

pub struct Runner {
  pub id: RunnerId,
  pub link: Link,
  /// The runner's dekit version, as it last said.
  pub version: String,
  /// Set once it is gone, until it is let go.
  pub lost: Option<Lost>,
  /// Unique group name for all-projects views.
  pub name: String,
  pub folder: TaskId,
  /// Its list order, kept as the runner says it changes.
  entries: Entries,
  /// Whether its tasks and config agree.
  pub status: ConfigStatus,
  status_dirty: bool,
  status_running: bool,
  /// Its list being followed; aborted when it stops being shown.
  watch: tokio::task::AbortHandle,
  loaded: bool,
}

/// Why a runner is gone, unless it quit.
pub struct Lost(pub Option<String>);

/// The runner's records in list order, keyed by remote ID. A tab adds
/// only the project prefix and its own folds, scroll and selection.
type Entries = indexmap::IndexMap<TaskId, Entry>;

enum Entry {
  Task(Box<TaskView>),
  Folder {
    id: TaskId,
    path: TaskPath,
    collapsed: bool,
  },
}

impl Entry {
  fn id(&self) -> TaskId {
    match self {
      Self::Task(task) => task.id,
      Self::Folder { id, .. } => *id,
    }
  }

  fn path(&self) -> &TaskPath {
    match self {
      Self::Task(task) => &task.path,
      Self::Folder { path, .. } => path,
    }
  }

  fn task(&self) -> Option<&TaskView> {
    match self {
      Self::Task(task) => Some(task),
      _ => None,
    }
  }

  fn show(
    &self,
    tab: &mut Tab,
    runner: &Runner,
    after: Option<TaskId>,
    new: bool,
    moved: bool,
  ) {
    let prefix = runner.prefix(tab);
    let Some(path) = list_path(prefix, self.path().as_str()) else {
      return;
    };
    let after =
      after.or_else(|| tab.project.is_none().then_some(runner.folder));
    if moved {
      tab.tasks.move_task(self.id(), path.clone(), after);
    }
    match self {
      Self::Task(task) => {
        let mut view = (**task).clone();
        view.path = Arc::new(path);
        if new {
          tab.tasks.add(view, after);
        } else {
          tab.tasks.update(view.id, |old| *old = view);
        }
      }
      Self::Folder { id, collapsed, .. } if new => {
        tab.tasks.add_folder(*id, path, after, *collapsed);
      }
      _ => (),
    }
  }
}

fn predecessor(entries: &Entries, id: TaskId) -> Option<TaskId> {
  let index = entries.get_index_of(&id)?.checked_sub(1)?;
  entries.get_index(index).map(|(&id, _)| id)
}

fn place(
  entries: &mut Entries,
  id: TaskId,
  after: Option<TaskId>,
  entry: Entry,
) {
  entries.shift_remove(&id);
  let at = after
    .and_then(|id| entries.get_index_of(&id))
    .map_or(0, |i| i + 1);
  entries.insert(id, entry);
  entries.move_index(entries.len() - 1, at);
}

impl Drop for Runner {
  fn drop(&mut self) {
    self.watch.abort();
  }
}

impl Runner {
  pub fn prefix(&self, tab: &Tab) -> &str {
    if tab.project.is_none() {
      &self.name
    } else {
      ""
    }
  }

  fn list(&self, tab: &mut Tab) {
    let mut after = None;
    for entry in self.entries.values() {
      entry.show(tab, self, after, true, false);
      after = Some(entry.id());
    }
  }

  fn seed(&self, tab: &mut Tab) {
    if tab.project.is_some() {
      tab.tasks.seed("");
    } else {
      tab.tasks.seed(&format!("{}/", self.name));
    }
  }

  fn unlist(&self, tab: &mut Tab) {
    for entry in self.entries.values() {
      tab.tasks.remove(entry.id());
    }
  }
}

impl Tab {
  pub fn focused<'a>(&self, runners: &'a [Runner]) -> Option<&'a Runner> {
    if let Some(id) = self.project {
      return runners.iter().find(|r| r.id == id);
    }
    let name = self
      .tasks
      .selected()
      .map(|(path, _)| path.as_str().split('/').next().unwrap());
    runners
      .iter()
      .find(|r| Some(r.name.as_str()) == name)
      .or(runners.first())
  }

  pub fn populate(
    &mut self,
    runners: &[Runner],
    focus: RunnerId,
    selected: Option<String>,
  ) {
    self.tasks = TaskTree::new();
    self.rediscover = None;
    self.select = selected.map(|path| (focus, path));
    let mut after = None;
    for runner in runners {
      if !self.shows(runner.id) {
        continue;
      }
      let focused = runner.id == focus;
      if self.project.is_none()
        && let Ok(path) = TaskPath::new(runner.name.as_str())
      {
        self.tasks.add_folder(runner.folder, path, after, !focused);
        after = Some(runner.folder);
        if focused {
          self.tasks.select_path(&runner.name);
        }
      }
      runner.list(self);
      if focused && runner.loaded {
        self.apply_selection(runner);
      }
    }
  }

  fn apply_selection(&mut self, runner: &Runner) {
    if self.select.as_ref().is_some_and(|(id, _)| *id == runner.id)
      && let Some((_, remote)) = self.select.take()
      && let Some(path) = list_path(runner.prefix(self), &remote)
    {
      self.tasks.select_path(path.as_str());
    }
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

  /// One watch per runner. Every all-projects view receives the same
  /// folder, even when the new runner was opened in another tab.
  pub(super) fn add_runner(&mut self, link: Link) -> RunnerId {
    self.next_runner += 1;
    let id = RunnerId(self.next_runner);
    let key = list_key(&link);
    let at = self.runners.partition_point(|r| list_key(&r.link) <= key);
    let name = unique(&base_name(&link), |name| {
      self.runners.iter().any(|r| r.name == name)
    });
    let folder = self.alloc();
    let after = at.checked_sub(1).map(|i| self.runners[i].folder);
    for tab in self.state.tabs.views_mut().filter(|t| t.project.is_none()) {
      if let Ok(path) = TaskPath::new(name.as_str()) {
        tab
          .tasks
          .add_folder(folder, path, after, !self.runners.is_empty());
        if tab
          .rediscover
          .as_ref()
          .is_some_and(|(spec, _)| Some(spec) == link.runner())
          && let Some((_, remote)) = tab.rediscover.take()
        {
          tab.tasks.select_path(&name);
          tab.select = remote.map(|path| (id, path));
        }
      }
    }
    let runner = self.watch_runner(id, link, name, folder);
    self.runners.insert(at, runner);
    id
  }

  fn watch_runner(
    &self,
    id: RunnerId,
    link: Link,
    name: String,
    folder: TaskId,
  ) -> Runner {
    let tx = self.tx.clone();
    let watch = link.watch(move |event| {
      let _ = tx.send(AppMsg::Runner(id, event));
    });
    Runner {
      id,
      version: link.hello().version.clone(),
      link,
      lost: None,
      name,
      folder,
      entries: Entries::default(),
      status: ConfigStatus::Clean,
      status_dirty: true,
      status_running: false,
      watch,
      loaded: false,
    }
  }

  pub(super) fn open_runner(&mut self, link: Link) -> RunnerId {
    if let Some(spec) = link.runner().cloned() {
      tokio::task::spawn_blocking(move || crate::runner::recent::touch(&spec));
    }
    self.add_runner(link)
  }

  #[cfg(test)]
  fn show_runner(&mut self, link: Link) {
    let id = self.open_runner(link);
    self.select_runner(self.state.tab().id, id);
  }

  fn select_runner(&mut self, tab_id: TabId, id: RunnerId) {
    let Some(index) = self.state.tabs.index(tab_id) else {
      return;
    };
    let tab = &mut self.state.tabs.open[index];
    if tab.project.is_none() {
      if let Some(runner) = self.runners.iter().find(|r| r.id == id) {
        tab.rediscover = None;
        tab.select = None;
        tab.tasks.select_path(&runner.name);
        tab.tasks.expand();
      }
    } else if tab.project != Some(id) {
      tab.project = Some(id);
      tab.populate(&self.runners, id, None);
    }
    self.sync_runners();
  }

  /// Replace one connection, retaining each tab's own selection.
  pub(super) fn relink(&mut self, id: RunnerId, link: Link) {
    let Some(at) = self.runners.iter().position(|r| r.id == id) else {
      return;
    };
    self.next_runner += 1;
    let new = RunnerId(self.next_runner);
    let old = &self.runners[at];
    for tab in self.state.tabs.views_mut().filter(|t| t.shows(id)) {
      if let Some((path, _)) = tab.tasks.selected() {
        let remote = if tab.project.is_some() {
          Some(path.as_str())
        } else {
          path.as_str().strip_prefix(&format!("{}/", old.name))
        };
        if let Some(path) = remote {
          tab.select = Some((id, path.to_string()));
        }
      }
      old.seed(tab);
      old.unlist(tab);
      if tab.project == Some(id) {
        tab.project = Some(new);
      }
      if let Some((runner, _)) = &mut tab.select
        && *runner == id
      {
        *runner = new;
      }
    }
    self.runners[at] =
      self.watch_runner(new, link, old.name.clone(), old.folder);
  }

  pub(super) fn drop_runner(&mut self, id: RunnerId) {
    let Some(at) = self.runners.iter().position(|runner| runner.id == id)
    else {
      return;
    };
    let runner = self.runners.remove(at);
    if self.modal_runner == Some(id) {
      self.modal = None;
      self.modal_runner = None;
      self.modal_seq += 1;
    }
    for tab in self.state.tabs.views_mut().filter(|t| t.project.is_none()) {
      runner.unlist(tab);
      tab.tasks.remove(runner.folder);
    }
    self.state.tabs.forget_runner(id);
    self.dirty = true;
  }

  /// Discovery is shared by all tabs that show every project.
  pub(super) fn sync_runners(&mut self) {
    if self.state.tabs.all_projects() {
      if self.discovery.is_none() {
        self.discovery = Some(discover(self.tx.clone()));
      }
    } else {
      if let Some(discovery) = self.discovery.take() {
        discovery.abort();
      }
      let unused: Vec<_> = self
        .runners
        .iter()
        .map(|r| r.id)
        .filter(|&id| !self.state.tabs.retains(id))
        .collect();
      // Remember the view without keeping a watch for each project.
      // A rediscovered runner will have a new local ID.
      if !unused.is_empty()
        && let Some(tab) = self.state.tabs.closed_projects_mut()
      {
        tab.tasks.seed("");
        if tab.rediscover.is_none()
          && let Some(runner) = tab.focused(&self.runners)
          && unused.contains(&runner.id)
          && let Some(spec) = runner.link.runner()
        {
          let remote = tab.select.take().map(|(_, path)| path).or_else(|| {
            let (path, _) = tab.tasks.selected()?;
            path
              .as_str()
              .split_once('/')
              .map(|(_, path)| path.to_string())
          });
          tab.rediscover = Some((spec.clone(), remote));
        }
      }
      for id in unused {
        self.drop_runner(id);
      }
    }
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
    if self.state.tabs.open.is_empty() {
      return self.exit(Ended::Left);
    }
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
      if self.state.tabs.open.is_empty() {
        break;
      }
    }
    if self.runners.is_empty() || self.state.tabs.open.is_empty() {
      let why = last.unwrap_or_else(|| "the runner stopped".into());
      self.exit(Ended::Closed(why));
    }
  }

  /// The runner the selection is in, or the first.
  pub(super) fn focused(&self) -> Option<&Runner> {
    self.state.tab().focused(&self.runners)
  }

  /// The runner a path in the list is in, and the path on it: none for
  /// its group.
  pub(super) fn runner_at(
    &self,
    path: &str,
  ) -> Option<(RunnerId, Option<String>)> {
    if let Some(id) = self.state.tab().project {
      let runner = self.runner(id)?;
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
      .tab()
      .tasks
      .iter()
      .filter(|task| task.runner == runner)
      .filter_map(|task| self.remote_path(task))
      .collect()
  }

  /// The task's path on its runner.
  pub(super) fn remote_path(&self, task: &TaskView) -> Option<String> {
    let runner = self.runner(task.runner)?;
    match self.state.tab().project.is_some() {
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
    if let Some((_, path)) = &self.state.tab().select {
      return Some(path.clone());
    }
    match self.state.tab().tasks.selected()? {
      (_, Node::Task(task)) => self.remote_path(task),
      (path, Node::Group(_)) => self.runner_at(path.as_str())?.1,
    }
  }

  /// The selected task, or every task in the selected group, on its
  /// runner.
  pub(super) fn selected_target(&self) -> Option<(RunnerId, Target)> {
    match self.state.tab().tasks.selected()? {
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

  pub(super) fn runner_event(&mut self, id: RunnerId, event: RunnerEvent) {
    if self.runner(id).is_none() {
      return;
    }
    match event {
      RunnerEvent::Tasks(tasks) => {
        self.replace_tasks(id, tasks.tasks, tasks.folders);
        self.touch_status(id);
      }
      RunnerEvent::Task(listed) => self.upsert(id, Listed::Task(listed)),
      RunnerEvent::Removed(remote) => {
        if let Some(entry) = self
          .runner_mut(id)
          .and_then(|r| r.entries.shift_remove(&remote))
        {
          for tab in self.state.tabs.views_mut().filter(|t| t.shows(id)) {
            tab.tasks.remove(entry.id());
          }
        }
        self.touch_status(id);
      }
      RunnerEvent::Folder(folder) => self.upsert(id, Listed::Folder(folder)),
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
        let progress = ev.progress.map(Into::into);
        self.update_task(id, ev.id, |task| task.progress = progress);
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
    if !self.state.tabs.open.iter().any(|t| t.shows(id)) {
      return;
    }
    let record = self.shared_task(id, remote);
    let task = record.map(|_| (id, remote));
    let kind = record.map(|t| t.kind);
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

  /// Apply a listing once to the runner, then project the change into
  /// each interested view. Only the path and display order vary by view.
  fn upsert(&mut self, id: RunnerId, listed: Listed) {
    let (remote, after) = match &listed {
      Listed::Task(t) => (t.info.id, t.after),
      Listed::Folder(f) => (f.id, f.after),
    };
    let old = self.runner(id).and_then(|r| r.entries.get(&remote));
    let attention = old.and_then(Entry::task).is_some_and(|t| t.attention);
    let local = old.map(Entry::id).unwrap_or_else(|| self.alloc());
    let entry = match listed {
      Listed::Task(listed) => {
        let info = listed.info;
        let Ok(path) = TaskPath::new(info.path.as_str()) else {
          return;
        };
        let moved = is_moved(&info);
        Entry::Task(Box::new(TaskView {
          id: local,
          runner: id,
          remote,
          label: info.label,
          path: Arc::new(path),
          kind: task_kind(info.kind.as_deref()),
          status: task_state(&info.state),
          wanted: info.state.wanted,
          live: info.state.live,
          spec: info.spec.map(Arc::new),
          changes: info.changes.map(Arc::new),
          base: info.base.map(Arc::new),
          moved,
          origin: info.origin,
          attention,
          progress: info.progress.map(Into::into),
        }))
      }
      Listed::Folder(folder) => {
        let Ok(path) = TaskPath::new(folder.path) else {
          return;
        };
        Entry::Folder {
          id: local,
          path,
          collapsed: folder.collapsed,
        }
      }
    };
    let Some(runner) = self.runners.iter_mut().find(|r| r.id == id) else {
      return;
    };
    let old = runner.entries.get(&remote);
    let new = old.is_none();
    let moved = old.is_some_and(|old| {
      old.path() != entry.path()
        || predecessor(&runner.entries, remote) != after
    });
    let redefined = match (old.and_then(Entry::task), entry.task()) {
      (Some(a), Some(b)) => {
        a.spec != b.spec
          || a.changes != b.changes
          || a.base != b.base
          || a.origin != b.origin
          || a.label != b.label
      }
      _ => true,
    };
    runner.status_dirty |= new || moved || redefined;
    let local_after =
      after.and_then(|id| runner.entries.get(&id)).map(Entry::id);
    for tab in self.state.tabs.views_mut().filter(|tab| tab.shows(id)) {
      entry.show(tab, runner, local_after, new, moved);
    }
    if new || moved {
      place(&mut runner.entries, remote, after, entry);
    } else {
      runner.entries.insert(remote, entry);
    }
  }

  /// Update shared screen metadata and group counts in all views.
  pub(super) fn update_task(
    &mut self,
    runner: RunnerId,
    remote: TaskId,
    change: impl Fn(&mut TaskView),
  ) {
    let Some(Entry::Task(task)) = self
      .runner_mut(runner)
      .and_then(|r| r.entries.get_mut(&remote))
    else {
      return;
    };
    change(task);
    let id = task.id;
    for tab in self.state.tabs.views_mut().filter(|tab| tab.shows(runner)) {
      tab.tasks.update(id, &change);
    }
  }

  pub(super) fn shared_task(
    &self,
    runner: RunnerId,
    remote: TaskId,
  ) -> Option<&TaskView> {
    self.runner(runner)?.entries.get(&remote)?.task()
  }

  fn replace_tasks(
    &mut self,
    id: RunnerId,
    tasks: Vec<RpcListed>,
    folders: Vec<crate::protocol::rpc::RpcFolder>,
  ) {
    let Some(runner) = self.runners.iter_mut().find(|r| r.id == id) else {
      return;
    };
    let mut selected = Vec::new();
    for tab in self.state.tabs.views_mut().filter(|t| t.shows(id)) {
      let path = tab.tasks.selected().map(|(p, _)| p.to_string());
      selected.push(path);
      runner.seed(tab);
      runner.unlist(tab);
    }
    let old = std::mem::take(&mut runner.entries);
    runner.loaded = true;
    for listed in in_list_order(tasks, folders) {
      self.upsert(id, listed);
    }
    for (remote, entry) in old {
      if entry.task().is_some_and(|t| t.attention) {
        self.update_task(id, remote, |t| t.attention = true);
      }
    }
    let runner = self.runners.iter().find(|r| r.id == id).unwrap();
    for (tab, selected) in self
      .state
      .tabs
      .views_mut()
      .filter(|t| t.shows(id))
      .zip(selected)
    {
      if let Some(path) = selected {
        tab.tasks.select_path(&path);
      }
      tab.apply_selection(runner);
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

  fn status_in(&mut self, id: RunnerId, status: ConfigStatus) {
    if let Some(runner) = self.runner_mut(id) {
      runner.status = status;
      runner.status_running = false;
    }
    self.dirty = true;
  }

  /// Shows every running project, or goes back to the one the selection
  /// is in. The selection stays on what it was on.
  pub(super) fn toggle_all_projects(&mut self) {
    let Some(focused) = self.focused() else {
      return;
    };
    let id = focused.id;
    let select = self.selected_remote();
    let tab = self.state.tab_mut();
    tab.project = tab.project.is_none().then_some(id);
    tab.populate(&self.runners, id, select);
    self.sync_runners();
  }

  /// Shows the runner at `root`: its group, when it is shown already;
  /// otherwise it is connected to, started if it is not running, and
  /// shown in place of the one shown unless the list shows every runner.
  pub(super) fn switch_runner(&mut self, kind: &str, root: &str) {
    let Some(kind) = crate::runner::RunnerKind::from_name(kind) else {
      return self.toast(format!("No runner kind '{kind}'."), true);
    };
    // A later choice in the same tab replaces an outstanding one.
    for waiting in self.connecting.values_mut() {
      waiting.remove(&self.state.tab().id);
    }
    let spec = match RunnerSpec::exact(kind, std::path::Path::new(root)) {
      Ok(spec) => spec,
      Err(err) => return self.toast(format!("{err:#}"), true),
    };
    match self.shown(&spec) {
      Some(id) => self.select_runner(self.state.tab().id, id),
      None => self.connect(spec, true),
    }
  }

  /// Connects to a runner off the loop, and shows it once it answers;
  /// with `focus`, selects it then, starting it when it is not running.
  fn connect(&mut self, spec: RunnerSpec, focus: bool) {
    let first = !self.connecting.contains_key(&spec);
    let pending = self.connecting.entry(spec.clone()).or_default();
    if focus {
      pending.insert(self.state.tab().id);
    }
    if !first {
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
        let mut pending = app.connecting.remove(&spec).unwrap_or_default();
        pending.retain(|id| app.state.tabs.index(*id).is_some());
        match opened {
          Ok(link) if !pending.is_empty() => {
            let id = app.open_runner(link);
            for tab in pending {
              app.select_runner(tab, id);
            }
          }
          Ok(link) => {
            if app.state.tabs.all_projects() {
              app.add_runner(link);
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
    if !self.state.tabs.all_projects() {
      return;
    }
    for tab in &mut self.state.tabs.open {
      if tab
        .rediscover
        .as_ref()
        .is_some_and(|(spec, _)| !running.contains(spec))
      {
        tab.rediscover = None;
      }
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

/// A single mark covers both changes on disk and edits to the tasks.
async fn status(link: &Link) -> ConfigStatus {
  match config_changes(link).await {
    Ok((plan, diff)) if change_counts(&plan, &diff) == (0, 0) => {
      ConfigStatus::Clean
    }
    Ok(_) => ConfigStatus::Changed,
    Err(err) if is_code(&err, codes::BAD_CONFIG) => ConfigStatus::Broken,
    Err(err) => {
      log::debug!("no config status: {err:#}");
      ConfigStatus::Clean
    }
  }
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
    let Started { app, mut host, .. } = start(Setup {
      keymap: config.keymap.build(),
      config: config.clone(),
      geometry: Geometry::cells(80, 16),
      caps: Default::default(),
      links: vec![link.unwrap()],
      follow_user_config: false,
      view: Default::default(),
    });
    // A second view on the same runner must not duplicate event bindings.
    app.send(AppMsg::Action(Action::CopyTab)).unwrap();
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

    assert!(told(1, Duration::from_millis(100)).await.is_empty());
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
    while on_console(|app| (app.state.tab().tasks.iter().count(), None))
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
      (app.state.tab().tasks.iter().count(), app.selected_remote())
    });
    assert_eq!(shown_again.await, (0, bravo.clone()));
    // Under a group of its own too, and when shown again before its list
    // came in.
    let twice = on_console(|app| {
      app.toggle_all_projects();
      if let Some(discovery) = app.discovery.take() {
        discovery.abort();
      }
      for _ in 0..2 {
        let runner = &app.runners[0];
        app.relink(runner.id, runner.link.clone());
      }
      (app.state.tab().tasks.iter().count(), app.selected_remote())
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
        let tasks = &app.state.tab().tasks;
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
        app.add_runner(link);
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

    // Keep only "runner" open. The closed projects view should hold
    // neither discovery nor a subscription to any other runner.
    let (tx, rx) = tokio::sync::oneshot::channel();
    let close = ConsoleMsg::new(move |app| {
      app.tab_action(Action::NewTab);
      app.tab_action(Action::PrevTab);
      app.state.tab_mut().tasks.select_path("zulu/web");
      app.tab_action(Action::CloseTab);
      let _ = tx.send((app.runners.len(), app.discovery.is_none()));
    });
    app.send(AppMsg::Post(close)).unwrap();
    assert_eq!(rx.await.unwrap(), (1, true));

    // Undo and simulate rediscovery with a fresh connection.
    let zulu = open(Some("/none/zulu")).await;
    let restore = ConsoleMsg::new(move |app| {
      app.tab_action(Action::RestoreTab);
      app.discovery.take().unwrap().abort();
      app.add_runner(zulu);
    });
    app.send(AppMsg::Post(restore)).unwrap();
    let (roots, selected) = loaded(2).await;
    assert_eq!(roots, ["runner", "/none/zulu"]);
    assert_eq!(selected.as_deref(), Some("zulu/web"));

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
    let mut order = Entries::default();
    let item = |id| Entry::Folder {
      id,
      path: TaskPath::new("x").unwrap(),
      collapsed: false,
    };
    place(&mut order, a, None, item(a));
    place(&mut order, b, Some(a), item(b));
    place(&mut order, x, Some(a), item(x));
    assert_eq!(predecessor(&order, b), Some(x));
    order.shift_remove(&x);
    assert_eq!(predecessor(&order, b), Some(a));
    // A move to the front: what was first follows it.
    place(&mut order, b, None, item(b));
    assert_eq!(predecessor(&order, a), Some(b));
    assert_eq!(predecessor(&order, b), None);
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
