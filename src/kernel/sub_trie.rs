use std::collections::{BTreeMap, HashSet};

use super::task_path::TaskPath;

/// One subscriber's id; it has one subscription.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ListenerId(pub u64);

/// Who hears of each path: a subscriber is on one path, and hears of all
/// that is at or under it.
#[derive(Default)]
pub struct SubTrie {
  ids: HashSet<ListenerId>,
  children: BTreeMap<String, SubTrie>,
}

impl SubTrie {
  fn is_empty(&self) -> bool {
    self.ids.is_empty() && self.children.is_empty()
  }

  pub fn subscribe(&mut self, id: ListenerId, path: &TaskPath) {
    let mut node = self;
    for component in path.components() {
      node = node.children.entry(component.to_string()).or_default();
    }
    node.ids.insert(id);
  }

  /// Takes back what `subscribe` was given.
  pub fn unsubscribe(&mut self, id: ListenerId, path: &TaskPath) {
    fn remove<'a>(
      node: &mut SubTrie,
      mut components: impl Iterator<Item = &'a str>,
      id: ListenerId,
    ) {
      let Some(component) = components.next() else {
        node.ids.remove(&id);
        return;
      };
      if let Some(child) = node.children.get_mut(component) {
        remove(child, components, id);
        if child.is_empty() {
          node.children.remove(component);
        }
      }
    }
    remove(self, path.components(), id);
  }

  pub fn collect(&self, path: &TaskPath) -> HashSet<ListenerId> {
    let mut node = self;
    let mut ids = node.ids.clone();
    for component in path.components() {
      let Some(child) = node.children.get(component) else {
        break;
      };
      node = child;
      ids.extend(&node.ids);
    }
    ids
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn path(s: &str) -> TaskPath {
    TaskPath::new(s).unwrap()
  }

  #[test]
  fn a_subscriber_hears_of_its_path_and_what_is_under_it() {
    let mut trie = SubTrie::default();
    trie.subscribe(ListenerId(1), &TaskPath::root());
    trie.subscribe(ListenerId(2), &path("a"));
    trie.subscribe(ListenerId(3), &path("a/b"));
    for (at, ids) in [
      ("a", &[1, 2][..]),
      ("a/b", &[1, 2, 3]),
      ("a/b/c", &[1, 2, 3]),
      ("a/bc", &[1, 2]),
      ("b", &[1]),
    ] {
      let ids = ids.iter().map(|id| ListenerId(*id)).collect();
      assert_eq!(trie.collect(&path(at)), ids, "{at}");
    }
  }

  #[test]
  fn unsubscribe_leaves_the_others() {
    let mut trie = SubTrie::default();
    trie.subscribe(ListenerId(1), &path("a"));
    trie.subscribe(ListenerId(2), &path("a"));
    trie.subscribe(ListenerId(3), &path("b/c"));
    trie.unsubscribe(ListenerId(1), &path("a"));
    trie.unsubscribe(ListenerId(3), &path("b/c"));
    assert_eq!(trie.collect(&path("a")), HashSet::from([ListenerId(2)]));
    assert_eq!(trie.children.len(), 1, "empty nodes go");
  }
}
