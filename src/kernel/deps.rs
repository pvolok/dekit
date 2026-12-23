//! What waits for what, and never in a circle.
//!
//! The nodes are paths, not tasks: what waits for a task that is not there
//! has its edge all the same, so a task that comes to the path later
//! closes no cycle that was not seen. A change is checked whole, against
//! what is there, before any of it is made: [`DepGraph::check`] gives the
//! only thing [`DepGraph::apply`] takes. The check walks down from what
//! changes, so what it costs goes by what that needs, not by all there is.

use std::collections::HashMap;
use std::fmt;

use indexmap::IndexSet;

use super::task::TaskId;
use super::task_key::TaskKey;

/// Where a task is from now on, if it can be waited for at all, and what
/// it waits for.
#[derive(Clone, Debug)]
pub struct Put {
  pub id: TaskId,
  pub key: Option<TaskKey>,
  pub deps: Vec<TaskKey>,
}

/// Puts that close no cycle.
#[derive(Debug)]
pub struct Checked {
  puts: Vec<Put>,
  version: u64,
}

/// What would wait for itself: each waits for the next, and the last is
/// the first again.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Cycle(pub Vec<TaskKey>);

impl fmt::Display for Cycle {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("deps would form a cycle: ")?;
    for (i, key) in self.0.iter().enumerate() {
      let arrow = if i == 0 { "" } else { " -> " };
      write!(f, "{arrow}{key}")?;
    }
    Ok(())
  }
}

impl std::error::Error for Cycle {}

/// An edge between two tasks that are there, from the one that waits to
/// what it waits for, which a change made or took away.
#[derive(Clone, Copy, Debug)]
pub struct EdgeChange {
  pub from: TaskId,
  pub to: TaskId,
  pub made: bool,
}

/// In the order they came about: a change can take away what it made.
type Edges = Vec<EdgeChange>;

/// An index into `DepGraph::nodes`.
type Slot = usize;

/// A path something is at or waits for, or a task without one.
#[derive(Default)]
struct Node {
  key: Option<TaskKey>,
  task: Option<TaskId>,
  deps: Vec<Slot>,
  dependents: IndexSet<Slot>,
}

#[derive(Default)]
pub struct DepGraph {
  nodes: Vec<Node>,
  /// The nodes not in use.
  free: Vec<Slot>,
  by_key: HashMap<TaskKey, Slot>,
  by_task: HashMap<TaskId, Slot>,
  /// Bumped by every change: what was checked before it no longer is.
  version: u64,
}

impl DepGraph {
  // ---- Reads ----

  /// The tasks there that `id` waits for.
  pub fn deps(&self, id: TaskId) -> impl Iterator<Item = TaskId> {
    let node = self.by_task.get(&id).map(|slot| &self.nodes[*slot]);
    let deps = node.into_iter().flat_map(|node| &node.deps);
    deps.filter_map(|dep| self.nodes[*dep].task)
  }

  /// The tasks that wait for `id`.
  pub fn dependents(&self, id: TaskId) -> impl Iterator<Item = TaskId> {
    let node = self.by_task.get(&id).map(|slot| &self.nodes[*slot]);
    let dependents = node.into_iter().flat_map(|node| &node.dependents);
    dependents.filter_map(|from| self.nodes[*from].task)
  }

  // ---- Changes ----

  /// Refuses `puts` that would have something wait for itself, once the
  /// tasks `gone` are.
  pub fn check(
    &self,
    gone: &[TaskId],
    puts: Vec<Put>,
  ) -> Result<Checked, Cycle> {
    match self.cycle(gone, &puts) {
      Some(cycle) => Err(cycle),
      None => Ok(Checked {
        puts,
        version: self.version,
      }),
    }
  }

