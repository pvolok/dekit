//! Who hears of what: the listens, by the part of the list each is on.

use std::collections::{HashMap, HashSet};

use tokio::sync::mpsc::UnboundedSender;

use super::kernel_message::Heard;
use super::sub_trie::{ListenerId, SubTrie};
use super::task_key::{TaskKey, TaskSpaceId};

struct Listener {
  key: TaskKey,
  sender: UnboundedSender<Heard>,
}

#[derive(Default)]
pub struct Listeners {
  scopes: HashMap<TaskSpaceId, SubTrie>,
  listeners: HashMap<ListenerId, Listener>,
  /// Numbers them.
  last: u64,
}

impl Listeners {
  /// Adds a listener, and drops those no one hears any more: one on a
  /// quiet path is never sent anything that would find it gone.
  pub fn add(
    &mut self,
    key: TaskKey,
    sender: UnboundedSender<Heard>,
  ) -> ListenerId {
    let gone: Vec<ListenerId> = (self.listeners.iter())
      .filter(|(_, listener)| listener.sender.is_closed())
      .map(|(id, _)| *id)
      .collect();
    for gone in gone {
      self.remove(gone);
    }
    self.last += 1;
    let id = ListenerId(self.last);
    let scopes = self.scopes.entry(key.space.clone()).or_default();
    scopes.subscribe(id, &key.path);
    self.listeners.insert(id, Listener { key, sender });
    id
  }

  /// The ones that hear of what happens at `key`.
  pub fn at(&self, key: &TaskKey) -> HashSet<ListenerId> {
    match self.scopes.get(&key.space) {
      Some(scopes) => scopes.collect(&key.path),
      None => HashSet::new(),
    }
  }

  pub fn send(&mut self, id: ListenerId, heard: Heard) {
    if let Some(listener) = self.listeners.get(&id)
      && listener.sender.send(heard).is_err()
    {
      self.remove(id);
    }
  }

  fn remove(&mut self, id: ListenerId) {
    if let Some(Listener { key, .. }) = self.listeners.remove(&id)
      && let Some(scopes) = self.scopes.get_mut(&key.space)
    {
      scopes.unsubscribe(id, &key.path);
    }
  }

  #[cfg(test)]
  pub fn len(&self) -> usize {
    self.listeners.len()
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::kernel::task_path::TaskPath;

  #[test]
  fn a_listen_is_on_one_space() {
    let mut listeners = Listeners::default();
    let (sender, _rx) = tokio::sync::mpsc::unbounded_channel();
    let root = TaskKey::default_space(TaskPath::root());
    let id = listeners.add(root, sender);

    let app = TaskKey::default_space(TaskPath::new("app").unwrap());
    assert_eq!(listeners.at(&app), HashSet::from([id]));
    let console =
      TaskKey::new(TaskSpaceId::dekit(), TaskPath::new("console").unwrap());
    assert!(listeners.at(&console).is_empty());
  }
}
