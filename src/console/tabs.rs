//! A tab owns the presentation of a list. Runner connections, task data
//! and the attachment to the visible terminal belong to the console.

use super::{app::RunnerId, state::Scope, task_tree::TaskTree};
use crate::runner::RunnerSpec;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TabId(u64);

#[derive(Clone)]
pub struct Tab {
  pub id: TabId,
  /// None shows all running projects.
  pub project: Option<RunnerId>,
  pub tasks: TaskTree,
  pub scope: Scope,
  /// A selection waiting for a runner's first list.
  pub select: Option<(RunnerId, String)>,
  /// The closed projects view can lose its connection before undo.
  pub rediscover: Option<(RunnerSpec, Option<String>)>,
}

impl Tab {
  fn new(id: TabId, project: Option<RunnerId>) -> Self {
    Self {
      id,
      project,
      tasks: TaskTree::new(),
      scope: Scope::Tasks,
      select: None,
      rediscover: None,
    }
  }

  pub fn shows(&self, runner: RunnerId) -> bool {
    self.project.is_none_or(|id| id == runner)
  }
}

pub struct Tabs {
  pub open: Vec<Tab>,
  pub active: usize,
  pub moving: bool,
  previous: Option<TabId>,
  closed: Option<(usize, Tab)>,
  next: u64,
}

impl Tabs {
  pub fn new(project: Option<RunnerId>) -> Self {
    Self {
      open: vec![Tab::new(TabId(0), project)],
      active: 0,
      moving: false,
      previous: None,
      closed: None,
      next: 1,
    }
  }

  pub fn current(&self) -> &Tab {
    &self.open[self.active]
  }

  pub fn current_mut(&mut self) -> &mut Tab {
    &mut self.open[self.active]
  }

  pub fn index(&self, id: TabId) -> Option<usize> {
    self.open.iter().position(|tab| tab.id == id)
  }

  pub fn all_projects(&self) -> bool {
    self.open.iter().any(|tab| tab.project.is_none())
  }

  /// Keep the undo slot current while its projects are still connected.
  pub fn views_mut(&mut self) -> impl Iterator<Item = &mut Tab> {
    self
      .open
      .iter_mut()
      .chain(self.closed.iter_mut().map(|(_, t)| t))
  }

  pub fn select(&mut self, index: usize) {
    if index < self.open.len() && index != self.active {
      self.previous = Some(self.current().id);
      self.active = index;
    }
  }

  pub fn cycle(&mut self, forward: bool) {
    let n = self.open.len();
    self.select((self.active + if forward { 1 } else { n - 1 }) % n);
  }

  pub fn back(&mut self) {
    if let Some(index) = self.previous.and_then(|id| self.index(id)) {
      self.select(index);
    }
  }

  pub fn shift(&mut self, delta: isize) {
    let to = self.active.saturating_add_signed(delta);
    if to < self.open.len() {
      self.open.swap(self.active, to);
      self.active = to;
    }
  }

  fn insert(&mut self, index: usize, tab: Tab) {
    self.previous = Some(self.current().id);
    self.open.insert(index, tab);
    self.active = index;
  }

  pub fn create(&mut self, clean: Option<RunnerId>) {
    let id = TabId(self.next);
    self.next += 1;
    if let Some(runner) = clean {
      self.insert(self.open.len(), Tab::new(id, Some(runner)));
    } else {
      let mut tab = self.current().clone();
      tab.id = id;
      tab.scope = Scope::Tasks;
      self.insert(self.active + 1, tab);
    }
  }

  /// The caller detaches instead of closing the last tab.
  pub fn close(&mut self) {
    let index = self.active;
    self.closed = Some((index, self.open.remove(index)));
    self.active = self
      .previous
      .take()
      .and_then(|id| self.index(id))
      .unwrap_or_else(|| index.min(self.open.len() - 1));
  }

  pub fn restore(&mut self) {
    if let Some((index, tab)) = self.closed.take() {
      self.insert(index.min(self.open.len()), tab);
    }
  }