  /// A cycle there would be. A new one goes through a task that is put, so
  /// the walk begins at those that move or wait for more than they did.
  fn cycle(&self, gone: &[TaskId], puts: &[Put]) -> Option<Cycle> {
    // The paths nothing knows of yet are numbered on from the nodes.
    let mut new: HashMap<&TaskKey, Slot> = HashMap::new();
    // What waits for something else than now.
    let mut after: HashMap<Slot, Vec<Slot>> = HashMap::new();
    for id in gone.iter().chain(puts.iter().map(|put| &put.id)) {
      if let Some(slot) = self.by_task.get(id) {
        after.insert(*slot, Vec::new());
      }
    }
    let mut roots = Vec::new();
    for put in puts {
      // Nothing can wait for one without a path.
      let Some(key) = &put.key else {
        continue;
      };
      let mut slot = |key| match self.by_key.get(key) {
        Some(slot) => *slot,
        None => {
          let next = self.nodes.len() + new.len();
          *new.entry(key).or_insert(next)
        }
      };
      let at = slot(key);
      let deps: Vec<Slot> = put.deps.iter().map(slot).collect();
      let stays = self.by_task.get(&put.id) == Some(&at);
      if !stays || deps.iter().any(|dep| !self.nodes[at].deps.contains(dep)) {
        roots.push(at);
      }
      after.insert(at, deps);
    }

    let deps_of = |slot: Slot| match after.get(&slot) {
      Some(deps) => deps.iter(),
      None => self
        .nodes
        .get(slot)
        .map_or(&[][..], |node| &node.deps)
        .iter(),
    };
    #[derive(Clone, Copy, PartialEq)]
    enum Seen {
      No,
      /// The walk is somewhere under it.
      Under,
      /// It leads to no cycle.
      Clear,
    }
    let mut seen = vec![Seen::No; self.nodes.len() + new.len()];
    for root in roots {
      if seen[root] != Seen::No {
        continue;
      }
      seen[root] = Seen::Under;
      let mut walk = vec![(root, deps_of(root))];
      while let Some((at, rest)) = walk.last_mut() {
        let Some(&dep) = rest.next() else {
          seen[*at] = Seen::Clear;
          walk.pop();
          continue;
        };
        match seen[dep] {
          Seen::No => {
            seen[dep] = Seen::Under;
            walk.push((dep, deps_of(dep)));
          }
          Seen::Clear => (),
          Seen::Under => {
            let key = |slot: Slot| match self.nodes.get(slot) {
              Some(node) => node.key.clone(),
              None => {
                let mut new = new.iter();
                new
                  .find(|(_, new)| **new == slot)
                  .map(|(key, _)| (*key).clone())
              }
            };
            let from = walk.iter().position(|(slot, _)| *slot == dep);
            let cycle = walk[from.unwrap_or(0)..].iter().map(|(slot, _)| *slot);
            return Some(Cycle(cycle.chain([dep]).filter_map(key).collect()));
          }
        }
      }
    }
    None
  }

  /// Makes the change, which must be the first since it was checked.
  pub fn apply(&mut self, checked: Checked) -> Edges {
    assert_eq!(checked.version, self.version, "the deps changed since");
    self.version += 1;
    let mut edges = Edges::new();
    // Out of the way first: one can come to where another was.
    for put in &checked.puts {
      if let Some(slot) = self.by_task.get(&put.id)
        && self.nodes[*slot].key != put.key
      {
        self.take(put.id, &mut edges);
      }
    }
    for put in checked.puts {
      let slot = match self.by_task.get(&put.id) {
        Some(slot) => *slot,
        None => self.place(put.id, put.key, &mut edges),
      };
      self.set_deps(slot, &put.deps, &mut edges);
    }
    edges
  }

  /// Makes a change nothing can refuse, as the tasks are there: a dep that
  /// would close a cycle is left out, and returned. Which one that is goes
  /// by the paths, not by the ids or the order.
  pub fn apply_cut(
    &mut self,
    mut puts: Vec<Put>,
  ) -> (Edges, Vec<(TaskId, TaskKey)>) {
    if self.cycle(&[], &puts).is_none() {
      let version = self.version;
      return (self.apply(Checked { puts, version }), Vec::new());
    }
    puts.sort_by(|a, b| (&a.key, a.id).cmp(&(&b.key, b.id)));
    // With no deps first, as one may wait for less than it did.
    let bare = |put: &Put| Put {
      deps: Vec::new(),
      ..put.clone()
    };
    let version = self.version;
    let mut edges = self.apply(Checked {
      puts: puts.iter().map(bare).collect(),
      version,
    });
    let mut cut = Vec::new();
    for mut put in puts {
      // The walk begins at the task, and so does a cycle it finds.
      while let Some(cycle) = self.cycle(&[], std::slice::from_ref(&put)) {
        put.deps.retain(|dep| *dep != cycle.0[1]);
        cut.push((put.id, cycle.0[1].clone()));
      }
      let version = self.version;
      let made = self.apply(Checked {
        puts: vec![put],
        version,
      });
      edges.extend(made);
    }
    (edges, cut)
  }

  /// Takes a task away. What waits for one at its path still does.
  pub fn remove(&mut self, id: TaskId) -> Edges {
    self.version += 1;
    let mut edges = Edges::new();
    self.take(id, &mut edges);
    edges
  }

  // ---- Nodes ----

