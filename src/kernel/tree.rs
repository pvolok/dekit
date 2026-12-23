//! Where the tasks and folders are listed and what they are called:
//! paths, order, labels, and tags, the selectors that find tasks by
//! them, and which sender may change what.

use std::collections::{HashMap, HashSet};

use super::kernel_message::{
  FolderDef, FolderInfo, FolderSettings, MoveError, MoveTask, Place,
  RegisterError, SpaceSelector, TaskSelector, task_name,
};
use super::path_trie::{Moved, PathConflict, PathTrie};
use super::task::TaskId;
use super::task_key::{TaskKey, TaskSpaceId};
use super::task_path::{TaskPath, glob_matches};

/// A task as the tree has it.
pub struct TaskEntry {
  pub space: TaskSpaceId,
  /// A task without one is in no list, and only its id finds it.
  pub path: Option<TaskPath>,
  pub label: Option<String>,
  pub tags: Vec<String>,
}

impl TaskEntry {
  pub fn key(&self) -> Option<TaskKey> {
    let path = self.path.clone()?;
    Some(TaskKey::new(self.space.clone(), path))
  }
}

struct Folder {
  space: TaskSpaceId,
  path: TaskPath,
  settings: FolderSettings,
}

impl Folder {
  fn key(&self) -> TaskKey {
    TaskKey::new(self.space.clone(), self.path.clone())
  }
}

/// Pathless last; then by space and the place in it, or by id.
pub type ListKey<'a> = (bool, Option<(&'a TaskSpaceId, Vec<usize>)>, TaskId);

#[derive(Default)]
pub struct Tree {
  spaces: HashMap<TaskSpaceId, PathTrie>,
  tasks: HashMap<TaskId, TaskEntry>,
  /// Nodes in the lists beside the tasks; their ids are from the tasks'.
  folders: HashMap<TaskId, Folder>,
  tags: HashMap<String, HashSet<TaskId>>,
}

impl Tree {
  // ---- Reads ----

  pub fn task(&self, id: TaskId) -> Option<&TaskEntry> {
    self.tasks.get(&id)
  }

  pub fn folder(&self, id: TaskId) -> Option<FolderInfo> {
    let folder = self.folders.get(&id)?;
    Some(FolderInfo {
      id,
      space: folder.space.clone(),
      path: folder.path.clone(),
      after: self.before(id),
      settings: folder.settings.clone(),
    })
  }

  /// Whether a task or folder has the id.
  pub fn contains(&self, id: TaskId) -> bool {
    self.tasks.contains_key(&id) || self.folders.contains_key(&id)
  }

  /// Where a task or folder is, if it has a path.
  pub fn key(&self, id: TaskId) -> Option<TaskKey> {
    match self.tasks.get(&id) {
      Some(task) => task.key(),
      None => self.folders.get(&id).map(Folder::key),
    }
  }

  pub fn name(&self, id: TaskId) -> String {
    match self.tasks.get(&id) {
      Some(task) => task_name(id, &task.space, task.path.as_ref()),
      None => task_name(id, &TaskSpaceId::default_space(), None),
    }
  }

  /// The task or folder listed right before this one.
  pub fn before(&self, id: TaskId) -> Option<TaskId> {
    let key = self.key(id)?;
    self.spaces.get(&key.space)?.before(&key.path)
  }

