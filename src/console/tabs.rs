//! A tab owns the presentation of a list. Runner connections, task data
//! and the attachment to the visible terminal belong to the console.

use super::{
  app::{Runner, RunnerId},
  reopen::{Spot, TabView},
  state::Scope,
  task_tree::TaskTree,
};
use crate::runner::RunnerSpec;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TabId(u64);

/// The projects a tab lists.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Listing {
  /// Every running one.
  All,
  One(RunnerId),
  /// None: the one it had is gone, or is being connected to.
  Empty,
}

#[derive(Clone)]
pub struct Tab {
  pub id: TabId,
  pub listing: Listing,
  pub tasks: TaskTree,
  pub scope: Scope,
  /// Where to go once its runner answers, after an update or an undo.
  pub waiting: Option<Spot>,
}

impl Tab {
  fn new(id: TabId, listing: Listing) -> Self {
    Self {
      id,
      listing,
      tasks: TaskTree::new(),
      scope: Scope::Tasks,
      waiting: None,
    }
  }

  pub fn all_projects(&self) -> bool {
    self.listing == Listing::All
  }

  /// The one project it lists.
  pub fn project(&self) -> Option<RunnerId> {
    match self.listing {
      Listing::One(id) => Some(id),
      Listing::All | Listing::Empty => None,
    }
  }

  pub fn waits_for(&self, spec: &RunnerSpec) -> bool {
    self
      .waiting
      .as_ref()
      .is_some_and(|spot| spot.runner == *spec)
  }

  pub fn shows(&self, runner: RunnerId) -> bool {
    self.all_projects() || self.project() == Some(runner)
  }
}

pub struct Tabs {
  /// Never empty: the last tab stays when its project goes away.
  open: Vec<Tab>,
  active: usize,
  moving_tab: Option<TabId>,
  previous: Option<TabId>,
  closed: Option<(usize, Tab)>,
  next: u64,
}

impl Tabs {
  pub fn new(listing: Listing) -> Self {
    Self {
      open: vec![Tab::new(TabId(0), listing)],
      active: 0,
      moving_tab: None,
      previous: None,
      closed: None,
      next: 1,
    }
  }

  /// Those of an earlier console, each in its place from the start and
  /// waiting for its runner.
  pub fn restored(views: Vec<TabView>, active: usize) -> Self {
    let mut tabs = Self::new(Listing::Empty);
    let mut open = Vec::new();
    for view in views {
      let listing = match view.all_projects {
        true => Listing::All,
        false => Listing::Empty,
      };
      let mut tab = Tab::new(tabs.allocate(), listing);
      tab.waiting = view.at;
      open.push(tab);
    }
    if !open.is_empty() {
      tabs.active = active.min(open.len() - 1);
      tabs.open = open;
    }
    tabs
  }

  fn allocate(&mut self) -> TabId {
    let id = TabId(self.next);
    self.next += 1;
    id
  }

  pub fn open(&self) -> &[Tab] {
    &self.open
  }
  pub fn active(&self) -> usize {
    self.active
  }
  pub fn get_mut(&mut self, id: TabId) -> Option<&mut Tab> {
    self.open.iter_mut().find(|tab| tab.id == id)
  }

  pub fn moving(&self) -> bool {
    self.moving_tab.is_some()
  }

  pub fn begin_move(&mut self) {
    if self.open.len() > 1 {
      self.moving_tab = Some(self.current().id);
    }
  }

  /// Move mode only changes the header cursor until the user finishes.
  /// The visible pane and the previous-tab history stay put.
  pub fn highlighted(&self) -> usize {
    self
      .moving_tab
      .and_then(|id| self.index(id))
      .unwrap_or(self.active)
  }

  pub fn finish_move(&mut self) {
    let index = self.highlighted();
    self.moving_tab = None;
    self.select(index);
  }

  pub fn cancel_move(&mut self) {
    self.moving_tab = None;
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
    self.open.iter().any(Tab::all_projects)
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
    let index = (self.highlighted() + if forward { 1 } else { n - 1 }) % n;
    if self.moving() {
      self.moving_tab = Some(self.open[index].id);
    } else {
      self.select(index);
    }
  }