  /// The node of a path, made if nothing knows of it yet.
  fn slot(&mut self, key: &TaskKey) -> Slot {
    if let Some(slot) = self.by_key.get(key) {
      return *slot;
    }
    let slot = self.make(Some(key.clone()));
    self.by_key.insert(key.clone(), slot);
    slot
  }

  fn make(&mut self, key: Option<TaskKey>) -> Slot {
    let slot = self.free.pop().unwrap_or_else(|| {
      self.nodes.push(Node::default());
      self.nodes.len() - 1
    });
    self.nodes[slot].key = key;
    slot
  }

  /// Drops a node nothing is at or waits for.
  fn prune(&mut self, slot: Slot) {
    let node = &self.nodes[slot];
    if node.task.is_none() && node.dependents.is_empty() {
      if let Some(key) = &node.key {
        self.by_key.remove(key);
      }
      self.nodes[slot] = Node::default();
      self.free.push(slot);
    }
  }

  fn place(
    &mut self,
    id: TaskId,
    key: Option<TaskKey>,
    edges: &mut Edges,
  ) -> Slot {
    let slot = match &key {
      Some(key) => self.slot(key),
      None => self.make(None),
    };
    debug_assert!(self.nodes[slot].task.is_none(), "{key:?} is taken");
    self.nodes[slot].task = Some(id);
    self.by_task.insert(id, slot);
    edges.extend(self.edges_to(id, true));
    slot
  }

  fn edges_to(
    &self,
    to: TaskId,
    made: bool,
  ) -> impl Iterator<Item = EdgeChange> {
    let dependents = self.dependents(to);
    dependents.map(move |from| EdgeChange { from, to, made })
  }

  fn take(&mut self, id: TaskId, edges: &mut Edges) {
    let Some(&slot) = self.by_task.get(&id) else {
      return;
    };
    self.set_deps(slot, &[], edges);
    edges.extend(self.edges_to(id, false));
    self.by_task.remove(&id);
    self.nodes[slot].task = None;
    self.prune(slot);
  }

  fn set_deps(&mut self, slot: Slot, deps: &[TaskKey], edges: &mut Edges) {
    let mut now: Vec<Slot> = Vec::with_capacity(deps.len());
    for dep in deps {
      let dep = self.slot(dep);
      if !now.contains(&dep) {
        now.push(dep);
      }
    }
    let was = std::mem::replace(&mut self.nodes[slot].deps, now.clone());
    let id = self.nodes[slot].task;
    let edge = |nodes: &[Node], dep: Slot, made| {
      let (from, to) = id.zip(nodes[dep].task)?;
      Some(EdgeChange { from, to, made })
    };
    for dep in was.iter().filter(|dep| !now.contains(dep)) {
      self.nodes[*dep].dependents.swap_remove(&slot);
      edges.extend(edge(&self.nodes, *dep, false));
      self.prune(*dep);
    }
    for dep in now.iter().filter(|dep| !was.contains(dep)) {
      self.nodes[*dep].dependents.insert(slot);
      edges.extend(edge(&self.nodes, *dep, true));
    }
  }
}

#[cfg(test)]
impl DepGraph {
  /// Its shape: the maps and the nodes agree, both ends know of each edge,
  /// no node is kept for nothing, and there is no cycle.
  pub fn check_shape(&self) {
    for (slot, node) in self.nodes.iter().enumerate() {
      let used = node.task.is_some() || !node.dependents.is_empty();
      assert_eq!(used, !self.free.contains(&slot), "{slot} is kept or lost");
      let by_key = node.key.as_ref().map(|key| self.by_key[key]);
      assert!(by_key.is_none_or(|by_key| by_key == slot));
      let by_task = node.task.map(|task| self.by_task[&task]);
      assert!(by_task.is_none_or(|by_task| by_task == slot));
      assert!(node.task.is_some() || node.deps.is_empty());
      for dep in &node.deps {
        assert!(self.nodes[*dep].dependents.contains(&slot));
      }
      for from in &node.dependents {
        assert!(self.nodes[*from].deps.contains(&slot));
      }
    }
    let keys = self.nodes.iter().filter(|node| node.key.is_some()).count();
    assert_eq!(self.by_key.len(), keys);
    let tasks = self.nodes.iter().filter(|node| node.task.is_some()).count();
    assert_eq!(self.by_task.len(), tasks);

    // What waits for nothing left goes, until nothing is left.
    let mut left: Vec<usize> =
      self.nodes.iter().map(|n| n.deps.len()).collect();
    let mut ready: Vec<Slot> =
      (0..left.len()).filter(|slot| left[*slot] == 0).collect();
    let mut done = 0;
    while let Some(slot) = ready.pop() {
      done += 1;
      for from in &self.nodes[slot].dependents {
        left[*from] -= 1;
        if left[*from] == 0 {
          ready.push(*from);
        }
      }
    }
    assert_eq!(done, self.nodes.len(), "there is a cycle");
  }
}

