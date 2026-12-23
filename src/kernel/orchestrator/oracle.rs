//! Recomputes the caches from scratch and asserts that the ones kept
//! incrementally agree. Debug builds and tests only.

use std::collections::{HashMap, HashSet};

use super::{INIT_TASK_ID, Node, Orchestrator, TaskId};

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
        node.wanted_parents as usize,
        holding + usize::from(self.pinned(id)),
        "wanted_parents of {id:?}"
      );
      assert_eq!(
        node.active_dependents as usize,
        dependents().filter(|node| node.is_active()).count(),
        "active_dependents of {id:?}"
      );
    }
  }

  /// Whether `from` is `to` or needs it, directly or through others.
  #[cfg(test)]
  pub fn requires(&self, from: TaskId, to: TaskId) -> bool {
    let mut stack = vec![from];
    let mut seen = HashSet::from([from]);
    while let Some(id) = stack.pop() {
      if id == to {
        return true;
      }
      stack.extend(self.deps(id).filter(|dep| seen.insert(*dep)));
    }
    false
  }

  /// The shape of the graph: `edges` and `redges` are inverses between
  /// nodes that are there, nothing requires itself or is above a pin, and
  /// there are no cycles.
  #[cfg(test)]
  pub fn check_edges(&self) {
    for (from, tos) in &self.edges {
      assert!(*from == INIT_TASK_ID || self.nodes.contains_key(from));
      for to in tos {
        assert!(self.nodes.contains_key(to), "{from:?} -> {to:?} dangles");
        assert!(
          self.redges[to].contains(from),
          "{from:?} -> {to:?}, one way"
        );
        assert!(!self.requires(*to, *from), "{from:?} -> {to:?} in a cycle");
      }
    }
    for (to, froms) in &self.redges {
      for from in froms {
        assert!(self.has_edge(*from, *to), "{to:?} <- {from:?}, one way");
      }
    }
  }

  fn oracle_wanted(&self) -> HashSet<TaskId> {
    let mut wanted = HashSet::new();
    if self.quitting {
      return wanted;
    }
    let mut stack = vec![INIT_TASK_ID];
    while let Some(from) = stack.pop() {
      // A run that has ended lets its deps go.
      if self.nodes.get(&from).is_some_and(Node::has_ended) {
        continue;
      }
      for to in self.deps(from) {
        if !self.nodes[&to].vetoed && wanted.insert(to) {
          stack.push(to);
        }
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
