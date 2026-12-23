//! Recomputes the caches from scratch and asserts that the ones kept
//! incrementally agree. Debug builds and tests only.

use std::collections::{HashMap, HashSet};

use super::{Orchestrator, TaskId};

impl Orchestrator {
  /// To be called once settled.
  pub fn check_caches(&self) {
    let wanted = self.oracle_wanted();
    let mut supported = HashMap::new();
    let mut live = HashMap::new();
    for (&id, node) in &self.nodes {
      let is_wanted = wanted.contains(&id);
      assert_eq!(node.wanted, is_wanted, "wanted of {id:?}");
      assert_eq!(
        node.supported,
        self.oracle_supported(id, &wanted, &mut supported),
        "supported of {id:?}"
      );
      assert_eq!(
        node.holds,
        is_wanted && !node.has_ended(),
        "holds of {id:?}"
      );
      assert_eq!(
        node.live,
        self.oracle_live(id, &wanted, &mut supported, &mut live),
        "live of {id:?}"
      );
      let dependents = || self.dependents(id).map(|id| &self.nodes[&id]);
      let holding = dependents().filter(|node| node.holds).count();
      assert_eq!(
        node.wanted_parents as usize, holding,
        "wanted_parents of {id:?}"
      );
      assert_eq!(
        node.active_dependents as usize,
        dependents().filter(|node| node.is_active()).count(),
        "active_dependents of {id:?}"
      );
    }
  }

  #[cfg(test)]
  pub fn has_edge(&self, from: TaskId, to: TaskId) -> bool {
    self.deps(from).any(|dep| dep == to)
  }

  /// The edges are a graph's, between the tasks there are.
  #[cfg(test)]
  pub fn check_edges(&self) {
    self.deps.check_shape();
    for id in self.nodes.keys() {
      let mut ends = self.deps(*id).chain(self.dependents(*id));
      assert!(ends.all(|end| self.nodes.contains_key(&end)));
    }
  }

  fn oracle_wanted(&self) -> HashSet<TaskId> {
    let mut wanted = HashSet::new();
    if self.quitting {
      return wanted;
    }
    let pinned = self.nodes.iter().filter(|(_, node)| node.pinned);
    let mut stack: Vec<TaskId> = pinned.map(|(id, _)| *id).collect();
    while let Some(id) = stack.pop() {
      let node = &self.nodes[&id];
      // A run that has ended lets its deps go.
      if !node.vetoed && wanted.insert(id) && !node.has_ended() {
        stack.extend(self.deps(id));
      }
    }
    wanted
  }

  fn oracle_supported(
    &self,
    id: TaskId,
    wanted: &HashSet<TaskId>,
    memo: &mut HashMap<TaskId, bool>,
  ) -> bool {
    if let Some(supported) = memo.get(&id) {
      return *supported;
    }
    let supported = wanted.contains(&id)
      && (self.nodes[&id].has_ended()
        || self.deps(id).all(|dep| {
          self.nodes[&dep].is_satisfied()
            && self.oracle_supported(dep, wanted, memo)
        }));
    memo.insert(id, supported);
    supported
  }

  fn oracle_live(
    &self,
    id: TaskId,
    wanted: &HashSet<TaskId>,
    supported: &mut HashMap<TaskId, bool>,
    memo: &mut HashMap<TaskId, bool>,
  ) -> bool {
    if let Some(live) = memo.get(&id) {
      return *live;
    }
    let live = wanted.contains(&id)
      && !self.nodes[&id].has_ended()
      && self.deps(id).all(|dep| {
        (self.nodes[&dep].is_satisfied()
          && self.oracle_supported(dep, wanted, supported))
          || self.oracle_live(dep, wanted, supported, memo)
      });
    memo.insert(id, live);
    live
  }
}