  /// Sorts into list order: what has a path as its space lists it, space
  /// after space, then the others by id.
  pub fn list_key(&self, id: TaskId) -> ListKey<'_> {
    let at = match self.tasks.get(&id) {
      Some(task) => task.path.as_ref().map(|path| (&task.space, path)),
      None => self.folders.get(&id).map(|f| (&f.space, &f.path)),
    };
    let place = at.and_then(|(space, path)| {
      Some((space, self.spaces.get(space)?.position(path)?))
    });
    (place.is_none(), place, id)
  }

  pub fn sort(&self, ids: &mut [TaskId]) {
    ids.sort_by_cached_key(|id| self.list_key(*id));
  }

  /// Every task and folder at or under `key`, in list order.
  pub fn at_or_under(&self, key: &TaskKey) -> Vec<TaskId> {
    let paths = self.spaces.get(&key.space).into_iter();
    let nodes = paths.flat_map(|paths| paths.nodes(&key.path));
    nodes.map(|(_, id)| id).collect()
  }

  /// The folders in a space, or in all, in list order.
  pub fn folders(&self, space: &SpaceSelector) -> Vec<FolderInfo> {
    let mut ids: Vec<TaskId> = (self.folders.iter())
      .filter(|(_, folder)| space.selects(&folder.space))
      .map(|(id, _)| *id)
      .collect();
    self.sort(&mut ids);
    ids.into_iter().filter_map(|id| self.folder(id)).collect()
  }

  // ---- Selectors ----

  /// The spaces a selector is about.
  fn selected<'a>(
    &'a self,
    space: &'a SpaceSelector,
  ) -> impl Iterator<Item = &'a PathTrie> {
    let one = match space {
      SpaceSelector::One(space) => self.spaces.get(space),
      SpaceSelector::Any => None,
    };
    let any = match space {
      SpaceSelector::One(_) => None,
      SpaceSelector::Any => Some(self.spaces.values()),
    };
    one.into_iter().chain(any.into_iter().flatten())
  }

  pub fn matching(&self, selector: &TaskSelector) -> Vec<TaskId> {
    match selector {
      TaskSelector::Id(id) => match self.tasks.contains_key(id) {
        true => vec![*id],
        false => Vec::new(),
      },
      TaskSelector::Glob(space, pattern) => self
        .selected(space)
        .flat_map(|paths| paths.glob(pattern))
        .map(|(_, id)| id)
        .collect(),
      TaskSelector::Tag(space, tag) => {
        let tagged = self.tags.get(tag).into_iter().flatten().copied();
        tagged
          .filter(|id| space.selects(&self.tasks[id].space))
          .collect()
      }
    }
  }

  /// The tasks a dep's selectors match, each once, refused when one
  /// matches nothing.
  pub fn matching_deps(
    &self,
    selectors: &[TaskSelector],
  ) -> Result<Vec<TaskId>, RegisterError> {
    let mut deps = Vec::new();
    for selector in selectors {
      let ids = self.matching(selector);
      if ids.is_empty() {
        return Err(RegisterError::MissingDep(selector.clone()));
      }
      for id in ids {
        if !deps.contains(&id) {
          deps.push(id);
        }
      }
    }
    Ok(deps)
  }

  /// The matches the sender may change.
  pub fn mutable_matching(
    &self,
    sender: TaskId,
    selector: &TaskSelector,
  ) -> Vec<TaskId> {
    let mut ids = self.matching(selector);
    ids.retain(|id| self.can_mutate(sender, *id));
    ids
  }

  /// What a removal takes away, as tasks and folders: the tasks the
  /// selector matches, and for a glob each group and folder it matches
  /// with every task and folder under it; for a folder's id, the folder
  /// with what is under it. The ones the sender may change, each once.
  pub fn removal(
    &self,
    sender: TaskId,
    selector: &TaskSelector,
  ) -> (Vec<TaskId>, Vec<TaskId>) {
    let mut ids = match selector {
      TaskSelector::Id(id) => match self.folders.get(id) {
        Some(folder) => self.at_or_under(&folder.key()),
        None => self.matching(selector),
      },
      TaskSelector::Glob(space, pattern) => {
        let taken = |path: &TaskPath| {
          std::iter::successors(Some(path.clone()), TaskPath::parent)
            .any(|at| !at.is_root() && glob_matches(pattern, at.as_str()))
        };
        let paths = self.selected(space);
        let nodes = paths.flat_map(|paths| paths.nodes(&TaskPath::root()));
        let taken = nodes.filter(|(path, _)| taken(path));
        taken.map(|(_, id)| id).collect()
      }
      TaskSelector::Tag(_, _) => self.matching(selector),
    };
    ids.retain(|id| self.can_mutate(sender, *id));
    ids.into_iter().partition(|id| self.tasks.contains_key(id))
  }

  // ---- Permissions ----

  /// A reserved space is changed only from within.
  pub fn can_register(&self, sender: TaskId, space: &TaskSpaceId) -> bool {
    !space.is_reserved()
      || self.tasks.get(&sender).is_some_and(|t| t.space == *space)
  }

  /// Whether the sender may change the task or folder, if it is there.
  pub fn can_mutate(&self, sender: TaskId, id: TaskId) -> bool {
    let task = self.tasks.get(&id).map(|task| &task.space);
    let space = task.or_else(|| self.folders.get(&id).map(|f| &f.space));
    space.is_some_and(|space| self.can_register(sender, space))
  }

  // ---- Changes ----

  fn paths(&mut self, space: &TaskSpaceId) -> &mut PathTrie {
    self
      .spaces
      .entry(space.clone())
      .or_insert_with(PathTrie::new)
  }

  /// Why a task or folder can't go at `key`.
  fn conflict(&self, key: TaskKey, conflict: PathConflict) -> RegisterError {
    match conflict {
      PathConflict::Taken(id) if self.folders.contains_key(&id) => {
        RegisterError::FolderAt(key)
      }
      PathConflict::Taken(_) => RegisterError::PathTaken(key),
      PathConflict::Nested(other) => {
        let other = TaskKey::new(key.space.clone(), other);
        RegisterError::PathNested(key, other)
      }
    }
  }

  /// Refuses a path no new task can go at.
  pub fn check_free(&self, key: &TaskKey) -> Result<(), RegisterError> {
    let Some(paths) = self.spaces.get(&key.space) else {
      return Ok(());
    };
    paths
      .check_free(&key.path)
      .map_err(|conflict| self.conflict(key.clone(), conflict))
  }

  /// Lists a task, untagged. Its id is not taken.
  pub fn insert(
    &mut self,
    id: TaskId,
    space: TaskSpaceId,
    path: Option<TaskPath>,
    place: &Place,
    label: Option<String>,
  ) -> Result<(), RegisterError> {
    let task = TaskEntry {
      space,
      path,
      label,
      tags: Vec::new(),
    };
    if let Some(key) = task.key()
      && let Err(conflict) = self.paths(&key.space).insert(&key.path, id, place)
    {
      return Err(self.conflict(key, conflict));
    }
    self.tasks.insert(id, task);
    Ok(())
  }

  /// Takes a task away; returns where it was, if it had a path.
  pub fn remove(&mut self, id: TaskId) -> Option<TaskKey> {
    self.set_tags(id, Vec::new());
    let key = self.tasks.remove(&id)?.key()?;
    self.paths(&key.space).remove(&key.path);
    Some(key)
  }

  pub fn insert_folder(&mut self, def: FolderDef) -> Result<(), RegisterError> {
    if self.contains(def.id) {
      return Err(RegisterError::IdTaken);
    }
    let folder = Folder {
      space: def.space,
      path: def.path,
      settings: def.settings,
    };
    let paths = self.paths(&folder.space);
    if let Err(conflict) = paths.insert_folder(&folder.path, def.id, &def.place)
    {
      return Err(self.conflict(folder.key(), conflict));
    }
    self.folders.insert(def.id, folder);
    Ok(())
  }

  /// Takes a folder away, leaving what is under it; returns where it was.
  pub fn remove_folder(&mut self, id: TaskId) -> Option<TaskKey> {
    let key = self.folders.remove(&id)?.key();
    self.paths(&key.space).remove_folder(&key.path);
    Some(key)
  }

  pub fn set_folder(&mut self, id: TaskId, settings: FolderSettings) -> bool {
    match self.folders.get_mut(&id) {
      Some(folder) => {
        folder.settings = settings;
        true
      }
      None => false,
    }
  }

  /// Holds a path's place in the list until a task or folder is inserted
  /// there, or `prune` drops it.
  pub fn hold(&mut self, key: &TaskKey, place: &Place) {
    self.paths(&key.space).place(&key.path, place);
  }

  pub fn prune(&mut self, key: &TaskKey) {
    self.paths(&key.space).prune(&key.path);
  }

  /// Moves the tasks and folders at or under a path; returns them in
  /// their new list order.
  pub fn move_nodes(
    &mut self,
    req: &MoveTask,
  ) -> Result<Vec<Moved>, MoveError> {
    let paths = self.paths(&req.space);
    let moved = paths.move_node(&req.from, &req.to, &req.place)?;
    for m in &moved {
      if let Some(task) = self.tasks.get_mut(&m.id) {
        task.path = Some(m.to.clone());
      } else if let Some(folder) = self.folders.get_mut(&m.id) {
        folder.path = m.to.clone();
      }
    }
    Ok(moved)
  }

  /// Returns whether the label changed.
  pub fn set_label(&mut self, id: TaskId, label: Option<String>) -> bool {
    match self.tasks.get_mut(&id) {
      Some(task) if task.label != label => {
        task.label = label;
        true
      }
      Some(_) | None => false,
    }
  }

  /// Returns whether the tags changed.
  pub fn set_tags(&mut self, id: TaskId, tags: Vec<String>) -> bool {
    let Some(task) = self.tasks.get_mut(&id) else {
      return false;
    };
    let old = std::mem::replace(&mut task.tags, tags);
    for tag in &old {
      if let Some(tagged) = self.tags.get_mut(tag) {
        tagged.remove(&id);
        if tagged.is_empty() {
          self.tags.remove(tag);
        }
      }
    }
    for tag in &task.tags {
      self.tags.entry(tag.clone()).or_default().insert(id);
    }
    old != task.tags
  }
}