  pub fn back(&mut self) {
    if let Some(index) = self.previous.and_then(|id| self.index(id)) {
      self.select(index);
    }
  }

  pub fn shift(&mut self, delta: isize) {
    let from = self.highlighted();
    let to = from.saturating_add_signed(delta);
    if to < self.open.len() {
      self.open.swap(from, to);
      if self.active == from {
        self.active = to;
      } else if self.active == to {
        self.active = from;
      }
    }
  }

  fn insert(&mut self, index: usize, tab: Tab) {
    self.previous = Some(self.current().id);
    self.open.insert(index, tab);
    self.active = index;
  }

  pub fn copy_current(&mut self) {
    let mut tab = self.current().clone();
    tab.id = self.allocate();
    tab.scope = Scope::Tasks;
    self.insert(self.active + 1, tab);
  }

  pub fn new_clean(&mut self, runner: RunnerId, runners: &[Runner]) {
    let mut tab = Tab::new(self.allocate(), Listing::One(runner));
    tab.populate(runners, Some(runner), None);
    self.insert(self.open.len(), tab);
  }

  /// False on the last tab, when the caller should detach instead.
  pub fn close(&mut self) -> bool {
    if self.open.len() < 2 {
      return false;
    }
    let index = self.active;
    self.closed = Some((index, self.open.remove(index)));
    self.active = self
      .previous
      .take()
      .and_then(|id| self.index(id))
      .unwrap_or_else(|| index.min(self.open.len() - 1));
    true
  }

  pub fn restore(&mut self) {
    if let Some((index, tab)) = self.closed.take() {
      self.insert(index.min(self.open.len()), tab);
    }
  }

  pub fn forget_runner(&mut self, id: RunnerId) {
    self.remove_where(|tab| tab.project() == Some(id));
  }

  pub fn unavailable(&mut self, spec: &RunnerSpec) {
    self.remove_where(|tab| !tab.all_projects() && tab.waits_for(spec));
    for tab in self.views_mut().filter(|tab| tab.waits_for(spec)) {
      tab.waiting = None;
    }
  }

  fn remove_where(&mut self, remove: impl Fn(&Tab) -> bool) {
    if self.closed.as_ref().is_some_and(|(_, tab)| remove(tab)) {
      self.closed = None;
    }
    let current = self.current().id;
    if self.open.iter().all(&remove) {
      self.open = vec![Tab::new(current, Listing::Empty)];
    } else {
      self.open.retain(|tab| !remove(tab));
    }
    self.active = self
      .index(current)
      .or_else(|| self.previous.and_then(|id| self.index(id)))
      .unwrap_or_else(|| self.active.min(self.open.len() - 1));
    // Keep consuming move keys until the user exits or the console
    // pauses input. A vanished highlight returns to the visible tab.
    if self.moving_tab.is_some_and(|id| self.index(id).is_none()) {
      self.moving_tab = Some(self.current().id);
    }
  }

  pub fn closed_projects_mut(&mut self) -> Option<&mut Tab> {
    self
      .closed
      .as_mut()
      .map(|(_, tab)| tab)
      .filter(|tab| tab.all_projects())
  }

