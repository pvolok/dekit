//! A reload: the config on disk taken into the runner. A config task is
//! known by its path. One the config changed takes its entry as it is now
//! for its base, with what is set here kept over it; one new in the config
//! is added, and one gone from it removed. A change not taken leaves the
//! task as it is, and is offered again. A plan only reads; carrying it out
//! is what changes the tasks and the base.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_yaml::Value;

use crate::command::{Command, CommandError, execute};
use crate::config::config::{Config, Entry};
use crate::kernel::kernel_message::{
  FolderDef, FolderInfo, KernelCommand, Place, Rebase, Registration, Reload,
  TaskContext, TaskDescription, TaskSelector,
};
use crate::kernel::path_trie::PathTrie;
use crate::kernel::task::TaskId;
use crate::kernel::task_key::TaskSpaceId;
use crate::kernel::task_path::{TaskPath, is_at_or_under, overlaps};
use crate::project::Project;
use crate::spec::{Base, BaseEntry, Def, Source, TaskLayer};
use crate::target::Target;
use crate::task::config_tasks::{
  check_deps, config_base, config_task_registration,
};

/// Result of `reload`: what the config on disk would change, whether it
/// was carried out, and what failed then.
#[derive(Deserialize, Serialize)]
pub struct ReloadResult {
  pub plan: Plan,
  pub applied: bool,
  #[serde(default)]
  pub errors: Vec<String>,
}

/// The runner's tasks and folders in the default space, in list order,
/// the tasks with their definitions: what a reload compares the config
/// with.
#[derive(Clone, Debug, Default)]
pub struct Live {
  pub tasks: Vec<TaskDescription>,
  pub folders: Vec<FolderInfo>,
}

impl Live {
  pub async fn read(pc: &TaskContext) -> Live {
    let folders = pc.folders(TaskSpaceId::default_space());
    let (tasks, folders) = tokio::join!(describe(pc), folders);
    Live { tasks, folders }
  }

  /// The tasks that have a path, by it.
  pub fn by_path(&self) -> HashMap<&str, &TaskDescription> {
    let tasks = self.tasks.iter();
    tasks
      .filter_map(|task| Some((task.info.path.as_ref()?.as_str(), task)))
      .collect()
  }

  /// The task at a path, or the folder at one that ends in `/`.
  fn id(&self, path: &str) -> Option<TaskId> {
    if path.ends_with('/') {
      return folder_at(&self.folders, path).map(|folder| folder.id);
    }
    let named = |task: &&TaskDescription| {
      task
        .info
        .path
        .as_ref()
        .is_some_and(|at| at.as_str() == path)
    };
    self.tasks.iter().find(named).map(|task| task.info.id)
  }

  /// Where the entries of a config are here, by their paths, a folder's
  /// ending in `/`: an entry is the task at its path or, with none there,
  /// the one made from it that was moved. One moved to where the config
  /// `has` another entry is that one's.
  pub fn placed(&self, has: impl Fn(&str) -> bool) -> HashMap<String, String> {
    let tasks = self.tasks.iter().filter_map(|task| {
      Some((task.origin.as_ref()?, task.info.path.as_ref()?.to_string()))
    });
    let folders = self.folders.iter().filter_map(|folder| {
      let origin = folder.settings.origin.as_ref()?;
      Some((origin, format!("{}/", folder.path)))
    });
    let mut placed: HashMap<String, String> = tasks
      .chain(folders)
      .filter(|(_, path)| !has(path))
      .map(|(origin, path)| (origin.entry_path(), path))
      .collect();
    placed.extend(self.paths().into_iter().map(|path| (path.clone(), path)));
    placed
  }

  /// The paths of the tasks and folders, in list order, a folder's ending
  /// in `/`.
  pub fn paths(&self) -> Vec<String> {
    let mut listed: Vec<(TaskId, Option<String>)> = self
      .tasks
      .iter()
      .map(|task| {
        (task.info.id, task.info.path.as_ref().map(|p| p.to_string()))
      })
      .collect();
    // In list order, so what each is after is in already.
    for folder in &self.folders {
      let at = folder.after.map_or(0, |after| {
        let at = listed.iter().position(|(id, _)| *id == after);
        at.map_or(listed.len(), |at| at + 1)
      });
      listed.insert(at, (folder.id, Some(format!("{}/", folder.path))));
    }
    listed.into_iter().filter_map(|(_, path)| path).collect()
  }
}

/// What a reload would change. Sent as `reload` replies with it; what
/// carrying it out takes stays here.
#[derive(Clone, Deserialize, Serialize)]
pub struct Plan {
  pub changes: Vec<Change>,
  /// The config reordered its tasks.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub order: Option<OrderChange>,
  #[serde(skip, default = "no_config")]
  pub config: Arc<Config>,
  /// The base planned from.
  #[serde(skip)]
  base: Base,
  /// What is here, for what is in the way of a new task: the paths of the
  /// tasks and folders, a folder's ending in `/`.
  #[serde(skip)]
  here: Vec<String>,
}

fn no_config() -> Arc<Config> {
  Arc::new(Config::make_default())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Change {
  pub kind: ChangeKind,
  /// The task's path, here and in the config; a folder's ends in `/`.
  pub path: String,
  /// For a changed task, what changed in the config; for one of the
  /// runner's own now in the config, what stays otherwise here.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub fields: Vec<Field>,
  /// Whether the change is taken.
  pub apply: bool,
  /// Why it is not taken unless asked.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub reason: Option<Reason>,
  /// Taken, and carrying it out failed: a reload offers it again.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub failed: bool,
  /// For a new task: the task in its way, as the changes taken stand,
  /// and whether it was taken before that.
  #[serde(skip)]
  in_the_way: Option<(String, bool)>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChangeKind {
  /// New in the config.
  Added,
  Changed,
  /// Gone from the config.
  Removed,
  /// Removed here, and still in the config.
  RemovedHere,
  /// The runner's own, and the config has an entry at its path now:
  /// taken, it is a config task, with what was set here kept.
  Written,
}

impl ChangeKind {
  /// What taking it does to the tasks, as a diff marks it.
  pub fn mark(self) -> &'static str {
    match self {
      ChangeKind::Added | ChangeKind::RemovedHere => "+",
      ChangeKind::Removed => "-",
      ChangeKind::Changed => "~",
      ChangeKind::Written => "=",
    }
  }
}

/// Why a change is not taken unless asked. On the wire a word, or
/// `{in-the-way: <path>}`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reason {
  /// Removed here, and still in the config.
  RemovedHere,
  /// Gone from the config, and changed here.
  ChangedHere,
  /// Gone from the config, and running.
  Running,
  /// A task here is at or across the new task's path.
  InTheWay(String),
}

impl Reason {
  /// In words, for a list.
  pub fn text(&self) -> String {
    match self {
      Reason::RemovedHere => "removed here".to_string(),
      Reason::ChangedHere => "changed here".to_string(),
      Reason::Running => "running".to_string(),
      Reason::InTheWay(path) => format!("{path} is in the way"),
    }
  }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Field {
  /// A spec key, or `env.NAME`.
  pub key: String,
  /// What the config said before, and says now.
  pub was: Option<Value>,
  pub config: Option<Value>,
  /// The task has something else set here, which stays.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub kept: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct OrderChange {
  pub apply: bool,
  /// Reordered here too.
  pub conflict: bool,
}

impl Change {
  fn new(kind: ChangeKind, path: String) -> Change {
    Change {
      kind,
      path,
      fields: Vec::new(),
      apply: true,
      reason: None,
      failed: false,
      in_the_way: None,
    }
  }

  /// Not taken unless asked, if there is a reason.
  fn unless(mut self, reason: Option<Reason>) -> Change {
    self.apply = reason.is_none();
    self.reason = reason;
    self
  }

  /// Whether it is a folder's entry that changed.
  pub fn is_folder(&self) -> bool {
    self.path.ends_with('/')
  }

  /// Whether it adds what is not here.
  fn adds(&self) -> bool {
    matches!(self.kind, ChangeKind::Added | ChangeKind::RemovedHere)
  }
}

impl Plan {
  /// Whether the config on disk is the one taken in. What was only
  /// removed here does not count.
  pub fn is_taken_in(&self) -> bool {
    let mut changes = self.changes.iter();
    self.order.is_none() && changes.all(|c| c.kind == ChangeKind::RemovedHere)
  }

