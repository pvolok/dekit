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
  link::{Link, RunnerEvent, is_code},
  modal::reload::change_counts,
  reopen::{Spot, TabView},
  state::Scope,
  tabs::{Listing, Tab, TabId},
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
  /// The user asked it to quit, and the console with it.
  pub quitting: bool,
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
    if !new && !moved {
      if let Self::Task(task) = self {
        tab.tasks.replace_data(task.id, &task.data);
      }
      return;
    }
    let prefix = runner.prefix(tab);
    let Some(path) = list_path(prefix, self.path().as_str()) else {
      return;
    };
    let after = after.or_else(|| tab.all_projects().then_some(runner.folder));
    if moved {
      tab.tasks.move_task(self.id(), path.clone(), after);
    }
    match self {
      Self::Task(task) => {
        if new {
          let mut view = (**task).clone();
          view.path = Arc::new(path);
          tab.tasks.add(view, after);
        } else {
          tab.tasks.replace_data(task.id, &task.data);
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
  /// Its tasks, with the paths it has them at.
  pub fn tasks(&self) -> impl Iterator<Item = &TaskView> {
    self.entries.values().filter_map(Entry::task)
  }

  pub fn prefix(&self, tab: &Tab) -> &str {
    if tab.all_projects() { &self.name } else { "" }
  }

  fn list(&self, tab: &mut Tab) {
    let mut after = None;
    for entry in self.entries.values() {
      entry.show(tab, self, after, true, false);
      after = Some(entry.id());
    }
  }

  /// Takes its tasks off the list for a new one to come: the groups and
  /// the selection will be as they are now.
  fn relist(&self, tab: &mut Tab) {
    let target = tab.tasks.target().cloned();
    if tab.all_projects() {
      tab.tasks.seed(&format!("{}/", self.name));
    } else {
      tab.tasks.seed("");
    }
    self.unlist(tab);
    if let Some(path) = target {
      tab.tasks.select_path(path.as_str());
    }
  }

  fn unlist(&self, tab: &mut Tab) {
    for entry in self.entries.values() {
      tab.tasks.remove(entry.id());
    }
  }
}

impl Tab {
  /// The path on the runner, including one waiting for its list.
  pub(super) fn selected_remote(&self) -> Option<String> {
    let path = self.tasks.target()?.as_str();
    if self.all_projects() {
      path.split_once('/').map(|(_, remote)| remote.to_owned())
    } else {
      Some(path.to_owned())
    }
  }

  /// Selects a path of the project `name`, which the tab shows, or the
  /// project's own row.
  fn go_to(&mut self, name: &str, remote: Option<&str>) {
    let prefix = if self.all_projects() { name } else { "" };
    match remote.and_then(|remote| list_path(prefix, remote)) {
      Some(path) => self.tasks.select_path(path.as_str()),
      None if prefix.is_empty() => (),
      None => self.tasks.select_path(prefix),
    }
  }

  /// Where it is, to get back to. None without a project, or with one
  /// that is gone.
  fn spot(&self, runners: &[Runner]) -> Option<Spot> {
    if let Some(spot) = &self.waiting {
      return Some(spot.clone());
    }
    let focused = self.focused(runners)?;
    let (runner, select) = if focused.lost.is_none() {
      (focused, self.selected_remote())
    } else if self.all_projects() {
      (runners.iter().find(|r| r.lost.is_none())?, None)
    } else {
      return None;
    };
    let runner = runner.link.runner()?.clone();
    Some(Spot { runner, select })
  }

  /// What another console needs to show it. None when its project is gone.
  pub(super) fn view(&self, runners: &[Runner]) -> Option<TabView> {
    let at = self.spot(runners);
    let gone = at.is_none() && self.project().is_some();
    (!gone).then(|| TabView {
      all_projects: self.all_projects(),
      at,
    })
  }

  pub fn focused<'a>(&self, runners: &'a [Runner]) -> Option<&'a Runner> {
    match self.listing {
      Listing::One(id) => return runners.iter().find(|r| r.id == id),
      Listing::Empty => return None,
      Listing::All if self.waiting.is_some() => return None,
      Listing::All => (),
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
    focus: Option<RunnerId>,
    selected: Option<String>,
  ) {
    self.tasks = TaskTree::new();
    self.waiting = None;
    let mut after = None;
    for runner in runners {
      if !self.shows(runner.id) {
        continue;
      }
      let focused = Some(runner.id) == focus;
      if self.all_projects()
        && let Ok(path) = TaskPath::new(runner.name.as_str())
      {
        self.tasks.add_folder(runner.folder, path, after, !focused);
        after = Some(runner.folder);
      }
      runner.list(self);
      if focused {
        self.go_to(&runner.name, selected.as_deref());
        if runner.loaded {
          self.tasks.settle(runner.prefix(self));
        }
      }
    }
  }
}

impl App {
  pub(super) fn runner(&self, id: RunnerId) -> Option<&Runner> {
    self.runners.iter().find(|runner| runner.id == id)
  }

  pub(super) fn runner_mut(&mut self, id: RunnerId) -> Option<&mut Runner> {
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
    for tab in self.state.tabs.views_mut() {
      let restoring = link.runner().is_some_and(|spec| tab.waits_for(spec));
      if tab.all_projects()
        && let Ok(path) = TaskPath::new(name.as_str())
      {
        tab.tasks.add_folder(
          folder,
          path,
          after,
          !restoring && !self.runners.is_empty(),
        );
      }
      if restoring && let Some(spot) = tab.waiting.take() {
        if !tab.all_projects() {
          tab.listing = Listing::One(id);
        }
        tab.go_to(&name, spot.select.as_deref());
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
      quitting: false,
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

  /// Shows a runner in the active tab.
  pub(super) fn show_runner(&mut self, link: Link) {
    let id = self.open_runner(link);
    self.select_runner(self.state.tab().id, id);
  }

  fn select_runner(&mut self, tab_id: TabId, id: RunnerId) {
    let before = self.focused().map(|r| r.id);
    let Some(tab) = self.state.tabs.get_mut(tab_id) else {
      return;
    };
    if tab.all_projects() {
      if let Some(runner) = self.runners.iter().find(|r| r.id == id) {
        tab.waiting = None;
        tab.go_to(&runner.name, None);
        tab.tasks.expand();
      }
    } else if tab.project() != Some(id) {
      tab.listing = Listing::One(id);
      tab.populate(&self.runners, Some(id), None);
    }
    if self.focused().map(|r| r.id) != before {
      self.focus_changed(None);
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
      old.relist(tab);
      if tab.project() == Some(id) {
        tab.listing = Listing::One(new);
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
    let lost_focus = self.focused().is_some_and(|r| r.id == id);
    let in_dialog = self.modal.is_some() && self.modal_runner == Some(id);
    let runner = self.runners.remove(at);
    for tab in self.state.tabs.views_mut().filter(|t| t.all_projects()) {
      tab.tasks.settle(&runner.name);
      runner.unlist(tab);
      tab.tasks.remove(runner.folder);
    }
    self.state.tabs.forget_runner(id);
    if self.runners.is_empty() {
      // No terminal is left to be in, and the way on is from the list.
      for tab in self.state.tabs.views_mut() {
        tab.scope = Scope::Tasks;
      }
    }
    self.project_lost(&runner.name, lost_focus || in_dialog);
    self.dirty = true;
  }

  /// Losing the last other tab also changes where keystrokes go:
  /// move mode can no longer consume them.
  fn project_lost(&mut self, name: &str, lost_focus: bool) {
    let tabs = &self.state.tabs;
    if lost_focus || tabs.moving() && tabs.open().len() == 1 {
      self.focus_changed(Some(name));
    }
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
        if let Some(runner) = tab.focused(&self.runners)
          && unused.contains(&runner.id)
        {
          tab.waiting = tab.spot(&self.runners);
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

  /// Stops showing the runners that are gone. The console goes on without
  /// any, unless quitting is what the user asked for. In an update a runner
  /// can be gone only for the time being.
  pub(super) fn let_go(&mut self) {
    if self.is_updating() {
      return;
    }
    while let Some(runner) = self.runners.iter_mut().find(|r| r.lost.is_some())
    {
      let id = runner.id;
      let why = runner.lost.take().and_then(|Lost(why)| why);
      let name = runner.link.runner().map(runner_name);
      if runner.quitting {
        return self.exit(Ended::Left);
      }
      let Some(name) = name else {
        // `dekit mprocs`: its tasks were in this process.
        let why = why.unwrap_or_else(|| "the runner stopped".into());
        return self.exit(Ended::Closed(why));
      };
      self.drop_runner(id);
      match &why {
        Some(why) => self.toast(format!("Lost {name}: {why}"), true),
        None => self.toast(format!("{name} stopped."), false),
      }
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
    if !self.state.tab().all_projects() {
      let runner = self.runner(self.state.tab().project()?)?;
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
    let tasks = self.runner(runner).into_iter().flat_map(Runner::tasks);
    tasks.map(|task| task.path.to_string()).collect()
  }

  /// The task's path on its runner.
  pub(super) fn remote_path(&self, task: &TaskView) -> Option<String> {
    let runner = self.runner(task.runner)?;
    match self.state.tab().all_projects() {
      false => Some(task.path.to_string()),
      true => task
        .path
        .as_str()
        .strip_prefix(&format!("{}/", runner.name))
        .map(str::to_string),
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
          // Another dekit took it over, which was not asked.
          runner.quitting = false;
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
    if !self.state.tabs.open().iter().any(|t| t.shows(id)) {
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
          path: Arc::new(path),
          data: Arc::new(crate::console::task_view::TaskData {
            id: local,
            runner: id,
            remote,
            label: info.label,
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
          }),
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
    change: impl FnOnce(&mut crate::console::task_view::TaskData),
  ) {
    let Some(Entry::Task(task)) = self
      .runner_mut(runner)
      .and_then(|r| r.entries.get_mut(&remote))
    else {
      return;
    };
    change(Arc::make_mut(&mut task.data));
    let id = task.id;
    let data = task.data.clone();
    for tab in self.state.tabs.views_mut().filter(|tab| tab.shows(runner)) {
      tab.tasks.replace_data(id, &data);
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
    for tab in self.state.tabs.views_mut().filter(|t| t.shows(id)) {
      runner.relist(tab);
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
    for tab in self.state.tabs.views_mut().filter(|t| t.shows(id)) {
      tab.tasks.settle(runner.prefix(tab));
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
    let focus = self.focused().map(|runner| runner.id);
    let select = self.state.tab().selected_remote();
    let tab = self.state.tab_mut();
    tab.listing = match (tab.all_projects(), focus) {
      (false, _) => Listing::All,
      (true, Some(id)) => Listing::One(id),
      (true, None) => Listing::Empty,
    };
    tab.populate(&self.runners, focus, select);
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
    self.reach(self.state.tab().id, spec, true);
  }

  /// Shows a runner in a tab: the one connected to, or else once it is.
  fn reach(&mut self, tab: TabId, spec: RunnerSpec, picked: bool) {
    match self.shown(&spec) {
      Some(id) => self.select_runner(tab, id),
      None => self.connect(spec, picked),
    }
  }

  /// Restore each distinct project in the background. `connect` also
  /// coalesces these requests with discovery and project switches.
  pub(super) fn resume_connections(&mut self) {
    let waiting: Vec<_> = self
      .state
      .tabs
      .open()
      .iter()
      .filter_map(|tab| Some((tab.id, tab.waiting.as_ref()?.runner.clone())))
      .collect();
    for (tab, spec) in waiting {
      self.reach(tab, spec, false);
    }
  }

  /// Connects to a runner off the loop, and shows it once it answers;
  /// picked for the active tab, in that tab, starting it when it is not
  /// running.
  fn connect(&mut self, spec: RunnerSpec, picked: bool) {
    let first = !self.connecting.contains_key(&spec);
    let tabs = self.connecting.entry(spec.clone()).or_default();
    if picked {
      tabs.insert(self.state.tab().id);
      self.toast(format!("Opening {}…", runner_name(&spec)), false);
    }
    if first {
      self.dial(spec, picked);
    }
  }

  fn dial(&self, spec: RunnerSpec, start: bool) {
    self.spawn(async move {
      let opened = Link::to_runner(spec.clone(), start).await;
      move |app: &mut App| app.dialed(spec, start, opened)
    });
  }

  /// What is made of it depends on who wants the runner by now, not on
  /// what it was connected to for.
  fn dialed(
    &mut self,
    spec: RunnerSpec,
    started: bool,
    opened: anyhow::Result<Link>,
  ) {
    let mut picked = self.connecting.remove(&spec).unwrap_or_default();
    picked.retain(|id| self.state.tabs.index(*id).is_some());
    let restoring = self
      .state
      .tabs
      .open()
      .iter()
      .any(|tab| tab.waits_for(&spec));
    match opened {
      Ok(link) if !picked.is_empty() => {
        let id = self.open_runner(link);
        for tab in picked {
          self.select_runner(tab, id);
        }
      }
      Ok(link) => {
        if restoring || self.state.tabs.all_projects() {
          self.add_runner(link);
        }
      }
      Err(_) if !picked.is_empty() && !started => {
        self.connecting.insert(spec.clone(), picked);
        self.dial(spec, true);
      }
      Err(err) => {
        self.connection_failed(&spec);
        if restoring || !picked.is_empty() {
          self.toast(format!("{}: {err:#}", runner_name(&spec)), true);
        } else {
          log::debug!("not showing {}: {err:#}", spec.root.display());
        }
        self.failed.insert(spec, Instant::now());
      }
    }
  }

  fn connection_failed(&mut self, spec: &RunnerSpec) {
    // A projects tab survives, but its selection now targets another runner.
    let lost_focus = self.state.tab().waits_for(spec);
    self.state.tabs.unavailable(spec);
    self.project_lost(&runner_name(spec), lost_focus);
  }

  /// The runners found running: each one not shown yet is shown.
  pub(super) fn found(&mut self, running: Vec<RunnerSpec>) {
    if !self.state.tabs.all_projects() {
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
  use crate::console::{
    app::Open, modal::config_error::ConfigErrorModal, reopen::Reopen,
  };

  #[tokio::test]
  async fn a_failed_projects_restore_cannot_redirect_a_shortcut() {
    use crate::{
      console::app::{ConsoleMsg, Setup, start},
      kernel::{kernel::Kernel, kernel_message::KernelCommand},
      term::{
        Geometry,
        key::{Key, KeyCode},
      },
    };

    let kernel = Kernel::new();
    let pc = kernel.context();
    let kernel = tokio::spawn(kernel.run());
    let config = Arc::new(Config::make_default());
    let ctx =
      crate::dekit::server::ServerCtx::local(pc.clone(), config.clone());
    let link = Link::open(None, crate::mprocs::mprocs::local_connector(ctx))
      .await
      .unwrap();
    let started = start(Setup {
      keymap: config.keymap.build(),
      config,
      geometry: Geometry::cells(80, 16),
      caps: Default::default(),
      open: Open::Runner(link),
      follow_user_config: false,
    });
    let (tx, rx) = tokio::sync::oneshot::channel();
    let check = ConsoleMsg::new(move |app| {
      let spec = RunnerSpec {
        kind: crate::runner::RunnerKind::Project,
        root: "/slow".into(),
      };
      let survivor = app.runners[0].id;
      app.tab_action(Action::CopyTab);
      app.toggle_all_projects();
      app.discovery.take().unwrap().abort();
      app.state.tab_mut().waiting = Some(Spot {
        runner: spec.clone(),
        select: Some("web".into()),
      });
      app.handle_key(Key::parse("<C-a>").unwrap());
      app.handle_key(KeyCode::Char('t').into());
      assert!(app.state.pending.is_active());
      app.connection_failed(&spec);
      assert_eq!(app.focused().unwrap().id, survivor);
      assert!(!app.state.pending.is_active());
      app.handle_key(KeyCode::Char('x').into());
      assert!(app.modal.is_some());
      app.handle_key(KeyCode::Esc.into());
      assert!(app.modal.is_none());
      let _ = tx.send(());
    });
    started.app.send(AppMsg::Post(check)).unwrap();
    rx.await.unwrap();
    pc.send(KernelCommand::Quit);
    kernel.await.unwrap();
  }

  /// Runs `check` on a console that started with no runner, given links
  /// to a runner of no project, and of `/none/a` and `/none/b`.
  async fn on_an_empty_console(
    check: impl FnOnce(&mut App, [Link; 3]) + Send + 'static,
  ) {
    use crate::{
      console::app::{ConsoleMsg, Setup, start},
      kernel::{kernel::Kernel, kernel_message::KernelCommand},
      term::Geometry,
    };

    let kernel = Kernel::new();
    let pc = kernel.context();
    let kernel = tokio::spawn(kernel.run());
    let config = Arc::new(Config::make_default());
    let open = async |root: Option<&str>| {
      let ctx =
        crate::dekit::server::ServerCtx::local(pc.clone(), config.clone());
      let spec = root.map(|root| RunnerSpec {
        kind: crate::runner::RunnerKind::Project,
        root: root.into(),
      });
      let connector = crate::mprocs::mprocs::local_connector(ctx);
      Link::open(spec, connector).await.unwrap()
    };
    let links = [
      open(None).await,
      open(Some("/none/a")).await,
      open(Some("/none/b")).await,
    ];
    let started = start(Setup {
      keymap: config.keymap.build(),
      config: config.clone(),
      geometry: Geometry::cells(80, 16),
      caps: Default::default(),
      open: Open::Tabs(Reopen::default()),
      follow_user_config: false,
    });
    let (tx, rx) = tokio::sync::oneshot::channel();
    let check = ConsoleMsg::new(move |app| {
      check(app, links);
      let _ = tx.send(());
    });
    started.app.send(AppMsg::Post(check)).unwrap();
    rx.await.expect("the check failed");
    pc.send(KernelCommand::Quit);
    kernel.await.unwrap();
  }

  fn press(app: &mut App, keys: &str) {
    for key in keys.chars() {
      app.handle_key(crate::term::key::KeyCode::Char(key).into());
    }
  }

  fn press_esc(app: &mut App) {
    app.handle_key(crate::term::key::KeyCode::Esc.into());
  }

  fn drawn(app: &mut App) -> String {
    app.render();
    let frame = app.handle.load();
    (0..frame.size.height)
      .map(|row| frame.row_text(row, 0, frame.size.width) + "\n")
      .collect()
  }

  /// Opens `link` in the active tab, as picking its project does.
  fn show(app: &mut App, link: Link) -> RunnerId {
    let id = app.add_runner(link);
    app.select_runner(app.state.tab().id, id);
    id
  }

  fn lose(app: &mut App, id: RunnerId) {
    app.runner_mut(id).unwrap().lost = Some(Lost(None));
    app.let_go();
  }

  #[tokio::test]
  async fn a_console_goes_on_without_runners() {
    on_an_empty_console(|app, [_, a, b]| {
      // Its first picture waited for nothing.
      let text = app.handle.load().row_text(3, 0, 80);
      assert!(text.contains("No project is open."), "{text}");
      assert!(!app.is_mprocs());
      for action in [
        Action::ShowAddTask,
        Action::ShowReload,
        Action::ShowSave,
        Action::ShowTaskMenu,
        Action::ShowMainMenu,
        Action::RestartAll,
        Action::CopyTab,
        Action::NewTab,
        Action::CloseTab,
      ] {
        app.handle_action(action);
        app.modal = None;
        drawn(app);
      }
      assert!(!app.stop && app.state.tabs.open().len() == 1);

      let a = show(app, a);
      app.handle_action(Action::CopyTab);
      app.handle_action(Action::Zoom);
      lose(app, a);
      assert!(!app.stop && app.runners.is_empty());
      assert_eq!(app.state.tabs.open().len(), 1);
      assert!(drawn(app).contains("Press Esc to continue."));
      press_esc(app);
      assert!(app.modal.is_none());
      assert!(drawn(app).contains("No project is open."));
      // The keys are those of the list again, and another can be opened.
      assert_eq!(app.state.tab().scope, Scope::Tasks);
      let b = show(app, b);
      assert_eq!(app.focused().unwrap().id, b);

      // Every project, of which there is none.
      app.toggle_all_projects();
      app.discovery.take().unwrap().abort();
      lose(app, b);
      press_esc(app);
      assert!(drawn(app).contains("No projects are running."));
      app.toggle_all_projects();
      assert_eq!(app.state.tab().listing, Listing::Empty);
      assert!(!app.stop);
      press(app, "q");
      assert!(app.stop, "there is nothing to ask about");
    })
    .await;
  }

  #[tokio::test]
  async fn a_quit_closes_the_console_whatever_its_tabs_show() {
    on_an_empty_console(|app, [_, a, b]| {
      app.handle_action(Action::CopyTab);
      show(app, a);
      app.handle_action(Action::CopyTab);
      let b = show(app, b);
      // With no project to stop, it asks for the sake of the other tabs.
      app.tab_action(Action::SelectTab { index: 0 });
      for action in [Action::ShowQuit, Action::Quit, Action::Down] {
        app.handle_action(action);
        let text = drawn(app);
        assert!(text.contains("leave everything running"), "{text}");
        assert!(!text.contains("stop this runner"), "{text}");
        press_esc(app);
        assert!(!app.stop && app.modal.is_none());
      }
      app.tab_action(Action::SelectTab { index: 2 });
      app.handle_action(Action::Quit);
      assert!(!app.stop);
      lose(app, b);
      assert!(app.stop);
    })
    .await;
  }

  /// The runner is gone before it answers: the request fails first, then
  /// the watch ends.
  #[tokio::test]
  async fn a_quit_without_an_answer_still_closes_the_console() {
    use crate::{
      console::app::{ConsoleMsg, HostMsg, Setup, start},
      kernel::{kernel::Kernel, kernel_message::KernelCommand},
      term::Geometry,
    };

    let kernel = Kernel::new();
    let pc = kernel.context();
    let kernel = tokio::spawn(kernel.run());
    let config = Arc::new(Config::make_default());
    let ctx =
      crate::dekit::server::ServerCtx::local(pc.clone(), config.clone());
    let spec = RunnerSpec {
      kind: crate::runner::RunnerKind::Project,
      root: "/none/a".into(),
    };
    let connector = crate::mprocs::mprocs::local_connector(ctx);
    let link = Link::open(Some(spec), connector).await.unwrap();
    pc.send(KernelCommand::Quit);
    kernel.await.unwrap();

    let mut started = start(Setup {
      keymap: config.keymap.build(),
      config,
      geometry: Geometry::cells(80, 16),
      caps: Default::default(),
      open: Open::Tabs(Reopen::default()),
      follow_user_config: false,
    });
    let on_console = async |f: fn(&mut App) -> bool| {
      let (tx, rx) = tokio::sync::oneshot::channel();
      let msg = ConsoleMsg::new(move |app| tx.send(f(app)).unwrap());
      started.app.send(AppMsg::Post(msg)).unwrap();
      rx.await.unwrap()
    };
    let quit = ConsoleMsg::new(move |app| {
      let id = show(app, link);
      // It tells of the loss only when the test does.
      app.runner(id).unwrap().watch.abort();
      app.handle_action(Action::Quit);
    });
    started.app.send(AppMsg::Post(quit)).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !on_console(|app| app.state.toast.is_some()).await {
      assert!(tokio::time::Instant::now() < deadline, "the quit went in");
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let lost = ConsoleMsg::new(|app| {
      app.runners[0].lost = Some(Lost(None));
    });
    started.app.send(AppMsg::Post(lost)).unwrap();
    let ended = async {
      loop {
        if let HostMsg::Exit(ended) = started.host.recv().await.unwrap() {
          return ended;
        }
      }
    };
    let ended = tokio::time::timeout(Duration::from_secs(5), ended).await;
    assert!(matches!(ended, Ok(Ended::Left)));
  }

  fn list(app: &mut App, id: RunnerId, tasks: &[usize]) {
    let after = std::iter::once(None).chain(tasks.iter().copied().map(Some));
    let tasks = tasks
      .iter()
      .zip(after)
      .map(|(id, after)| listed(*id, after));
    app.replace_tasks(id, tasks.collect(), Vec::new());
  }

  fn selected(app: &App) -> &str {
    app.state.tab().tasks.selected().unwrap().0.as_str()
  }

  /// What the tab was on is selected once it is listed, unless the user
  /// went elsewhere by then.
  #[tokio::test]
  async fn a_late_list_does_not_take_the_selection_back() {
    on_an_empty_console(|app, [_, a, b]| {
      let moves: [fn(&mut App); 4] = [
        |app| app.handle_action(Action::NextTask),
        |app| app.state.tab_mut().tasks.click(1),
        |app| app.state.tab_mut().tasks.select_row(1),
        |_| (),
      ];
      app.toggle_all_projects();
      app.discovery.take().unwrap().abort();
      let mut a = show(app, a);
      let b = app.add_runner(b);
      list(app, b, &[1]);
      for (index, go) in moves.into_iter().enumerate() {
        list(app, a, &[1, 2]);
        app.state.tab_mut().tasks.select_path("a/t2");
        // Its list is gone for now, and the cursor on its project.
        let link = app.runner(a).unwrap().link.clone();
        app.relink(a, link);
        a = app.runners[0].id;
        assert_eq!(selected(app), "a");
        assert_eq!(app.state.tab().selected_remote().unwrap(), "t2");
        // Another list coming in changes nothing.
        list(app, b, &[1, 3]);
        assert_eq!(app.state.tab().selected_remote().unwrap(), "t2");
        go(app);
        let at = selected(app).to_owned();
        list(app, a, &[1, 2]);
        let want = if index == 3 { "a/t2" } else { &at };
        assert_eq!(selected(app), want);
        assert_eq!(at == "a", index == 3, "{at}");
      }
      // One that is not there any more is not waited for.
      let link = app.runner(a).unwrap().link.clone();
      app.relink(a, link);
      let a = app.runners[0].id;
      list(app, a, &[1]);
      assert_eq!(app.state.tab().selected_remote(), None);
      list(app, a, &[1, 2]);
      assert_eq!(selected(app), "a");
    })
    .await;
  }

  /// A dialog adds to the project it was opened for, and leaves the tasks
  /// of the one the tab went on to alone.
  #[tokio::test]
  async fn a_task_is_selected_only_where_its_project_is_shown() {
    on_an_empty_console(|app, [_, a, b]| {
      let a = show(app, a);
      app.handle_action(Action::CopyTab);
      let first = app.state.tab().id;
      list(app, a, &[1, 2]);
      // Any that stays when the focus moves.
      let err = anyhow::anyhow!("bad");
      let modal = ConfigErrorModal::new(&err, std::path::Path::new("/"));
      app.open_for(a, Box::new(modal));
      let dialog = app.modal_seq;
      let b = app.add_runner(b);
      list(app, b, &[1, 2]);
      app.select_runner(first, b);
      assert!(app.modal_seq == dialog && app.modal.is_some());
      assert_eq!(selected(app), "t1");
      app.issued(dialog, a, Ok(()), Some("t2".into()));
      assert_eq!(selected(app), "t1", "it is the other project's");
      // That closed it.
      assert!(drawn(app).contains("Switched to b."));
      press(app, "x");
      assert!(app.modal.is_some());
      press_esc(app);
      assert!(app.modal.is_none());
      // In the view of every project too, under its own.
      app.toggle_all_projects();
      app.discovery.take().unwrap().abort();
      app.issued(app.modal_seq, a, Ok(()), Some("t2".into()));
      assert_eq!(selected(app), "a/t2");
      // The answer may come before the task does: the selection stays, and
      // not on the project, until it is there.
      app.issued(app.modal_seq, a, Ok(()), Some("t3".into()));
      assert_eq!(selected(app), "a/t2");
      app.upsert(a, Listed::Task(Box::new(listed(3, Some(2)))));
      assert_eq!(selected(app), "a/t3");
    })
    .await;
  }

  /// Another button leaves a drag in the terminal as it is: its release
  /// still has to get there.
  #[tokio::test]
  async fn only_the_left_button_ends_a_left_drag() {
    use crate::term::{
      key::KeyMods,
      mouse::{MouseButton, MouseEvent, MouseEventKind},
    };
    on_an_empty_console(|app, _| {
      let press = Some((app.state.tab().id, 1));
      app.pane_press = press;
      let mut mouse = |kind| {
        app.handle_mouse(MouseEvent {
          kind,
          x: 60,
          y: 8,
          mods: KeyMods::NONE,
        });
        app.pane_press
      };
      assert_eq!(mouse(MouseEventKind::Down(MouseButton::Right)), press);
      assert_eq!(mouse(MouseEventKind::Up(MouseButton::Right)), press);
      assert_eq!(mouse(MouseEventKind::Up(MouseButton::Left)), None);
    })
    .await;
  }

  /// The tab was closed as its project was lost, so it waits for one that
  /// is open.
  #[tokio::test]
  async fn a_restored_tab_uses_the_open_connection() {
    on_an_empty_console(|app, [_, a, _]| {
      let spec = a.runner().unwrap().clone();
      let a = show(app, a);
      app.state.tabs.copy_current();
      app.toggle_all_projects();
      app.discovery.take().unwrap().abort();
      app.state.tab_mut().waiting = Some(Spot {
        runner: spec,
        select: None,
      });
      app.resume_connections();
      app.discovery.take().unwrap().abort();
      assert!(app.connecting.is_empty());
      assert_eq!(app.focused().unwrap().id, a);
    })
    .await;
  }

  /// A connection made in the background is the user's as soon as they
  /// pick the project.
  #[tokio::test]
  async fn a_project_picked_while_it_connects_reports_back() {
    on_an_empty_console(|app, [..]| {
      let spec = RunnerSpec {
        kind: crate::runner::RunnerKind::Project,
        root: "/none/c".into(),
      };
      let text = |app: &App| app.state.toast.as_ref().map(|t| t.text.clone());
      let failed = || Err(anyhow::anyhow!("no answer"));
      app.connecting.insert(spec.clone(), Default::default());
      app.dialed(spec.clone(), false, failed());
      assert_eq!(text(app), None, "nobody asked for it");

      app.connecting.insert(spec.clone(), Default::default());
      app.connect(spec.clone(), true);
      assert_eq!(text(app).unwrap(), "Opening c…");
      app.dialed(spec.clone(), true, failed());
      assert_eq!(text(app).unwrap(), "c: no answer");
      assert!(app.connecting.is_empty());
    })
    .await;
  }

  /// A binding of `tui.on` acts on tasks the active tab does not show.
  #[tokio::test]
  async fn a_name_is_free_on_the_runner_not_in_the_tab() {
    on_an_empty_console(|app, [_, a, b]| {
      let a = show(app, a);
      let mut task = listed(1, None);
      task.info.label = Some("web".into());
      app.upsert(a, Listed::Task(Box::new(task)));
      app.handle_action(Action::CopyTab);
      show(app, b);
      assert!(app.state.tab().tasks.iter().next().is_none());
      assert_ne!(app.unique_label(a, "web", None), "web");
      assert_eq!(app.unique_label(a, "api", None), "api");
      let own = app.shared_task(a, TaskId(1)).unwrap().id;
      assert_eq!(app.unique_label(a, "web", Some(own)), "web");
      assert_ne!(app.unique_path(a, "t1"), "t1");
    })
    .await;
  }

  /// The runner behind every tab is stopped in an update, while another
  /// is still being restarted.
  #[tokio::test]
  async fn an_update_can_stop_the_last_runner_shown() {
    use crate::{
      binary::{Build, FileStamp},
      console::modal::{
        modal::{Modal, ModalResult},
        update::{How, Switch, UpdateEvent, UpdateModal},
      },
      dekit::update::{Found, FoundClient, FoundRunner, Release},
      term::key::KeyCode,
    };
    on_an_empty_console(|app, [_, a, b]| {
      let spec = a.runner().unwrap().clone();
      let next = || {
        let stamp = FileStamp {
          size: 1,
          modified_ms: 0,
        };
        let version = "1.0.0".to_string();
        Ok(Some(Build { version, stamp }))
      };
      let runner = |link: &Link| FoundRunner {
        runner: link.runner().unwrap().clone(),
        version: "0.1.0".into(),
        binary: "/none/dekit".into(),
        next: next(),
      };
      let found = Found {
        runners: vec![runner(&a), runner(&b)],
        client: FoundClient {
          binary: "/none/dekit".into(),
          version: "0.1.0".into(),
          next: next(),
          release: Release::Current,
        },
      };
      let mut dialog = UpdateModal::new();
      dialog.update(UpdateEvent::Found(Ok(found)));
      // Both are on their way.
      let step = dialog.handle_key(&KeyCode::Enter.into());
      assert!(matches!(step, ModalResult::Update(_)));
      let a = show(app, a);
      app.handle_action(Action::CopyTab);
      app.open(Box::new(dialog));
      app.update_modal = app.modal_seq;
      let seq = app.modal_seq;
      app.updating = 2;
      app.runner_mut(a).unwrap().lost = Some(Lost(None));
      let switch = Switch {
        runner: spec,
        binary: "/none/dekit".into(),
        how: How::Stop,
      };
      app.runner_updated(seq, switch, Ok(()), None);
      app.let_go();
      assert!(!app.stop, "left with a restart under way");
      assert!(app.modal_at(seq).is_some() && app.is_updating());
      assert!(app.runners.is_empty());
      drawn(app);

      // The new console has no project open either.
      let reopen = app.to_reopen("Updated".into());
      let empty = TabView {
        all_projects: false,
        at: None,
      };
      assert_eq!((reopen.tabs, reopen.active), (vec![empty], 0));
    })
    .await;
  }

  /// A project that answers late takes the tab over from under whatever
  /// the user went on with.
  #[tokio::test]
  async fn a_late_switch_pauses_what_it_cuts_off() {
    on_an_empty_console(|app, [_, a, b]| {
      let paused = |app: &mut App| {
        let text = drawn(app);
        let paused = text.contains("Press Esc to continue.");
        assert_eq!(paused, text.contains("Switched to "), "{text}");
        paused
      };
      let spare = b.clone();
      show(app, a.clone());
      // Nothing was under way.
      show(app, b);
      assert!(!paused(app));

      // A dialog of the project left, which nothing shows any more.
      press(app, "a");
      assert!(app.modal.is_some());
      let now = show(app, a.clone());
      assert_eq!(app.runners.len(), 1);
      assert!(paused(app));
      press(app, "xq");
      assert!(paused(app));
      press_esc(app);
      assert!(app.modal.is_none());
      assert_eq!(app.focused().unwrap().id, now);

      // A binding half typed.
      app.handle_key(crate::term::key::Key::parse("<C-a>").unwrap());
      press(app, "t");
      assert!(app.state.pending.is_active());
      show(app, spare.clone());
      assert!(paused(app) && !app.state.pending.is_active());
      press_esc(app);

      // A menu acts on whatever is selected.
      press(app, "p");
      show(app, a);
      assert!(paused(app));
      press_esc(app);

      // A dialog of a project that another tab still shows goes on.
      app.handle_action(Action::CopyTab);
      let of = app.focused().unwrap().id;
      press(app, "a");
      let seq = app.modal_seq;
      show(app, spare);
      assert!(app.modal_at(seq).is_some());
      assert_eq!(app.modal_runner, Some(of));
    })
    .await;
  }

  /// `tui.on` can switch tabs at any time.
  #[tokio::test]
  async fn an_update_dialog_outlives_a_switch_of_tabs() {
    use crate::console::modal::update::UpdateModal;
    on_an_empty_console(|app, [_, a, b]| {
      show(app, a);
      app.handle_action(Action::CopyTab);
      show(app, b);
      app.open(Box::new(UpdateModal::new()));
      app.update_modal = app.modal_seq;
      let seq = app.modal_seq;
      app.handle_action(Action::NextTab);
      assert!(app.modal_at(seq).is_some(), "it gets no more replies");
      assert!(app.is_updating());
    })
    .await;
  }

  #[tokio::test]
  async fn the_last_tab_of_mprocs_stays() {
    on_an_empty_console(|app, [own, ..]| {
      let own = show(app, own);
      assert!(app.is_mprocs());
      assert!(!app.offers(&Action::CloseTab));
      app.handle_action(Action::CloseTab);
      assert!(!app.stop);
      app.handle_action(Action::CopyTab);
      assert!(app.offers(&Action::CloseTab));
      app.handle_action(Action::CloseTab);
      assert!(!app.stop && app.state.tabs.open().len() == 1);
      // It goes with its tasks.
      lose(app, own);
      assert!(app.stop);
    })
    .await;
  }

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
    let Started { screen, app, .. } = start(Setup {
      keymap: config.keymap.build(),
      config: config.clone(),
      geometry: Geometry::cells(80, 16),
      caps: Default::default(),
      open: Open::Runner(link.unwrap()),
      follow_user_config: false,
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

    // Both projections point at the same updated record. Browsing in
    // move mode must neither attach the other PTY nor clear its mark.
    let (tx, rx) = tokio::sync::oneshot::channel();
    let check = super::super::edit::ConsoleMsg::new(move |app| {
      app.tab_action(Action::CopyTab);
      app.handle_action(Action::SelectTask { index: 0 });
      app.sync_pane();
      let first = app.state.current_task().unwrap().clone();
      app.tab_action(Action::PrevTab);
      app.handle_action(Action::SelectTask { index: 1 });
      app.handle_action(Action::Zoom);
      app.sync_pane();
      app.update_task(first.runner, first.remote, |task| task.attention = true);
      let data = &app.shared_task(first.runner, first.remote).unwrap().data;
      assert!(app.state.tabs.open().iter().all(|tab| {
        Arc::ptr_eq(&tab.tasks.task(first.id).unwrap().data, data)
      }));
      let geometry = app.pane_geometry();
      let panes = app.panes;
      app.tab_action(Action::MoveTab);
      app.tab_action(Action::NextTab);
      app.sync_pane();
      assert_eq!(app.pane_geometry(), geometry);
      assert_eq!(app.panes, panes);
      assert!(
        app
          .shared_task(first.runner, first.remote)
          .unwrap()
          .attention
      );
      app.render();
      let frame = app.handle.load();
      let title = frame.row_text(0, 0, frame.size.width);
      assert!(
        title.contains("MOVE") && title.contains("renamed !"),
        "{title}"
      );
      app.handle_key(crate::term::key::KeyCode::Enter.into());
      assert!(
        !app
          .shared_task(first.runner, first.remote)
          .unwrap()
          .attention
      );
      let _ = tx.send(());
    });
    app.send(AppMsg::Post(check)).unwrap();
    rx.await.unwrap();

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
      open: Open::Runner(link.unwrap()),
      follow_user_config: false,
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
      open: Open::Runner(links.pop().unwrap()),
      follow_user_config: false,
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
      open: Open::Runner(link.unwrap()),
      follow_user_config: false,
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
      app.state.tab_mut().tasks.select_path("bravo");
      let runner = &app.runners[0];
      app.relink(runner.id, runner.link.clone());
      (
        app.state.tab().tasks.iter().count(),
        app.state.tab().selected_remote(),
      )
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
      (
        app.state.tab().tasks.iter().count(),
        app.state.tab().selected_remote(),
      )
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
      open: Open::Runner(links.pop().unwrap()),
      follow_user_config: false,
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
      open: Open::Runner(first),
      follow_user_config: false,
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
      open: Open::Runner(link.unwrap()),
      follow_user_config: false,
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