  pub fn forget_runner(&mut self, id: RunnerId) {
    if self
      .closed
      .as_ref()
      .is_some_and(|(_, tab)| tab.project == Some(id))
    {
      self.closed = None;
    }
    let current = self.current().id;
    self.open.retain(|tab| tab.project != Some(id));
    if self.open.len() < 2 {
      self.moving = false;
    }
    self.active = self
      .index(current)
      .or_else(|| self.previous.and_then(|id| self.index(id)))
      .unwrap_or_else(|| self.active.min(self.open.len().saturating_sub(1)));
  }

  pub fn closed_projects_mut(&mut self) -> Option<&mut Tab> {
    self
      .closed
      .as_mut()
      .map(|(_, tab)| tab)
      .filter(|tab| tab.project.is_none())
  }

  /// A closed single-project tab keeps at most its own runner. Undoing
  /// an all-projects tab starts discovery again.
  pub fn retains(&self, runner: RunnerId) -> bool {
    self.open.iter().any(|tab| tab.shows(runner))
      || self
        .closed
        .as_ref()
        .is_some_and(|(_, tab)| tab.project == Some(runner))
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::kernel::{task::TaskId, task_path::TaskPath};

  #[test]
  fn copy_inserts_after_current_and_clean_appends() {
    let project = RunnerId(1);
    let mut tabs = Tabs::new(None);
    tabs.create(Some(project));
    let end = tabs.current().id;
    tabs.select(0);
    let first = tabs.current_mut();
    first.scope = Scope::TermZoom;
    first.tasks.add_folder(
      TaskId(1),
      TaskPath::new("web").unwrap(),
      None,
      false,
    );
    first.tasks.add_folder(
      TaskId(2),
      TaskPath::new("web/dev").unwrap(),
      Some(TaskId(1)),
      false,
    );
    first.tasks.collapse();
    tabs.create(None);
    assert_eq!(tabs.active, 1);
    assert_eq!(tabs.open[2].id, end);
    assert_eq!(tabs.current().scope, Scope::Tasks);
    assert_eq!(tabs.current().project, None);
    assert_eq!(tabs.current().tasks.row_count(), 1);
    tabs.current_mut().tasks.expand();
    assert_eq!(tabs.current().tasks.row_count(), 2);
    assert_eq!(tabs.open[0].tasks.row_count(), 1);
    assert_eq!(tabs.open[0].scope, Scope::TermZoom);
    tabs.create(Some(project));
    assert_eq!(tabs.active, 3);
    assert_eq!(tabs.current().project, Some(project));
    assert_eq!(tabs.current().tasks.row_count(), 0);
  }

  #[test]
  fn focus_history_tracks_identity_through_moves_and_undo() {
    let mut tabs = Tabs::new(Some(RunnerId(1)));
    let first = tabs.current().id;
    tabs.create(None);
    let second = tabs.current().id;
    tabs.create(None);
    let third = tabs.current().id;
    tabs.shift(1);
    assert_eq!(tabs.active, 2);
    tabs.shift(-1);
    tabs.shift(-1);
    tabs.shift(-1);
    assert_eq!(tabs.active, 0);
    tabs.back();
    assert_eq!(tabs.current().id, second);
    tabs.back();
    assert_eq!(tabs.current().id, third);
    tabs.close();
    assert_eq!(tabs.current().id, second);
    tabs.restore();
    assert_eq!(tabs.active, 0);
    assert_eq!(tabs.current().id, third);
    tabs.restore();
    assert_eq!(tabs.open.len(), 3);
    tabs.cycle(false);
    assert_eq!(tabs.current().id, second);
    tabs.cycle(true);
    assert_eq!(tabs.current().id, third);
    tabs.select(9);
    assert_eq!(tabs.current().id, third);
    tabs.close();
    tabs.close();
    assert_eq!(tabs.current().id, first);
    tabs.restore();
    assert_eq!(tabs.current().id, second);
    assert!(tabs.index(third).is_none());
  }
}