  /// How many changes the config has for the runner.
  pub fn len(&self) -> usize {
    self.changes.len() + usize::from(self.order.is_some())
  }

  /// Takes or leaves a change, and what is in the way of a new task with
  /// it.
  pub fn set_apply(&mut self, index: usize, apply: bool) {
    if let Some(change) = self.changes.get_mut(index) {
      change.apply = apply;
      self.check_the_way();
    }
  }

  /// Takes every change and the order but the new tasks a task here is
  /// in the way of; or, when those are what is taken, leaves them all.
  pub fn toggle_all(&mut self) {
    let mut changes = self.changes.iter();
    let all = changes.all(|c| c.apply || c.in_the_way.is_some())
      && self.order.as_ref().is_none_or(|order| order.apply);
    for change in &mut self.changes {
      change.apply = !all;
    }
    if let Some(order) = &mut self.order {
      order.apply = !all;
    }
    self.check_the_way();
    for change in &mut self.changes {
      change.apply = !all && change.in_the_way.is_none();
    }
  }

  /// Takes what `chosen`, a plan made before and answered, took, each
  /// change by its kind and path. A change it does not list was not seen,
  /// and is left.
  pub fn take_choices(&mut self, chosen: &Plan) {
    for change in &mut self.changes {
      let mut seen = chosen.changes.iter();
      change.apply = seen.any(|was| {
        was.kind == change.kind && was.path == change.path && was.apply
      });
    }
    if let Some(order) = &mut self.order {
      order.apply = chosen.order.as_ref().is_some_and(|order| order.apply);
    }
    self.check_the_way();
  }

  fn change(&self, path: &str) -> Option<&Change> {
    self.changes.iter().find(|change| change.path == path)
  }

  /// Marks each new task that a task here would be in the way of, once
  /// the changes taken are carried out: the kernel would refuse it. One
  /// that comes to be in the way is left; one no longer in the way is
  /// taken again if it was before. A task removed is not in the way.
  fn check_the_way(&mut self) {
    let gone: HashSet<&str> = self
      .changes
      .iter()
      .filter(|change| change.kind == ChangeKind::Removed && change.apply)
      .map(|change| change.path.as_str())
      .collect();
    let here: Vec<String> = self
      .here
      .iter()
      .filter(|path| !gone.contains(path.as_str()))
      .cloned()
      .collect();
    for change in self.changes.iter_mut().filter(|change| change.adds()) {
      // A folder holds tasks: a task at it or above it is in its way, as
      // is a folder at it; a folder is in a task's way at it or under it.
      let blocks = |path: &&String| {
        let new = change.path.trim_end_matches('/');
        match (change.is_folder(), path.strip_suffix('/')) {
          (true, None) => is_at_or_under(new, path),
          (true, Some(folder)) => folder == new,
          (false, None) => overlaps(path, new),
          (false, Some(folder)) => is_at_or_under(folder, new),
        }
      };
      let in_the_way = here.iter().find(blocks).cloned();
      if in_the_way.as_ref() == change.in_the_way.as_ref().map(|(path, _)| path)
      {
        continue;
      }
      let was = change.in_the_way.take();
      match in_the_way {
        Some(path) => {
          change.reason = Some(Reason::InTheWay(path.clone()));
          let taken = was.map_or(change.apply, |(_, taken)| taken);
          change.in_the_way = Some((path, taken));
          change.apply = false;
        }
        None => {
          let removed_here = change.kind == ChangeKind::RemovedHere;
          change.reason = removed_here.then_some(Reason::RemovedHere);
          change.apply = was.is_some_and(|(_, taken)| taken);
        }
      }
    }
  }
}

/// The default space's tasks with their definitions, in list order.
pub async fn describe(pc: &TaskContext) -> Vec<TaskDescription> {
  pc.describe(TaskSelector::all()).await
}

/// What a reload to `config` would change, with the default choices.
pub fn plan(config: Arc<Config>, base: &Base, live: &Live) -> Plan {
  let tasks = live.by_path();
  let entries = config_base(&config);
  let placed = live.placed(|path| entries.contains(path));
  let mut changes = Vec::new();
  for cfg in config.tasks.iter().filter(|cfg| cfg.source.is_some()) {
    let task = placed.get(&cfg.path).and_then(|at| tasks.get(at.as_str()));
    let Some((task, def)) = task.and_then(|t| Some((t, t.def.as_ref()?)))
    else {
      changes.push(missing(base, cfg.path.clone()));
      continue;
    };
    let entry = cfg.placed(&placed).flat(&config.defaults);
    let kind = match task.origin {
      Some(_) => ChangeKind::Changed,
      None => ChangeKind::Written,
    };
    let mut fields = fields(kind, def, entry);
    // Its entry has another path now: the one it was moved to here.
    if let Some(was) = task.origin.as_ref().map(Source::entry_path)
      && was != cfg.path
    {
      let field = Field {
        key: "path".into(),
        was: Some(was.into()),
        config: Some(cfg.path.as_str().into()),
        kept: false,
      };
      fields.insert(0, field);
    }
    if kind == ChangeKind::Written || !fields.is_empty() {
      let change = Change::new(kind, cfg.path.clone());
      changes.push(Change { fields, ..change });
    }
  }
  let in_config: HashSet<&String> = entries
    .paths()
    .filter_map(|path| placed.get(path))
    .collect();
  for task in live.tasks.iter().filter(|task| task.origin.is_some()) {
    let Some(path) = &task.info.path else {
      continue;
    };
    let path = path.to_string();
    if in_config.contains(&path) {
      continue;
    }
    let reason = if !task.changed_here().is_empty() {
      Some(Reason::ChangedHere)
    } else {
      task.info.state.is_active().then_some(Reason::Running)
    };
    let change = Change::new(ChangeKind::Removed, path);
    changes.push(change.unless(reason));
  }
  plan_folders(&config, base, &live.folders, &placed, &mut changes);
  let here = live.paths();
  let entries: Vec<String> = entries.paths().map(String::from).collect();
  let taken: Vec<String> = base.paths().map(String::from).collect();
  let mut plan = Plan {
    order: order_change(&entries, &taken, &here),
    config,
    changes,
    base: base.clone(),
    here,
  };
  plan.check_the_way();
  plan
}

/// The change for an entry that is not here: new, or removed here if the
/// base has it.
fn missing(base: &Base, path: String) -> Change {
  match base.contains(&path) {
    true => Change::new(ChangeKind::RemovedHere, path)
      .unless(Some(Reason::RemovedHere)),
    false => Change::new(ChangeKind::Added, path),
  }
}

/// What a task's entry says otherwise than it did, or for one of the
/// runner's own what it goes on having otherwise than its entry.
fn fields(kind: ChangeKind, def: &Def, entry: TaskLayer) -> Vec<Field> {
  let entry = Arc::new(entry);
  // One the new base makes no sense with is refused when carried out.
  let next = def.rebase(entry.clone()).ok();
  let next = next.as_ref().map_or(&*entry, Def::flat);
  let keys = match kind {
    ChangeKind::Written => entry.changed_keys(next),
    _ => def.base().changed_keys(&entry),
  };
  let field = |key: String| Field {
    was: def.base().edit_value(&key),
    config: entry.edit_value(&key),
    kept: next.edit_value(&key) != entry.edit_value(&key),
    key,
  };
  keys.into_iter().map(field).collect()
}

/// The changes to the folders, of the same kinds as the tasks'. Taking
/// one away leaves what is under it.
fn plan_folders(
  config: &Config,
  base: &Base,
  folders: &[FolderInfo],
  placed: &HashMap<String, String>,
  changes: &mut Vec<Change>,
) {
  let mut in_config: HashSet<&str> = HashSet::new();
  for entry in config.folders.iter().filter(|entry| entry.source.is_some()) {
    let path = format!("{}/", entry.path);
    let folder = placed.get(&path).and_then(|at| folder_at(folders, at));
    let Some(folder) = folder else {
      changes.push(missing(base, path));
      continue;
    };
    in_config.insert(folder.path.as_str());
    if folder.settings.origin.is_none() {
      changes.push(Change::new(ChangeKind::Written, path));
      continue;
    }
    let was = base.folder(&path).map_or(entry.collapsed, |f| f.collapsed);
    // Folded or not here: what the entry says is taken only as it changes.
    if entry.collapsed == was || entry.collapsed == folder.settings.collapsed {
      continue;
    }
    let value = |collapsed: bool| collapsed.then_some(Value::Bool(true));
    changes.push(Change {
      fields: vec![Field {
        key: "collapsed".into(),
        was: value(was),
        config: value(entry.collapsed),
        kept: false,
      }],
      ..Change::new(ChangeKind::Changed, path)
    });
  }
  for folder in folders {
    let path = folder.path.as_str();
    if folder.settings.origin.is_some() && !in_config.contains(path) {
      changes.push(Change::new(ChangeKind::Removed, format!("{path}/")));
    }
  }
}

/// The folder at a path that ends in `/`.
fn folder_at<'a>(
  folders: &'a [FolderInfo],
  path: &str,
) -> Option<&'a FolderInfo> {
  let path = path.strip_suffix('/')?;
  folders.iter().find(|folder| folder.path.as_str() == path)
}