  /// A closed single-project tab keeps at most its own runner. Undoing
  /// an all-projects tab starts discovery again.
  pub fn retains(&self, runner: RunnerId) -> bool {
    self.open.iter().any(|tab| tab.shows(runner))
      || self
        .closed
        .as_ref()
        .is_some_and(|(_, tab)| tab.project() == Some(runner))
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::kernel::{task::TaskId, task_path::TaskPath};

  #[test]
  fn copy_inserts_after_current_and_clean_appends() {
    let project = RunnerId(1);
    let mut tabs = Tabs::new(Listing::All);
    tabs.new_clean(project, &[]);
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
    tabs.copy_current();
    assert_eq!(tabs.active, 1);
    assert_eq!(tabs.open[2].id, end);
    assert_eq!(tabs.current().scope, Scope::Tasks);
    assert!(tabs.current().all_projects());
    assert_eq!(tabs.current().tasks.row_count(), 1);
    tabs.current_mut().tasks.expand();
    assert_eq!(tabs.current().tasks.row_count(), 2);
    assert_eq!(tabs.open[0].tasks.row_count(), 1);
    assert_eq!(tabs.open[0].scope, Scope::TermZoom);
    tabs.new_clean(project, &[]);
    assert_eq!(tabs.active, 3);
    assert_eq!(tabs.current().project(), Some(project));
    assert_eq!(tabs.current().tasks.row_count(), 0);
  }

  #[test]
  fn slow_projects_reserve_their_positions_without_stealing_focus() {
    let spec = RunnerSpec {
      kind: crate::runner::RunnerKind::Project,
      root: "/slow".into(),
    };
    let slow = |all_projects| TabView {
      all_projects,
      at: Some(Spot {
        runner: spec.clone(),
        select: Some("logs".into()),
      }),
    };
    let none = TabView {
      all_projects: false,
      at: None,
    };
    let views = vec![slow(false), none, slow(false), slow(true)];
    let mut tabs = Tabs::restored(views, 1);
    let active = tabs.current().id;
    assert_eq!(tabs.active(), 1);
    assert_eq!(tabs.open().len(), 4);
    assert!(!tabs.open()[0].shows(RunnerId(1)));
    assert!(tabs.open()[3].shows(RunnerId(1)));
    tabs.unavailable(&spec);
    assert_eq!(tabs.open().len(), 2);
    assert_eq!(tabs.current().id, active);
    assert!(tabs.open()[1].waiting.is_none());
    assert!(tabs.open()[1].all_projects());
  }

  #[test]
  fn the_last_tab_outlives_its_project() {
    let gone = RunnerId(1);
    let mut tabs = Tabs::new(Listing::One(gone));
    tabs.copy_current();
    tabs.current_mut().scope = Scope::TermZoom;
    let current = tabs.current().id;
    tabs.begin_move();
    tabs.cycle(true);
    tabs.forget_runner(gone);
    assert_eq!(tabs.open().len(), 1);
    assert_eq!(tabs.current().id, current);
    assert_eq!(tabs.current().listing, Listing::Empty);
    assert_eq!(tabs.current().scope, Scope::Tasks);
    assert_eq!(tabs.highlighted(), 0);
    // An empty one is as good as any to fall back on.
    tabs.new_clean(RunnerId(2), &[]);
    tabs.forget_runner(RunnerId(2));
    assert_eq!(tabs.current().id, current);
  }

  #[test]
  fn losing_the_highlight_keeps_move_mode_on_the_visible_tab() {
    let mut tabs = Tabs::new(Listing::One(RunnerId(1)));
    tabs.new_clean(RunnerId(2), &[]);
    tabs.new_clean(RunnerId(3), &[]);
    let visible = tabs.current().id;
    tabs.begin_move();
    tabs.cycle(true);
    tabs.forget_runner(RunnerId(1));
    assert!(tabs.moving());
    assert_eq!(tabs.highlighted(), tabs.active());
    tabs.shift(-1);
    assert_eq!(tabs.highlighted(), 0);
    assert_eq!(tabs.current().id, visible);
  }

  #[test]
  fn move_previews_do_not_replace_the_previous_tab() {
    let mut tabs = Tabs::new(Listing::One(RunnerId(1)));
    tabs.copy_current();
    tabs.copy_current();
    let origin = tabs.current().id;
    tabs.begin_move();
    tabs.cycle(true);
    tabs.cycle(true);
    tabs.shift(1);
    assert_eq!(tabs.current().id, origin);
    assert_ne!(tabs.highlighted(), tabs.active());
    tabs.finish_move();
    tabs.back();
    assert_eq!(tabs.current().id, origin);
    tabs.close();
    tabs.close();
    assert!(!tabs.close());
    assert_eq!(tabs.open().len(), 1);
  }

  #[test]
  fn focus_history_tracks_identity_through_moves_and_undo() {
    let mut tabs = Tabs::new(Listing::One(RunnerId(1)));
    let first = tabs.current().id;
    tabs.copy_current();
    let second = tabs.current().id;
    tabs.copy_current();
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