#[cfg(test)]
mod tests {
  use std::collections::{BTreeMap, BTreeSet};

  use proptest::prelude::*;

  use super::*;
  use crate::kernel::task_path::TaskPath;

  fn key(path: &str) -> TaskKey {
    TaskKey::default_space(TaskPath::new(path).unwrap())
  }

  fn put(id: usize, path: &str, deps: &[&str]) -> Put {
    Put {
      id: TaskId(id),
      key: Some(key(path)),
      deps: deps.iter().map(|dep| key(dep)).collect(),
    }
  }

  fn change(graph: &mut DepGraph, puts: Vec<Put>) -> Result<(), String> {
    let checked = graph.check(&[], puts).map_err(|err| err.to_string())?;
    graph.apply(checked);
    graph.check_shape();
    Ok(())
  }

  /// A cycle is refused by what closes it, though what it goes through is
  /// not there, and says what it is.
  #[test]
  fn refuses_what_would_wait_for_itself() {
    let mut graph = DepGraph::default();
    let refused = |graph: &mut DepGraph, puts, cycle: &str| {
      let why = format!("deps would form a cycle: {cycle}");
      assert_eq!(change(graph, puts), Err(why));
    };
    refused(&mut graph, vec![put(1, "a", &["a"])], "a -> a");
    change(&mut graph, vec![put(1, "a", &["b"])]).unwrap();
    change(&mut graph, vec![put(2, "c", &["a", "d"])]).unwrap();
    refused(&mut graph, vec![put(3, "b", &["c"])], "b -> c -> a -> b");
    // Coming to a path that is waited for, without a new dep.
    refused(&mut graph, vec![put(2, "b", &["a", "d"])], "b -> a -> b");
    // As a whole: one waits for less as the other does for more.
    change(&mut graph, vec![put(1, "a", &[]), put(3, "b", &["a"])]).unwrap();
    change(&mut graph, vec![put(3, "b", &[]), put(1, "a", &["b"])]).unwrap();
    // Two that change places.
    change(&mut graph, vec![put(3, "a", &["b"]), put(1, "b", &[])]).unwrap();
    assert_eq!(graph.deps(TaskId(3)).collect::<Vec<_>>(), [TaskId(1)]);
    // Once what is in the way is gone.
    let back = || vec![put(1, "b", &["c"])];
    refused(&mut graph, back(), "b -> c -> a -> b");
    assert!(graph.check(&[TaskId(2)], back()).is_ok());
  }

  #[test]
  #[should_panic(expected = "the deps changed since")]
  fn takes_only_what_was_checked_against_it_as_it_is() {
    let mut graph = DepGraph::default();
    let one = graph.check(&[], vec![put(1, "a", &["b"])]).unwrap();
    let other = graph.check(&[], vec![put(2, "b", &["a"])]).unwrap();
    graph.apply(one);
    graph.apply(other);
  }

  /// Which dep is left out goes by the paths, and by nothing outside the
  /// cycle.
  #[test]
  fn cuts_a_cycle_the_same_in_any_order() {
    let cut = |puts: Vec<Put>| {
      let mut graph = DepGraph::default();
      let paths: HashMap<TaskId, String> = (puts.iter())
        .map(|put| (put.id, put.key.as_ref().unwrap().to_string()))
        .collect();
      let (_, cut) = graph.apply_cut(puts);
      graph.check_shape();
      let cut = cut.into_iter();
      let named = cut.map(|(id, dep)| format!("{} -> {dep}", paths[&id]));
      named.collect::<Vec<_>>()
    };
    let (b, z) = (put(1, "b", &["z", "d"]), put(2, "z", &["b"]));
    assert_eq!(cut(vec![b.clone(), z.clone()]), ["z -> b"]);
    let swapped = vec![
      Put { id: TaskId(1), ..z },
      put(3, "a", &["z"]),
      Put { id: TaskId(2), ..b },
    ];
    assert_eq!(cut(swapped), ["z -> b"]);
  }

  /// What a graph should have: each task's path and deps.
  type Model = BTreeMap<usize, (usize, BTreeSet<usize>)>;