/// The paths of entries as a list shows them: each group where its first
/// entry is.
pub fn listed(paths: &[String]) -> Vec<String> {
  let mut trie = PathTrie::new();
  for (i, path) in paths.iter().enumerate() {
    if let Ok(at) = TaskPath::new(path.trim_end_matches('/')) {
      let _ = match path.ends_with('/') {
        true => trie.insert_folder(&at, TaskId(i), &Place::Last),
        false => trie.insert(&at, TaskId(i), &Place::Last),
      };
    }
  }
  let nodes = trie.nodes(&TaskPath::root()).into_iter();
  nodes.map(|(_, TaskId(i))| paths[i].clone()).collect()
}

/// The config's order of its tasks and folders, if it changed it, from
/// the paths in each order.
fn order_change(
  order: &[String],
  base: &[String],
  here: &[String],
) -> Option<OrderChange> {
  let lists = [listed(order), listed(base), here.to_vec()];
  let common = |list: &Vec<String>| -> Vec<String> {
    let everywhere = |path: &&String| lists.iter().all(|l| l.contains(path));
    list.iter().filter(everywhere).cloned().collect()
  };
  let [in_config, in_base, in_here] = [0, 1, 2].map(|i| common(&lists[i]));
  if in_config == in_base || in_here == in_config {
    return None;
  }
  let conflict = in_here != in_base;
  Some(OrderChange {
    apply: !conflict,
    conflict,
  })
}

/// Carries the plan out, marking the changes that failed, and takes the
/// config in as the base (`carried_out`). Returns what failed. Refused,
/// with no change, when a task would wait for itself by what the config
/// says and what is changed here.
pub async fn apply(
  pc: &TaskContext,
  project: &Project,
  plan: &mut Plan,
) -> anyhow::Result<Vec<String>> {
  let _syncing = project.syncing().await;
  let live = Live::read(pc).await;
  let mut failed: Vec<(String, String)> = Vec::new();
  let mut done = |path: &str, result: Result<(), String>| {
    if let Err(err) = result {
      failed.push((path.to_string(), err));
    }
  };
  let taken = |kind| {
    let changes = plan.changes.iter();
    changes.filter(move |change| change.kind == kind && change.apply)
  };
  let (gone, removed): (Vec<&str>, Vec<TaskId>) = taken(ChangeKind::Removed)
    .filter_map(|change| Some((change.path.as_str(), live.id(&change.path)?)))
    .unzip();

  let in_config = config_base(&plan.config);
  let placed = live.placed(|path| in_config.contains(path));
  let entries = plan.config.entries();
  let entries = entries.iter().filter(|entry| entry.source().is_some());
  // The folders first: a new task under one is listed in it.
  let (folders, tasks): (Vec<&Entry>, Vec<&Entry>) =
    entries.partition(|entry| matches!(entry, Entry::Folder(_)));

  // What is there, as the reload leaves it.
  let mut there: HashSet<String> = live.paths().into_iter().collect();
  there.retain(|path| !gone.contains(&path.as_str()));
  let (mut new, mut added) = (Vec::new(), Vec::new());
  for entry in folders.iter().chain(&tasks) {
    let path = entry.path();
    let taken = plan.change(&path).is_some_and(|c| c.apply && c.adds());
    // One there by now, as another reload added it meanwhile, is in.
    if !taken || there.contains(&path) {
      continue;
    }
    let place = place_in(&plan.config, &there, &path);
    match registration(pc, &plan.config, entry, &placed, place) {
      Ok(registration) => {
        there.insert(path.clone());
        new.push(path);
        added.push(registration);
      }
      Err(err) => done(&path, Err(err)),
    }
  }
  let (changed, rebased): (Vec<String>, Vec<Rebase>) =
    rebases(plan, &live, &placed).into_iter().unzip();

  let reload = Reload {
    removed,
    added,
    rebased,
  };
  let (tx, rx) = tokio::sync::oneshot::channel();
  pc.send(KernelCommand::Reload(Box::new(reload), tx));
  let reloaded = rx.await.context("the kernel has stopped")??;
  for (path, removed) in gone.iter().zip(reloaded.removed) {
    done(path, removed.then_some(()).ok_or("it is gone".to_string()));
  }
  for (path, result) in new.iter().zip(reloaded.added) {
    if result.is_err() {
      there.remove(path);
    }
    done(path, result.map_err(|err| err.to_string()));
  }
  for (path, result) in changed.iter().zip(reloaded.rebased) {
    done(path, result.map_err(|err| err.to_string()));
  }

  for entry in &folders {
    let Entry::Folder(entry) = entry else {
      continue;
    };
    let path = format!("{}/", entry.path);
    let folder = placed.get(&path);
    let Some(folder) = folder.and_then(|at| folder_at(&live.folders, at))
    else {
      continue;
    };
    let mut settings = entry.settings();
    match plan.change(&path) {
      Some(change) if change.apply => (),
      Some(_) => continue,
      // Folded or not as it is here: no change, but its file may be.
      None => settings.collapsed = folder.settings.collapsed,
    }
    if settings != folder.settings {
      let set = KernelCommand::SetFolder;
      let result = ack(pc, |ack| set(folder.id, settings, ack)).await;
      done(&path, result);
    }
  }

  if plan.order.as_ref().is_some_and(|order| order.apply) {
    for (path, place) in config_order(&plan.config, &there) {
      let command = Command::Move {
        target: Target::glob(path.as_str()),
        to: None,
        place,
      };
      // An order that no longer fits what is here is left as it is.
      match execute(pc, &plan.config, &command).await {
        Ok(_) | Err(CommandError::Move(_)) => (),
        Err(err) => done(path.as_str(), Err(err.to_string())),
      }
    }
  }

  for change in &mut plan.changes {
    change.failed = failed.iter().any(|(path, _)| *path == change.path);
  }
  project.reloaded(plan.config.clone(), carried_out(plan));
  let failed = failed.into_iter();
  Ok(failed.map(|(path, err)| format!("{path}: {err}")).collect())
}

/// Sends a command that answers with how many it changed.
async fn ack(
  pc: &TaskContext,
  command: impl FnOnce(Option<tokio::sync::oneshot::Sender<usize>>) -> KernelCommand,
) -> Result<(), String> {
  let (tx, rx) = tokio::sync::oneshot::channel();
  pc.send(command(Some(tx)));
  match rx.await.unwrap_or(0) {
    0 => Err("it is gone".to_string()),
    _ => Ok(()),
  }
}

/// What adds an entry of the config, idle.
fn registration(
  pc: &TaskContext,
  config: &Config,
  entry: &Entry<'_>,
  placed: &HashMap<String, String>,
  place: Place,
) -> Result<Registration, String> {
  let id = pc.alloc_id();
  Ok(match entry {
    Entry::Folder(folder) => Registration::Folder(FolderDef {
      id,
      space: TaskSpaceId::default_space(),
      path: TaskPath::new(&folder.path).map_err(|err| err.to_string())?,
      place,
      settings: folder.settings(),
    }),
    Entry::Task(cfg) => {
      let cfg = cfg.placed(placed);
      let task = config_task_registration(config, &cfg, id, false);
      let mut task = task.map_err(|err| format!("{err:#}"))?;
      task.def.place = place;
      Registration::Task(Box::new(task))
    }
  })
}

/// The config tasks here that take their entry as it is now for their
/// base, each with its path: those whose change is taken, and those with
/// no change to take, as the entry may be in another file. One changed
/// since the plan was made is left for the next.
fn rebases(
  plan: &Plan,
  live: &Live,
  placed: &HashMap<String, String>,
) -> Vec<(String, Rebase)> {
  let tasks = live.by_path();
  let rebase = |cfg: &crate::config::task::ConfigTask| {
    let origin = cfg.source.clone()?;
    let task = tasks.get(placed.get(&cfg.path)?.as_str())?;
    let def = task.def.as_ref()?;
    let base = cfg.placed(placed).flat(&plan.config.defaults);
    let take = match plan.change(&cfg.path) {
      Some(change) => change.apply && !change.adds(),
      None => {
        let (is, was) = (Some(&origin), task.origin.as_ref());
        was.is_some()
          && (is != was || def.base().as_ref() != &base)
          && def.base().changed_keys(&base).is_empty()
      }
    };
    let rebase = Rebase {
      id: task.info.id,
      origin,
      base: Arc::new(base),
    };
    take.then(|| (cfg.path.clone(), rebase))
  };
  plan.config.tasks.iter().filter_map(rebase).collect()
}

/// Where a new task or folder is listed: right after the nearest entry
/// before it in the config that is there and beside it. With none, all
/// that is beside it comes after it.
fn place_in(config: &Config, there: &HashSet<String>, path: &str) -> Place {
  let at = |path: &str| TaskPath::new(path.trim_end_matches('/')).ok();
  let parent = at(path).and_then(|path| path.parent());
  let base = config_base(config);
  let before: Vec<&str> = base.paths().take_while(|p| *p != path).collect();
  let mut beside = before
    .into_iter()
    .rev()
    .filter(|path| there.contains(*path))
    .filter_map(at)
    .filter(|path| path.parent() == parent);
  beside.next().map_or(Place::First, Place::After)
}

/// Each config task there, and each group the first time one of its tasks
/// comes, with its place: right after what came before it beside it.
fn config_order(
  config: &Config,
  there: &HashSet<String>,
) -> Vec<(TaskPath, Place)> {
  let mut last: HashMap<TaskPath, TaskPath> = HashMap::new();
  let mut placed: HashSet<TaskPath> = HashSet::new();
  let mut order = Vec::new();
  for path in config_base(config).paths().filter(|p| there.contains(*p)) {
    let path = TaskPath::new(path.trim_end_matches('/')).ok();
    let mut from_top: Vec<TaskPath> =
      std::iter::successors(path, TaskPath::parent)
        .take_while(|path| !path.is_root())
        .collect();
    from_top.reverse();
    for path in from_top {
      if !placed.insert(path.clone()) {
        continue;
      }
      let parent = path.parent().unwrap_or_else(TaskPath::root);
      let before = last.insert(parent, path.clone());
      order.push((path, before.map_or(Place::First, Place::After)));
    }
  }
  order
}

/// The base a plan carried out leaves: each entry the config has, but for
/// one not taken in, which a reload offers again. A folder whose change
/// is not stays as it was.
fn carried_out(plan: &Plan) -> Base {
  let config = config_base(&plan.config);
  let entry = |entry: &BaseEntry| {
    let path = entry.source.entry_path();
    let change = plan.change(&path);
    let Some(change) = change.filter(|c| !c.apply || c.failed) else {
      return Some(entry.clone());
    };
    match change.kind {
      ChangeKind::Added | ChangeKind::Written => None,
      _ => Some(BaseEntry {
        source: entry.source.clone(),
        spec: entry.spec.and(plan.base.folder(&path).copied()),
      }),
    }
  };
  config.entries().filter_map(entry).collect()
}