  /// Whether some path leads to itself, by following every way there is.
  fn has_cycle(model: &Model) -> bool {
    let mut reach: BTreeSet<(usize, usize)> = BTreeSet::new();
    for (path, deps) in model.values() {
      reach.extend(deps.iter().map(|dep| (*path, *dep)));
    }
    loop {
      let more: Vec<(usize, usize)> = (reach.iter())
        .flat_map(|(a, b)| {
          let on = reach.iter().filter(move |(from, _)| from == b);
          on.map(move |(_, c)| (*a, *c))
        })
        .filter(|way| !reach.contains(way))
        .collect();
      if more.is_empty() {
        return reach.iter().any(|(a, b)| a == b);
      }
      reach.extend(more);
    }
  }

  #[derive(Clone, Debug)]
  enum Op {
    Put(Vec<(usize, usize, Vec<usize>)>),
    Cut(Vec<(usize, usize, Vec<usize>)>),
    Remove(usize),
  }

  fn op() -> impl Strategy<Value = Op> {
    let puts = |n| {
      let deps = prop::collection::vec(0..6usize, 0..3);
      prop::collection::vec((0..6usize, 0..6usize, deps), 1..=n)
    };
    prop_oneof![
      4 => puts(3).prop_map(Op::Put),
      1 => puts(4).prop_map(Op::Cut),
      1 => (0..6usize).prop_map(Op::Remove),
    ]
  }

  fn edges(model: &Model) -> BTreeSet<(TaskId, TaskId)> {
    let edge = |from: usize, dep: usize| {
      let mut at = model.iter().filter(move |(_, (path, _))| *path == dep);
      at.next().map(|(to, _)| (TaskId(from), TaskId(*to)))
    };
    let deps = model.iter().flat_map(|(from, (_, deps))| {
      deps.iter().filter_map(move |dep| edge(*from, *dep))
    });
    deps.collect()
  }

  proptest! {
    /// A change is refused exactly when it would close a cycle, and the
    /// edges told of are those between the tasks there are.
    #[test]
    fn is_what_was_put_and_has_no_cycle(
      ops in prop::collection::vec(op(), 1..30)
    ) {
      let mut graph = DepGraph::default();
      let mut model = Model::new();
      let mut told: BTreeSet<(TaskId, TaskId)> = BTreeSet::new();
      for op in ops {
        let mut next = model.clone();
        let (puts, cut) = match op {
          Op::Put(puts) => (puts, false),
          Op::Cut(puts) => (puts, true),
          Op::Remove(id) => {
            next.remove(&id);
            (Vec::new(), false)
          }
        };
        for (id, path, deps) in &puts {
          next.insert(*id, (*path, deps.iter().copied().collect()));
        }
        // The tree keeps two from one path, and a change names one once.
        let paths: BTreeSet<usize> = next.values().map(|(p, _)| *p).collect();
        let ids: BTreeSet<usize> = puts.iter().map(|(id, ..)| *id).collect();
        if paths.len() != next.len() || ids.len() != puts.len() {
          continue;
        }
        let path = |path: &usize| key(&format!("p{path}"));
        let puts: Vec<Put> = (puts.iter())
          .map(|(id, at, deps)| Put {
            id: TaskId(*id),
            key: Some(path(at)),
            deps: deps.iter().map(path).collect(),
          })
          .collect();
        let made = if cut {
          let cyclic = has_cycle(&next);
          let (made, cut) = graph.apply_cut(puts);
          prop_assert_eq!(cyclic, !cut.is_empty());
          for (id, dep) in cut {
            let (_, deps) = next.get_mut(&id.0).unwrap();
            prop_assert!(deps.remove(&dep.path.as_str()[1..].parse().unwrap()));
          }
          made
        } else if puts.is_empty() {
          let id = model.keys().find(|id| !next.contains_key(id));
          graph.remove(TaskId(id.copied().unwrap_or(99)))
        } else {
          let checked = graph.check(&[], puts);
          prop_assert_eq!(checked.is_err(), has_cycle(&next));
          let Ok(checked) = checked else {
            continue;
          };
          graph.apply(checked)
        };
        model = next;
        for EdgeChange { from, to, made } in made {
          let known = match made {
            true => !told.insert((from, to)),
            false => !told.remove(&(from, to)),
          };
          prop_assert!(!known, "{from:?} -> {to:?}, {made}, was so already");
        }
        prop_assert_eq!(&told, &edges(&model));
        for id in model.keys().map(|id| TaskId(*id)) {
          for dep in graph.deps(id) {
            prop_assert!(told.contains(&(id, dep)));
            prop_assert!(graph.dependents(dep).any(|from| from == id));
          }
        }
        graph.check_shape();
      }
    }
  }
}