/// Loads the config and plans a reload against the runner's tasks, all as
/// they stand together. A config the runner would not start with is
/// refused.
pub async fn plan_reload(
  pc: &TaskContext,
  project: &Arc<Project>,
) -> anyhow::Result<Plan> {
  let _syncing = project.syncing().await;
  let (config, live) = tokio::join!(project.load_blocking(), Live::read(pc));
  let config = config?;
  check_deps(&config)?;
  Ok(plan(Arc::new(config), &project.base(), &live))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::command::execute;
  use crate::config::folder::FolderConfig;
  use crate::kernel::kernel::Kernel;
  use crate::kernel::kernel_message::FolderSettings;
  use crate::spec::FolderSpec;
  use crate::tasks_diff::tasks_diff;
  use crate::test_util::{config_task, live_with, source, spec};

  fn config(tasks: &[(&str, &str)]) -> Arc<Config> {
    let mut config = Config::make_default();
    config.runner = Some(crate::runner::RunnerSpec {
      kind: crate::runner::RunnerKind::Project,
      root: std::path::PathBuf::from("/p"),
    });
    let tasks = tasks.iter().map(|(path, yaml)| config_task(path, yaml));
    config.tasks = tasks.collect();
    Arc::new(config)
  }

  /// The config with these folder entries, `(path, collapsed, at)`, beside
  /// its tasks.
  fn with_folders(
    mut config: Arc<Config>,
    folders: &[(&str, bool, usize)],
  ) -> Arc<Config> {
    let entry = |(path, collapsed, at): &(&str, bool, usize)| FolderConfig {
      path: path.to_string(),
      collapsed: *collapsed,
      source: Some(source(&format!("{path}/"))),
      at: *at,
    };
    Arc::get_mut(&mut config).unwrap().folders =
      folders.iter().map(entry).collect();
    config
  }

  /// A base of these entries, a folder's path ending in `/`.
  fn base(paths: &[&str]) -> Base {
    let entry = |path: &&str| BaseEntry {
      source: source(path),
      spec: path.ends_with('/').then(FolderSpec::default),
    };
    paths.iter().map(entry).collect()
  }

  /// A task at `path`, from the config or the runner's own.
  fn task(
    id: usize,
    path: &str,
    has: &str,
    from_config: bool,
  ) -> TaskDescription {
    let origin = from_config.then(|| source(path));
    crate::test_util::task(id, path, spec(has), origin)
  }

  fn folder(
    id: usize,
    path: &str,
    collapsed: bool,
    from_config: bool,
  ) -> FolderInfo {
    FolderInfo {
      id: TaskId(id),
      space: TaskSpaceId::default_space(),
      path: TaskPath::new(path).unwrap(),
      after: None,
      settings: FolderSettings {
        collapsed,
        origin: from_config.then(|| source(&format!("{path}/"))),
      },
    }
  }

  fn summary(plan: &Plan) -> Vec<(ChangeKind, &str, bool)> {
    let changes = plan.changes.iter();
    changes
      .map(|c| (c.kind, c.path.as_str(), c.apply))
      .collect()
  }

  /// A runner with the config's tasks, all idle.
  struct Rig {
    pc: TaskContext,
    project: Arc<Project>,
    handle: tokio::task::JoinHandle<()>,
  }

  impl Rig {
    async fn new(config: Arc<Config>) -> Rig {
      let kernel = Kernel::new();
      let pc = kernel.context();
      let handle = tokio::spawn(async move {
        kernel.run().await;
      });
      crate::task::config_tasks::register_idle_config_tasks(&config, &pc)
        .await
        .unwrap();
      let project = Project::new(config);
      Rig {
        pc,
        project,
        handle,
      }
    }

    async fn plan(&self, config: &Arc<Config>) -> Plan {
      let live = Live::read(&self.pc).await;
      plan(config.clone(), &self.project.base(), &live)
    }

    async fn apply(&self, plan: &mut Plan) -> Vec<String> {
      apply(&self.pc, &self.project, plan).await.unwrap()
    }

    /// Reloads with the default choices.
    async fn reload(&self, config: &Arc<Config>) {
      let mut plan = self.plan(config).await;
      let errors = self.apply(&mut plan).await;
      assert!(errors.is_empty(), "{errors:?}");
    }

    async fn run(&self, command: Command) {
      execute(&self.pc, &self.project.config(), &command)
        .await
        .unwrap();
    }

    /// Sets these keys on a task.
    async fn set(&self, path: &str, here: &str) {
      let update = Command::Update {
        target: Target::glob(path),
        changes: spec(here),
        was: None,
        restart: false,
      };
      self.run(update).await;
    }

    async fn task(&self, path: &str) -> TaskDescription {
      let live = Live::read(&self.pc).await;
      live.by_path()[path].clone()
    }

    /// What a task has set here, and what it has in all.
    async fn layers(
      &self,
      path: &str,
    ) -> (crate::spec::TaskEntryYaml, crate::spec::TaskEntryYaml) {
      let def = self.task(path).await.def.unwrap();
      (def.here().changes(), def.flat().entry())
    }

    async fn paths(&self) -> Vec<String> {
      Live::read(&self.pc).await.paths()
    }

    async fn quit(self) {
      self.pc.send(KernelCommand::Quit);
      self.handle.await.unwrap();
    }
  }

  /// What `reload` replies: the plan as the user sees it, and nothing of
  /// what carrying it out takes.
  #[test]
  fn a_reload_result_has_its_shape() {
    let text = concat!(
      r#"{"plan":{"changes":[{"kind":"changed","path":"api","#,
      r#""fields":[{"key":"cmd","was":["api"],"config":["api","--v2"]},"#,
      r#"{"key":"cwd","was":null,"config":"/srv","kept":true}],"#,
      r#""apply":true},{"kind":"removed-here","#,
      r#""path":"gone","apply":false,"reason":"removed-here"},"#,
      r#"{"kind":"added","path":"new","apply":false,"#,
      r#""reason":{"in-the-way":"mine"}}],"#,
      r#""order":{"apply":true,"conflict":false}},"#,
      r#""applied":false,"errors":[]}"#
    );
    let result: ReloadResult = serde_json::from_str(text).unwrap();
    assert_eq!(serde_json::to_string(&result).unwrap(), text);
  }

  #[tokio::test]
  async fn takes_what_the_config_changed_and_keeps_what_is_set_here() {
    let rig = Rig::new(config(&[
      ("api", "{cmd: [api]}"),
      ("db", "{cmd: [pg]}"),
      ("old", "{cmd: [old]}"),
      ("gone", "{cmd: [gone]}"),
      ("same", "{cmd: [same]}"),
      ("kept", "{cmd: [kept]}"),
    ]))
    .await;
    rig.set("api", "{cwd: /here}").await;
    rig.set("db", "{env: {A: '1'}}").await;
    rig.set("same", "{label: S}").await;
    rig.set("kept", "{label: K}").await;
    rig
      .run(Command::Remove {
        target: Target::glob("gone"),
      })
      .await;
    let next = config(&[
      ("api", "{cmd: [api, --v2]}"),
      ("db", "{cmd: [pg], env: {A: '2'}}"),
      ("new", "{cmd: [new]}"),
      ("gone", "{cmd: [gone]}"),
      ("same", "{cmd: [same]}"),
    ]);
    let mut plan = rig.plan(&next).await;
    assert_eq!(
      summary(&plan),
      [
        (ChangeKind::Changed, "api", true),
        (ChangeKind::Changed, "db", true),
        (ChangeKind::Added, "new", true),
        (ChangeKind::RemovedHere, "gone", false),
        (ChangeKind::Removed, "old", true),
        (ChangeKind::Removed, "kept", false),
      ]
    );
    let fields = |i: usize| -> Vec<(&str, bool)> {
      let fields = plan.changes[i].fields.iter();
      fields.map(|f| (f.key.as_str(), f.kept)).collect()
    };
    assert_eq!(fields(0), [("cmd", false)]);
    assert_eq!(fields(1), [("env.A", true)]);
    assert_eq!(plan.changes[5].reason, Some(Reason::ChangedHere));

    assert!(rig.apply(&mut plan).await.is_empty());
    assert_eq!(
      rig.layers("api").await,
      (spec("{cwd: /here}"), spec("{cmd: [api, --v2], cwd: /here}"))
    );
    assert_eq!(
      rig.layers("db").await,
      (spec("{env: {A: '1'}}"), spec("{cmd: [pg], env: {A: '1'}}"))
    );
    let mut paths = rig.paths().await;
    paths.sort();
    assert_eq!(paths, ["api", "db", "kept", "new", "same"]);
    // What was not taken is offered again, and nothing else.
    let again = rig.plan(&next).await;
    assert_eq!(
      summary(&again),
      [
        (ChangeKind::RemovedHere, "gone", false),
        (ChangeKind::Removed, "kept", false),
      ]
    );
    rig.quit().await;
  }

  /// What the config says and what is set here can each be fine, and have
  /// a task wait for itself together: nothing is taken then.
  #[tokio::test]
  async fn a_cycle_with_what_is_set_here_is_refused_whole() {
    let old = &[
      ("api", "{cmd: [api]}"),
      ("db", "{cmd: [db]}"),
      ("old", "{cmd: [old]}"),
    ];
    let rig = Rig::new(config(old)).await;
    rig.set("api", "{deps: [db]}").await;
    let next = config(&[
      ("api", "{cmd: [api]}"),
      ("db", "{cmd: [db], deps: [new]}"),
      ("new", "{cmd: [new], deps: [api]}"),
    ]);
    let mut plan = rig.plan(&next).await;
    let offered = [
      (ChangeKind::Changed, "db", true),
      (ChangeKind::Added, "new", true),
      (ChangeKind::Removed, "old", true),
    ];
    assert_eq!(summary(&plan), offered);
    let refused = apply(&rig.pc, &rig.project, &mut plan).await.unwrap_err();
    assert_eq!(
      refused.to_string(),
      "deps would form a cycle: new -> api -> db -> new"
    );
    assert_eq!(rig.paths().await, ["api", "db", "old"]);
    assert_eq!(summary(&rig.plan(&next).await), offered);
    // Without the change that closes it, the rest is taken.
    plan.set_apply(0, false);
    assert!(rig.apply(&mut plan).await.is_empty());
    assert_eq!(rig.paths().await, ["api", "db", "new"]);
    rig.quit().await;
  }

  /// A change left leaves the task as it is, whole, and is offered by the
  /// next reload.
  #[tokio::test]
  async fn a_change_left_changes_nothing() {
    let rig = Rig::new(config(&[("api", "{cmd: [api], cwd: /a}")])).await;
    let next = config(&[("api", "{cmd: [v2], cwd: /b}")]);
    let before = rig.task("api").await.def;
    let mut plan = rig.plan(&next).await;
    plan.set_apply(0, false);
    assert!(rig.apply(&mut plan).await.is_empty());
    assert_eq!(rig.task("api").await.def, before);
    let again = rig.plan(&next).await;
    assert_eq!(summary(&again), [(ChangeKind::Changed, "api", true)]);
    assert_eq!(again.changes[0].fields.len(), 2);
    rig.quit().await;
  }

  /// Choices made on a plan answered over the wire carry over to the
  /// plan made again, by kind and path; a change it did not list is left.
  #[test]
  fn a_plan_takes_the_choices_of_one_answered_before() {
    let live = live_with([
      task(1, "api", "{cmd: [api]}", true),
      task(2, "db", "{cmd: [pg]}", true),
    ]);
    let config = config(&[
      ("api", "{cmd: [api, --v2]}"),
      ("db", "{cmd: [pg, --v2]}"),
      ("new", "{cmd: [new]}"),
    ]);
    let base = base(&["api", "db"]);
    let answered = plan(config.clone(), &base, &live);
    let mut chosen: Plan =
      serde_json::from_value(serde_json::to_value(&answered).unwrap()).unwrap();
    chosen.changes[1].apply = false;
    chosen.changes.pop();
    let mut again = plan(config, &base, &live);
    again.take_choices(&chosen);
    let taken: Vec<bool> = again.changes.iter().map(|c| c.apply).collect();
    assert_eq!(taken, [true, false, false]);
  }

  /// A task of the runner's own becomes the config's once that has an
  /// entry at its path: with nothing set here if the entry says the same,
  /// and with what it has otherwise kept if not.
  #[tokio::test]
  async fn a_task_added_here_is_the_configs_once_written() {
    let rig = Rig::new(config(&[])).await;
    for (path, has) in [
      ("build", "{cmd: [make], label: B}"),
      ("mine", "{cmd: [mine]}"),
    ] {
      let add = Command::Add {
        target: Target::glob(path),
        spec: spec(has),
        place: Default::default(),
        start: false,
      };
      rig.run(add).await;
    }
    let next = config(&[
      ("build", "{cmd: [make], label: B}"),
      ("mine", "{cmd: [other], cwd: /srv}"),
    ]);
    let mut plan = rig.plan(&next).await;
    assert_eq!(
      summary(&plan),
      [
        (ChangeKind::Written, "build", true),
        (ChangeKind::Written, "mine", true),
      ]
    );
    assert!(plan.changes[0].fields.is_empty());
    let fields: Vec<(&str, bool)> = plan.changes[1]
      .fields
      .iter()
      .map(|f| (f.key.as_str(), f.kept))
      .collect();
    assert_eq!(fields, [("cmd", true)]);
    assert!(rig.apply(&mut plan).await.is_empty());
    assert_eq!(rig.task("build").await.origin, Some(source("build")));
    assert!(rig.task("build").await.changed_here().is_empty());
    assert_eq!(
      rig.layers("mine").await,
      (spec("{cmd: [mine]}"), spec("{cmd: [mine], cwd: /srv}"))
    );
    assert_eq!(rig.plan(&next).await.len(), 0);
    rig.quit().await;
  }

  /// An entry is known by its path: in another file, the task is the same
  /// one; under another path, another task.
  #[tokio::test]
  async fn an_entry_is_known_by_its_path() {
    let rig = Rig::new(config(&[("web", "{cmd: [web]}")])).await;
    let id = rig.task("web").await.info.id;
    let mut moved = config(&[("web", "{cmd: [web]}")]);
    let elsewhere = Source {
      file: "web/tasks.yaml".into(),
      key: "web".into(),
      mount: String::new(),
    };
    Arc::get_mut(&mut moved).unwrap().tasks[0].source = Some(elsewhere.clone());
    assert_eq!(rig.plan(&moved).await.len(), 0);
    rig.reload(&moved).await;
    let task = rig.task("web").await;
    assert_eq!((task.info.id, task.origin), (id, Some(elsewhere)));

    let renamed = config(&[("site", "{cmd: [web]}")]);
    let plan = rig.plan(&renamed).await;
    assert_eq!(
      summary(&plan),
      [
        (ChangeKind::Added, "site", true),
        (ChangeKind::Removed, "web", true),
      ]
    );
    rig.quit().await;
  }

  #[tokio::test]
  async fn a_reload_removes_overrides_without_unsetting_ambient_variables() {
    let rig = Rig::new(config(&[
      ("db", "{cmd: [db]}"),
      (
        "api",
        "{cmd: [api], deps: [db], env: {HOME: /other, A: null, B: b}}",
      ),
    ]))
    .await;
    let after = config(&[("api", "{cmd: [api, v2], env: {B: b, C: null}}")]);
    rig.reload(&after).await;
    assert_eq!(rig.paths().await, ["api"]);
    assert_eq!(
      rig.layers("api").await,
      (spec("{}"), spec("{cmd: [api, v2], env: {B: b, C: null}}"))
    );
    assert_eq!(rig.plan(&after).await.len(), 0);
    rig.quit().await;
  }

  /// An entry that takes away what `defaults` give shows as no edit made
  /// here. A
  /// config the runner would not start with is refused.
  #[tokio::test]
  async fn plans_from_the_files() {
    let dir = crate::test_util::TempDir::new("reload-env-null");
    let root = dunce::canonicalize(&dir.0).unwrap();
    let write =
      |text: &str| std::fs::write(root.join("dekit.yaml"), text).unwrap();
    write("tasks:\n  api: {cmd: [api], env: {A: a, B: b}}\n");
    let rig = Rig::new(Arc::new(Config::load_dir(&root).unwrap())).await;
    write("defaults: {env: {A: a}}\ntasks:\n  api: {cmd: [api], env: null}\n");
    let mut plan = plan_reload(&rig.pc, &rig.project).await.unwrap();
    assert_eq!(plan.changes[0].fields[0].key, "env.A");
    assert!(rig.apply(&mut plan).await.is_empty());
    let next = plan_reload(&rig.pc, &rig.project).await.unwrap();
    assert_eq!(next.len(), 0);
    assert_eq!(rig.layers("api").await, (spec("{}"), spec("{cmd: [api]}")));

    write("tasks:\n  api: {cmd: [api], deps: [ghost]}\n");
    let err = match plan_reload(&rig.pc, &rig.project).await {
      Ok(_) => panic!("a dep on no task"),
      Err(err) => err.to_string(),
    };
    assert!(err.contains("ghost"), "{err}");
    rig.quit().await;
  }

  /// What is set here stays set whatever the config says, the same value
  /// set on purpose too, until the config comes to say it itself.
  #[tokio::test]
  async fn what_is_set_here_stays_until_the_config_says_it() {
    let rig =
      Rig::new(config(&[("api", "{cmd: [api], cwd: /a, label: A}")])).await;
    rig.set("api", "{cwd: /a}").await;
    assert_eq!(rig.layers("api").await.0, spec("{cwd: /a}"));
    for (says, here, has) in [
      (
        "{cmd: [api], cwd: /b, label: B}",
        "{cwd: /a}",
        "{label: B, cmd: [api], cwd: /a}",
      ),
      (
        "{cmd: [api], cwd: /a, label: C}",
        "{}",
        "{label: C, cmd: [api], cwd: /a}",
      ),
      (
        "{cmd: [api], cwd: /c, label: C}",
        "{}",
        "{label: C, cmd: [api], cwd: /c}",
      ),
    ] {
      rig.reload(&config(&[("api", says)])).await;
      assert_eq!(rig.layers("api").await, (spec(here), spec(has)), "{says}");
    }
    rig.quit().await;
  }

  #[tokio::test]
  async fn parts_of_stop_and_log_are_taken_by_themselves() {
    let rig = Rig::new(config(&[(
      "api",
      "{cmd: [api], stop: SIGINT, log: {dir: /old}}",
    )]))
    .await;
    rig
      .set("api", "{stop: {timeout: 9s}, log: {mode: truncate}}")
      .await;
    let here = rig.layers("api").await.0;
    let next =
      config(&[("api", "{cmd: [api], stop: SIGHUP, log: {dir: /new}}")]);
    let mut plan = rig.plan(&next).await;
    let fields: Vec<(&str, bool)> = plan.changes[0]
      .fields
      .iter()
      .map(|field| (field.key.as_str(), field.kept))
      .collect();
    assert_eq!(fields, [("stop.signal", false), ("log.dir", false)]);
    assert!(rig.apply(&mut plan).await.is_empty());
    let has = "{cmd: [api], stop: {signal: SIGHUP, timeout: 9s}, \
               log: {dir: /new, mode: truncate}}";
    assert_eq!(rig.layers("api").await, (here, spec(has)));
    rig.quit().await;
  }

  /// `cmd` and `script` are one setting: one set here stays whichever the
  /// config says.
  #[test]
  fn a_command_here_stays_over_a_script_in_the_config() {
    let here = crate::spec::TaskLayer::from_changes(
      &spec("{cmd: [mine]}"),
      "/p".as_ref(),
    )
    .unwrap();
    let base = crate::test_util::layer("{script: /p/a.js}");
    let def = Def::new(base.into(), here).unwrap();
    for (says, key) in [("{script: /p/b.js}", "script"), ("{cmd: [x]}", "cmd")]
    {
      let entry = crate::test_util::layer(says);
      let fields = fields(ChangeKind::Changed, &def, entry.clone());
      let field = fields.iter().find(|field| field.key == key).unwrap();
      assert!(field.kept, "{says}");
      let next = def.rebase(entry.into()).unwrap();
      assert_eq!(next.flat().entry(), spec("{cmd: [mine]}"), "{says}");
    }
  }

  /// A change goes over what the task has when the reload is carried out:
  /// what was set since the plan stays.
  #[tokio::test]
  async fn what_is_set_after_the_plan_stays() {
    let rig = Rig::new(config(&[("api", "{cmd: [api]}")])).await;
    let mut plan = rig.plan(&config(&[("api", "{cmd: [v2]}")])).await;
    rig.set("api", "{cwd: /now}").await;
    assert!(rig.apply(&mut plan).await.is_empty());
    assert_eq!(
      rig.layers("api").await,
      (spec("{cwd: /now}"), spec("{cmd: [v2], cwd: /now}"))
    );
    rig.quit().await;
  }

  /// An entry that can't go with what is set here is refused, and that
  /// task alone stays as it was.
  #[tokio::test]
  async fn an_entry_that_does_not_go_with_what_is_set_fails_alone() {
    let rig =
      Rig::new(config(&[("api", "{cmd: [api]}"), ("db", "{cmd: [db]}")])).await;
    rig.set("api", "{ready: {log: up}}").await;
    let next =
      config(&[("api", "{cmd: [v2], type: job}"), ("db", "{cmd: [v2]}")]);
    let mut plan = rig.plan(&next).await;
    let errors = rig.apply(&mut plan).await;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].starts_with("api: "), "{errors:?}");
    assert!(plan.changes[0].failed && !plan.changes[1].failed);
    assert_eq!(
      rig.layers("api").await.1,
      spec("{cmd: [api], ready: {log: up}}")
    );
    assert_eq!(rig.layers("db").await.1, spec("{cmd: [v2]}"));
    let again = rig.plan(&next).await;
    assert_eq!(summary(&again), [(ChangeKind::Changed, "api", true)]);
    rig.quit().await;
  }

  /// A new entry where a task gone from the config is, here a group by
  /// its name, comes in once that task is removed.
  #[test]
  fn a_task_gone_from_the_config_is_not_in_the_way() {
    let live = live_with([task(1, "web", "{cmd: [web]}", true)]);
    let config = config(&[("web/api", "{cmd: [api]}")]);
    let mut plan = plan(config, &base(&["web"]), &live);
    let added =
      |plan: &Plan| (plan.changes[0].apply, plan.changes[0].reason.clone());
    let in_the_way = || (false, Some(Reason::InTheWay("web".into())));
    assert_eq!(
      summary(&plan),
      [
        (ChangeKind::Added, "web/api", true),
        (ChangeKind::Removed, "web", true),
      ]
    );
    // Kept, it is in the way again; taken again, it is not.
    plan.set_apply(1, false);
    assert_eq!(added(&plan), in_the_way());
    plan.set_apply(1, true);
    assert_eq!(added(&plan), (true, None));
    // Left by hand, it stays left.
    plan.set_apply(0, false);
    plan.set_apply(1, false);
    plan.set_apply(1, true);
    assert_eq!(added(&plan), (false, None));
    plan.set_apply(0, true);
    // All left, the removal with them; all taken, the new task too.
    plan.toggle_all();
    assert_eq!(added(&plan), in_the_way());
    plan.toggle_all();
    assert_eq!(added(&plan), (true, None));
  }

  /// Taking all leaves a new task that a task here stays in the way of.
  #[test]
  fn taking_all_leaves_what_is_in_the_way() {
    let live = live_with([
      task(1, "api", "{cmd: [api]}", true),
      task(2, "new", "{cmd: [mine]}", false),
    ]);
    let config =
      config(&[("api", "{cmd: [api, --v2]}"), ("new/x", "{cmd: [new]}")]);
    let mut plan = plan(config, &base(&["api"]), &live);
    for taken in [[true, false], [false, false], [true, false]] {
      let now: Vec<bool> = plan.changes.iter().map(|c| c.apply).collect();
      assert_eq!(now, taken);
      plan.toggle_all();
    }
    assert_eq!(plan.changes[1].reason, Some(Reason::InTheWay("new".into())));
  }

  /// New tasks are listed where the config has them, and wait for the new
  /// tasks they need, whichever comes first.
  #[tokio::test]
  async fn new_tasks_are_listed_in_the_config_order() {
    let rig = Rig::new(config(&[("a", "{cmd: [a]}")])).await;
    let next = config(&[
      ("web", "{cmd: [web], deps: [worker]}"),
      ("a", "{cmd: [a], deps: [web]}"),
      ("worker", "{cmd: [worker]}"),
    ]);
    rig.reload(&next).await;
    assert_eq!(rig.paths().await, ["web", "a", "worker"]);
    for (task, needs) in [("web", "worker"), ("a", "web")] {
      let id = TaskSelector::Id(rig.task(task).await.info.id);
      let explained = rig.pc.explain(id).await.remove(0);
      assert_eq!(explained.deps[0].name, needs);
    }
    rig.quit().await;
  }

  /// A new task not added is offered again, as new. A plan carried out
  /// again, as by two reloads at once, adds nothing twice.
  #[tokio::test]
  async fn a_new_task_not_added_is_offered_again() {
    let rig = Rig::new(config(&[])).await;
    let next = config(&[("new", "{cmd: [new]}")]);
    let mut left = rig.plan(&next).await;
    left.set_apply(0, false);
    assert!(rig.apply(&mut left).await.is_empty());
    assert_eq!(rig.project.base(), Base::default());
    let mut first = rig.plan(&next).await;
    assert_eq!(summary(&first), [(ChangeKind::Added, "new", true)]);
    let mut again = first.clone();
    assert!(rig.apply(&mut first).await.is_empty());
    assert!(rig.apply(&mut again).await.is_empty());
    assert_eq!(rig.paths().await, ["new"]);
    assert_eq!(rig.project.base(), base(&["new"]));
    rig.quit().await;
  }

  /// A reload carried out takes the config in as the base, but for what is
  /// new in it and not taken in.
  #[test]
  fn what_a_reload_leaves_in_the_base() {
    let live = live_with([
      task(1, "api", "{cmd: [api]}", true),
      task(2, "old", "{cmd: [old]}", true),
    ]);
    let config = config(&[
      ("api", "{cmd: [api, --v2]}"),
      ("gone", "{cmd: [gone]}"),
      ("new", "{cmd: [new]}"),
      ("skip", "{cmd: [skip]}"),
      ("broken", "{cmd: [broken]}"),
    ]);
    let mut plan = plan(config, &base(&["api", "gone", "old"]), &live);
    let at = |plan: &Plan, path: &str| {
      plan.changes.iter().position(|c| c.path == path).unwrap()
    };
    let (skip, broken, api) =
      (at(&plan, "skip"), at(&plan, "broken"), at(&plan, "api"));
    plan.set_apply(skip, false);
    plan.changes[broken].failed = true;
    plan.changes[api].failed = true;
    let left = carried_out(&plan);
    assert_eq!(left.paths().collect::<Vec<_>>(), ["api", "gone", "new"]);
  }

  /// The config's new order is taken unless the tasks were reordered here
  /// too; a group comes where its first task is.
  #[tokio::test]
  async fn order_follows_the_config_when_only_it_changed() {
    let tasks = |order: [&str; 4]| {
      let tasks = order.map(|path| (path, "{cmd: [x]}"));
      config(&tasks)
    };
    let rig = Rig::new(tasks(["a", "g/x", "g/y", "b"])).await;
    let next = tasks(["b", "g/y", "g/x", "a"]);
    let mut plan = rig.plan(&next).await;
    assert_eq!(plan.len(), 1);
    assert!(plan.order.as_ref().is_some_and(|o| o.apply && !o.conflict));
    // Leaving all leaves the order too.
    plan.toggle_all();
    assert!(plan.order.as_ref().is_some_and(|o| !o.apply));
    plan.toggle_all();
    assert!(rig.apply(&mut plan).await.is_empty());
    assert_eq!(rig.paths().await, ["b", "g/y", "g/x", "a"]);
    let to_top = Command::Move {
      target: Target::glob("a"),
      to: None,
      place: Place::First,
    };
    rig.run(to_top).await;
    let plan = rig.plan(&tasks(["g/x", "g/y", "b", "a"])).await;
    assert!(plan.order.as_ref().is_some_and(|o| !o.apply && o.conflict));
    rig.quit().await;
  }

  /// A folder entry comes, goes, and changes as a task's does.
  #[test]
  fn folders_follow_their_entries() {
    let mut live = live_with([task(1, "db", "{cmd: [db]}", true)]);
    live.folders = vec![
      folder(2, "tools", false, true),
      folder(3, "old", true, true),
      folder(4, "mine", true, false),
    ];
    let config = with_folders(
      config(&[("db", "{cmd: [db]}")]),
      &[
        ("apps", true, 0),
        ("tools", true, 1),
        ("gone", false, 1),
        ("mine", false, 1),
      ],
    );
    let was = base(&["tools/", "old/", "gone/", "db"]);
    let mut plan = plan(config, &was, &live);
    assert_eq!(
      summary(&plan),
      [
        (ChangeKind::Added, "apps/", true),
        (ChangeKind::Changed, "tools/", true),
        (ChangeKind::RemovedHere, "gone/", false),
        (ChangeKind::Written, "mine/", true),
        (ChangeKind::Removed, "old/", true),
      ]
    );
    let collapsed =
      |plan: &Plan| carried_out(plan).folder("tools/").unwrap().collapsed;
    assert!(collapsed(&plan));
    plan.set_apply(1, false);
    assert!(!collapsed(&plan), "offered again");
  }

  /// A task moved here is still its entry's: it takes what the config
  /// changes, and once the config has it at its new path there is nothing
  /// left of the move.
  #[tokio::test]
  async fn a_task_moved_here_follows_its_entry() {
    let tasks = |api: &str, cmd: &str, deps: &str| {
      config(&[
        (api, &format!("{{cmd: [{cmd}]}}")),
        ("web", &format!("{{cmd: [web], deps: [{deps}]}}")),
      ])
    };
    let rig = Rig::new(tasks("api", "api", "api")).await;
    let moved = |from: &str, to: &str| Command::Move {
      target: Target::glob(from),
      to: Some(Target::glob(to)),
      place: Place::Keep,
    };
    let diff = async || {
      let live = Live::read(&rig.pc).await;
      let base = rig.project.base();
      let defaults = TaskLayer::default();
      tasks_diff(&base, &defaults, "/p".as_ref(), &live).text()
    };
    rig.run(moved("api", "x/api")).await;
    assert_eq!(rig.plan(&rig.project.config()).await.len(), 0);
    // The dep on it follows, which is no change of the task that has it.
    assert_eq!(
      diff().await,
      "dekit.yaml\n  ~ api\n      path  api → x/api\n"
    );
    assert_eq!(
      rig.layers("web").await.1,
      spec("{cmd: [web], deps: [x/api]}")
    );

    let next = tasks("api", "v2", "api");
    let plan = rig.plan(&next).await;
    assert_eq!(summary(&plan), [(ChangeKind::Changed, "api", true)]);
    rig.reload(&next).await;
    assert_eq!(rig.layers("x/api").await.1, spec("{cmd: [v2]}"));
    assert_eq!(rig.plan(&next).await.len(), 0);

    // Moved back, nothing is changed here.
    rig.run(moved("x/api", "api")).await;
    assert_eq!(diff().await, "");
    assert!(rig.task("web").await.changed_here().is_empty());
    rig.run(moved("api", "x/api")).await;

    let id = rig.task("x/api").await.info.id;
    let next = tasks("x/api", "v2", "x/api");
    let plan = rig.plan(&next).await;
    assert_eq!(summary(&plan), [(ChangeKind::Changed, "x/api", true)]);
    assert_eq!(plan.changes[0].fields[0].key, "path");
    rig.reload(&next).await;
    let task = rig.task("x/api").await;
    assert_eq!((task.info.id, task.origin), (id, Some(source("x/api"))));
    assert_eq!(rig.plan(&next).await.len(), 0);
    assert_eq!(diff().await, "");
    assert!(rig.task("web").await.changed_here().is_empty());

    // Moved, and then gone from the config: not removed unless asked.
    rig.run(moved("x/api", "y")).await;
    let plan = rig.plan(&config(&[("web", "{cmd: [web]}")])).await;
    let gone = plan.changes.iter().find(|change| change.path == "y");
    assert_eq!(gone.unwrap().reason, Some(Reason::ChangedHere));
    rig.quit().await;
  }

  /// A folder that was moved takes its tasks along, and is its entry's
  /// still.
  #[tokio::test]
  async fn a_folder_moved_here_follows_its_entry() {
    let with = |folder: &str, collapsed| {
      let task = format!("{folder}/api");
      with_folders(
        config(&[(&task, "{cmd: [api]}")]),
        &[(folder, collapsed, 0)],
      )
    };
    let rig = Rig::new(with("apps", false)).await;
    let moved = Command::Move {
      target: Target::glob("apps"),
      to: Some(Target::glob("srv")),
      place: Place::Keep,
    };
    rig.run(moved).await;
    assert_eq!(rig.paths().await, ["srv/", "srv/api"]);
    assert_eq!(rig.plan(&with("apps", false)).await.len(), 0);
    rig.reload(&with("apps", true)).await;
    let folders = Live::read(&rig.pc).await.folders;
    assert!(folders[0].settings.collapsed);
    let next = with("srv", true);
    rig.reload(&next).await;
    assert_eq!(rig.plan(&next).await.len(), 0);
    assert_eq!(rig.paths().await, ["srv/", "srv/api"]);
    rig.quit().await;
  }

  /// A new folder is listed where the config has it, before the new tasks
  /// under it; one whose entry goes leaves its tasks where they are.
  #[tokio::test]
  async fn a_reload_brings_folders_in_and_out() {
    let rig =
      Rig::new(config(&[("a", "{cmd: [a]}"), ("b", "{cmd: [b]}")])).await;
    let tasks = [
      ("a", "{cmd: [a]}"),
      ("f/x", "{cmd: [x]}"),
      ("b", "{cmd: [b]}"),
    ];
    let with = |collapsed| {
      with_folders(config(&tasks), &[("empty", false, 1), ("f", collapsed, 1)])
    };
    rig.reload(&with(true)).await;
    assert_eq!(rig.paths().await, ["a", "empty/", "f/", "f/x", "b"]);
    let folders = Live::read(&rig.pc).await.folders;
    assert!(folders.iter().all(|f| f.settings.origin.is_some()));
    assert!(folders[1].settings.collapsed);
    rig.reload(&with(false)).await;
    let folders = Live::read(&rig.pc).await.folders;
    assert!(!folders[1].settings.collapsed);

    let without = config(&tasks);
    assert_eq!(rig.plan(&without).await.len(), 2);
    rig.reload(&without).await;
    assert_eq!(rig.paths().await, ["a", "f/x", "b"]);
    assert!(!rig.project.base().paths().any(|path| path.ends_with('/')));
    rig.quit().await;
  }

  /// A folder is in the way of a new task at its path.
  #[test]
  fn a_folder_is_in_the_way_of_a_task() {
    let mut live = live_with([]);
    live.folders = vec![folder(1, "tools", false, false)];
    let config = config(&[("tools", "{cmd: [t]}")]);
    let plan = plan(config, &Base::default(), &live);
    assert_eq!(summary(&plan), [(ChangeKind::Added, "tools", false)]);
    let reason = plan.changes[0].reason.as_ref().map(Reason::text);
    assert_eq!(reason.as_deref(), Some("tools/ is in the way"));
  }

  /// A config that only moves a folder among its tasks is a new order.
  #[tokio::test]
  async fn a_folder_moved_in_the_config_is_a_new_order() {
    let at = |at| {
      with_folders(config(&[("db", "{cmd: [db]}")]), &[("tools", false, at)])
    };
    let rig = Rig::new(at(1)).await;
    assert_eq!(rig.paths().await, ["db", "tools/"]);
    let plan = rig.plan(&at(0)).await;
    assert!(plan.changes.is_empty(), "{:?}", plan.changes);
    assert!(plan.order.is_some_and(|o| o.apply && !o.conflict));
    rig.reload(&at(0)).await;
    assert_eq!(rig.paths().await, ["tools/", "db"]);
    rig.quit().await;
  }
}
