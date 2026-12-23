//! Writes to dekit.yaml what was done to the tasks here: those added,
//! removed, moved, or listed in another order, and settings changed where
//! the file has them plainly. What dekit can't be sure of is not written,
//! and says why.
//!
//! Saving keeps no record. The file is edited and then taken in as any
//! reload would, after which the tasks match it.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_yaml::{Mapping, Value};

use crate::config::config::Config;
use crate::config::edit::TasksText;
use crate::config::hook::Hook;
use crate::kernel::kernel_message::TaskContext;
use crate::kernel::task_path::glob_matches;
use crate::project::Project;
use crate::reload::{self, ChangeKind, Live, listed};
use crate::runner::atomic_write;
use crate::spec::{Base, Def, TaskLayer};
use crate::target::{Selector, Target};
use crate::task::config_tasks::{check_deps, project_dir};
use crate::tasks_diff::{DiffKind, TaskDiff, relative_entry, tasks_diff};
use crate::tasks_dump::entry_text;

type TaskSettings = (Vec<(String, Option<Value>)>, Vec<(String, Value)>);

/// The only file that is written.
const FILE: &str = "dekit.yaml";

/// Result of `tasks_save`: what there is to save, and, once saved, what
/// then failed.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SaveResult {
  pub plan: SavePlan,
  pub saved: bool,
  #[serde(default)]
  pub errors: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SavePlan {
  pub items: Vec<SaveItem>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SaveItem {
  pub kind: SaveKind,
  /// The task's path in the config, or here for one added; a folder's
  /// ends in `/`. Empty for the order.
  pub path: String,
  /// Where it was moved to.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub to: Option<String>,
  /// The settings changed, as `cwd` or `env.NAME`.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub keys: Vec<String>,
  /// The variables whose values would be in the file.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub env: Vec<String>,
  /// Whether it is to be saved.
  pub apply: bool,
  /// Why it can't be.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub why: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SaveKind {
  Added,
  Removed,
  Moved,
  /// Settings of a task the config has.
  Changed,
  Order,
}

impl SaveItem {
  fn new(kind: SaveKind, path: String) -> SaveItem {
    SaveItem {
      kind,
      path,
      to: None,
      keys: Vec::new(),
      env: Vec::new(),
      apply: false,
      why: None,
    }
  }

  /// Whether it would save the same, as the user is told it.
  fn is_same(&self, other: &SaveItem) -> bool {
    (self.kind, &self.path, &self.to, &self.keys, &self.env)
      == (other.kind, &other.path, &other.to, &other.keys, &other.env)
  }
}

/// What a save is made from, all as it stands together.
struct Cx {
  config: Arc<Config>,
  base: Base,
  live: Live,
  /// Where each entry of the base is here.
  placed: HashMap<String, String>,
  /// The file's text, none without one.
  text: Option<String>,
  /// The same to edit, or why it can't be.
  file: Result<TasksText, String>,
}

/// What there is to save; with `chosen`, a plan answered before, also
/// saves what it takes.
pub async fn save(
  pc: &TaskContext,
  project: &Arc<Project>,
  chosen: Option<&SavePlan>,
) -> anyhow::Result<SaveResult> {
  let syncing = project.syncing().await;
  let path = project_dir(&project.config()).join(FILE);
  let text = read(&path)?;
  let (config, live) = tokio::join!(project.load_blocking(), Live::read(pc));
  let (config, base) = (Arc::new(config?), project.base());
  let disk = reload::plan(config.clone(), &base, &live);
  // Not a change of the file: another task has the place of one it has.
  let replaced = disk.changes.iter().find(|change| {
    let moved = change.fields.iter().any(|field| field.key == "path");
    base.contains(&change.path) && (change.kind == ChangeKind::Written || moved)
  });
  if let Some(change) = replaced {
    bail!(
      "{} is another task here than in the config: give it another path, or \
       change the file",
      change.path
    );
  }
  if !disk.is_taken_in() {
    bail!("the config has changes that are not taken in: reload it first");
  }
  let placed = live.placed(|path| base.contains(path));
  let file = TasksText::parse(text.as_deref().unwrap_or_default())
    .map_err(|why| format!("{FILE} can't be edited: {why}"));
  let cx = Cx {
    config,
    base,
    live,
    placed,
    text,
    file,
  };
  let mut plan = cx.plan();
  let Some(chosen) = chosen else {
    return Ok(SaveResult {
      plan,
      saved: false,
      errors: Vec::new(),
    });
  };
  // Each as the user saw it, the variables named with it, or nothing.
  for item in &mut plan.items {
    let was = chosen.items.iter().find(|was| was.is_same(item));
    item.apply &= was.is_some_and(|was| was.apply);
  }
  let taken = |plan: &SavePlan| plan.items.iter().filter(|i| i.apply).count();
  ensure!(
    taken(&plan) == taken(chosen),
    "the tasks changed meanwhile: look at what there is to save again"
  );
  let items: Vec<&SaveItem> = plan.items.iter().filter(|i| i.apply).collect();
  let saved = !items.is_empty();
  let mut errors = Vec::new();
  if saved {
    let text = cx.edited(&items).map_err(anyhow::Error::msg)?;
    let runner = cx.config.runner.clone().context("there is no project")?;
    let next = {
      let text = text.clone();
      tokio::task::spawn_blocking(move || Config::load_text(&runner, text))
    };
    let next = next.await?.context("the config would not load")?;
    cx.check(&items, &next)?;
    let write = move || write(&path, cx.text.as_deref(), &text);
    tokio::task::spawn_blocking(write).await??;
    let (base, live) = (project.base(), Live::read(pc).await);
    let mut taken = reload::plan(Arc::new(next), &base, &live);
    drop(syncing);
    errors = match reload::apply(pc, project, &mut taken).await {
      Ok(errors) => errors,
      Err(err) => vec![format!("{err:#}")],
    };
  }
  Ok(SaveResult {
    plan,
    saved,
    errors,
  })
}

fn read(path: &Path) -> anyhow::Result<Option<String>> {
  match std::fs::read_to_string(path) {
    Ok(text) => Ok(Some(text)),
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(err) => Err(err).with_context(|| format!("can't read {FILE}")),
  }
}

/// Puts the text in the file, if that still has what it was made from.
fn write(path: &Path, was: Option<&str>, text: &str) -> anyhow::Result<()> {
  ensure!(
    read(path)?.as_deref() == was,
    "{FILE} was changed meanwhile: try again"
  );
  // A link stays one.
  let path = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
  atomic_write(&path, text.as_bytes())
    .with_context(|| format!("can't write {FILE}"))
}

impl Cx {
  fn plan(&self) -> SavePlan {
    let root = project_dir(&self.config);
    let defaults = &self.config.defaults;
    let diff = tasks_diff(&self.base, defaults, &root, &self.live);
    let moved: HashMap<&str, &str> =
      diff.tasks.iter().filter_map(moved).collect();
    let mut items: Vec<SaveItem> = Vec::new();
    for task in &diff.tasks {
      let item = |kind| SaveItem::new(kind, task.path.clone());
      let structural = match task.kind {
        DiffKind::Removed => Some(item(SaveKind::Removed)),
        DiffKind::Added => {
          let values = self.entry(&task.path);
          let env = values.get("env").and_then(Value::as_mapping);
          let set = env.into_iter().flatten().filter(|(_, v)| !v.is_null());
          let names = set.filter_map(|(name, _)| name.as_str());
          Some(SaveItem {
            env: names.map(String::from).collect(),
            ..item(SaveKind::Added)
          })
        }
        DiffKind::Changed => moved.get(task.path.as_str()).map(|to| SaveItem {
          to: Some(to.to_string()),
          ..item(SaveKind::Moved)
        }),
      };
      let mut of_task: Vec<SaveItem> = structural.into_iter().collect();
      let keys = task.keys.iter().map(|key| key.key.clone());
      let keys: Vec<String> = keys.filter(|key| key != "path").collect();
      if task.kind == DiffKind::Changed && !keys.is_empty() {
        let set = task.keys.iter().filter(|key| {
          key.here.as_ref().is_some_and(|value| !value.is_null())
        });
        let env = set.filter_map(|key| key.key.strip_prefix("env."));
        of_task.push(SaveItem {
          keys,
          env: env.map(String::from).collect(),
          ..item(SaveKind::Changed)
        });
      }
      if let Some(file) = task.file.as_ref().filter(|file| *file != FILE) {
        for item in &mut of_task {
          item.why = Some(format!("it is in {file}"));
        }
      }
      items.extend(of_task);
    }
    items.extend(self.order());
    for item in &mut items {
      if item.why.is_none() {
        item.why = self.edited(&[item]).err();
      }
    }
    // Those whose deps would be written as they are here.
    let deps = |item: &&SaveItem| {
      item.why.is_none() && item.keys.iter().any(|key| key == "deps")
    };
    let deps = items.iter().filter(deps).map(|item| item.path.clone());
    let deps: HashSet<String> = deps.collect();
    for item in &mut items {
      if item.why.is_none() {
        item.why = self.needed(item, &deps);
      }
      item.apply = item.why.is_none();
    }
    SavePlan { items }
  }

  /// For a task removed here: one still here that the file will say
  /// depends on it, with the `deps` of `saved` written as they are here.
  fn needed(&self, item: &SaveItem, saved: &HashSet<String>) -> Option<String> {
    if item.kind != SaveKind::Removed {
      return None;
    }
    for task in &self.config.tasks {
      let Some(at) = self.placed.get(&task.path) else {
        continue;
      };
      let here = self.def(at).filter(|_| saved.contains(&task.path));
      let deps = here.map_or(task.deps(), |def| def.flat().deps());
      if deps.contains(&item.path) {
        return Some(format!("{} depends on it", task.path));
      }
    }
    None
  }

  fn def(&self, path: &str) -> Option<&Def> {
    self.live.by_path().get(path)?.def.as_ref()
  }

  /// What the entry of a task or folder added here is to say.
  fn entry(&self, path: &str) -> Mapping {
    if let Some(folder) = path.strip_suffix('/') {
      let mut folders = self.live.folders.iter();
      let collapsed = folders
        .any(|f| f.path.as_str() == folder && f.settings.collapsed)
        .then(|| ("collapsed".into(), true.into()));
      return collapsed.into_iter().collect();
    }
    self
      .def(path)
      .map(|def| self.values(def))
      .unwrap_or_default()
  }

  /// The settings of a task as the file is to have them.
  fn values(&self, def: &Def) -> Mapping {
    let mut values = over(def.flat(), &self.config.defaults);
    relative_entry(&mut values, &project_dir(&self.config));
    values
  }

  /// What to write for the settings changed on a task of the config: each
  /// with its value, or none to take it out, and the variables.
  fn settings(&self, item: &SaveItem) -> Result<TaskSettings, String> {
    let at = self.placed.get(&item.path);
    let def = at.and_then(|at| self.def(at)).ok_or("it is gone")?;
    let values = self.values(def);
    let below = self.config.defaults.entry().values;
    let mut settings: Vec<(String, Option<Value>)> = Vec::new();
    let mut env = Vec::new();
    for key in &item.keys {
      if let Some(name) = key.strip_prefix("env.") {
        let value = def.flat().edit_value(key);
        let value = value.ok_or("all of `env` was taken away")?;
        env.push((name.to_string(), value));
        continue;
      }
      // Written whole, so not where `defaults` say a part of it.
      let name = key.split('.').next().unwrap_or(key);
      if name != key && below.contains_key(name) {
        return Err(format!("`defaults` have a `{name}` too"));
      }
      if settings.iter().all(|(had, _)| had != name) {
        settings.push((name.to_string(), values.get(name).cloned()));
      }
    }
    Ok((settings, env))
  }

  /// The order to save, if the file would list its tasks in another.
  fn order(&self) -> Option<SaveItem> {
    // Where the entries are here, those of the files it loads last.
    let entries = self.base.entries().filter_map(|entry| {
      let at = self.placed.get(&entry.source.entry_path())?;
      Some((entry.source.file != FILE, at.clone()))
    });
    let mut entries: Vec<(bool, String)> = entries.collect();
    entries.sort_by_key(|(loaded, _)| *loaded);
    let list = |entries: &[(bool, String)]| {
      let paths = entries.iter().map(|(_, path)| path.clone());
      listed(&paths.collect::<Vec<_>>())
    };
    let mut here = self.live.paths();
    here.retain(|path| entries.iter().any(|(_, at)| at == path));
    let here = listed(&here);
    if list(&entries) == here {
      return None;
    }
    let own = entries.partition_point(|(loaded, _)| !loaded);
    entries[..own]
      .sort_by_key(|(_, path)| here.iter().position(|at| at == path));
    let why = (list(&entries) != here)
      .then(|| "it mixes the tasks of other files in".to_string());
    Some(SaveItem {
      why,
      ..SaveItem::new(SaveKind::Order, String::new())
    })
  }

  /// The file's text with these in it.
  fn edited(&self, items: &[&SaveItem]) -> Result<String, String> {
    let mut file = self.file.clone()?;
    let of = |kind| items.iter().filter(move |item| item.kind == kind);
    let names = renamed(items);
    for item in of(SaveKind::Moved).chain(of(SaveKind::Removed)) {
      self.check_hooks(&item.path, item.to.as_deref())?;
    }
    for item in of(SaveKind::Removed) {
      file.remove(&item.path)?;
    }
    file.rename(&names)?;
    // Each that depends on one moved must name it by its new path.
    for task in &self.config.tasks {
      let key = key_of(&names, &task.path);
      let renamed = task.deps().iter().filter_map(|dep| names.get(dep));
      for to in renamed {
        match task.source.as_ref().map(|source| source.file.as_str()) {
          Some(FILE) if !file.keys().any(|at| at == key) => (),
          Some(FILE) if file.names_dep(key, to) => (),
          Some(FILE) => return Err(format!("the deps of {key} are computed")),
          at => {
            let at = at.unwrap_or_default();
            return Err(format!("{key} in {at} depends on it"));
          }
        }
      }
    }

    for item in of(SaveKind::Changed) {
      let (settings, env) = self.settings(item)?;
      let key = key_of(&names, &item.path);
      file.set(key, &settings, &env)?;
    }

    // The list here, each by its key in the file.
    let here = self.live.paths();
    let entries: HashMap<&String, &String> =
      self.placed.iter().map(|(path, at)| (at, path)).collect();
    let order = here.iter().map(|at| match entries.get(at) {
      Some(path) => key_of(&names, path).as_str(),
      None => at,
    });
    let order: Vec<&str> = order.collect();
    for item in of(SaveKind::Added) {
      let values = self.entry(&item.path);
      let text = entry_text(&item.path, &values);
      let value = match values.is_empty() {
        true => Value::Null,
        false => Value::Mapping(values),
      };
      let at = here.iter().position(|path| *path == item.path);
      let before = &order[..at.unwrap_or(order.len())];
      file.add(&item.path, value, &text, before.iter().rev().copied())?;
    }
    if of(SaveKind::Order).next().is_some() {
      file.order(|key| order.iter().position(|at| *at == key));
    }
    file.finish()
  }

  /// A hook is not edited, so one must not lose a task by it.
  fn check_hooks(&self, from: &str, to: Option<&str>) -> Result<(), String> {
    for (name, hook) in [
      ("on_init", &self.config.on_init),
      ("on_idle", &self.config.on_idle),
    ] {
      let Some(Hook::Command(command)) = hook else {
        continue;
      };
      let lost = |target: &&Target| match (target, to) {
        (
          Target::Select {
            selector: Selector::Glob(glob),
            ..
          },
          Some(to),
        ) => {
          !from.ends_with('/')
            && glob_matches(glob, from)
            && !glob_matches(glob, to)
        }
        // With it gone, a pattern just has one less.
        (
          Target::Select {
            selector: Selector::Glob(glob),
            ..
          },
          None,
        ) => glob == from,
        _ => false,
      };
      if let Some(target) = command.targets().into_iter().find(|t| lost(t)) {
        return Err(format!("`{name}` has it as `{target}`"));
      }
    }
    Ok(())
  }

  /// What the edited text alone does not tell: whether the config it makes
  /// has the tasks as they are here.
  fn check(&self, items: &[&SaveItem], next: &Config) -> anyhow::Result<()> {
    let tasks: HashMap<&str, _> = next
      .tasks
      .iter()
      .map(|task| (task.path.as_str(), task))
      .collect();
    check_deps(next).context("the config would not load")?;
    let names = renamed(items);
    let placed = self.live.placed(|path| tasks.contains_key(path));
    for item in items {
      let (key, at) = match item.kind {
        SaveKind::Added => (&item.path, Some(&item.path)),
        SaveKind::Changed => {
          let key = key_of(&names, &item.path);
          (key, self.placed.get(&item.path))
        }
        _ => continue,
      };
      let Some(def) = at.and_then(|at| self.def(at)) else {
        continue;
      };
      let same = tasks.get(key.as_str()).is_some_and(|task| {
        let flat = task.placed(&placed).flat(&next.defaults);
        flat.changed_keys(def.flat()).is_empty()
      });
      ensure!(same, "{}: the file can't say what it has here", item.path);
    }
    if items.iter().any(|item| item.kind == SaveKind::Order) {
      let entries = next.entries();
      let mut next: Vec<String> = entries.iter().map(|e| e.path()).collect();
      let mut here = self.live.paths();
      next.retain(|path| here.contains(path));
      here.retain(|path| next.contains(path));
      ensure!(
        listed(&next) == listed(&here),
        "the order can't be saved without all that was moved"
      );
    }
    Ok(())
  }
}

/// Where a task of the config was moved from and to.
fn moved(task: &TaskDiff) -> Option<(&str, &str)> {
  let key = task.keys.iter().find(|key| key.key == "path")?;
  (task.kind == DiffKind::Changed)
    .then(|| Some((task.path.as_str(), key.here.as_ref()?.as_str()?)))?
}

/// The new paths of the tasks moved, by their old ones.
fn renamed(items: &[&SaveItem]) -> HashMap<String, String> {
  let moved = items.iter();
  moved
    .filter_map(|item| Some((item.path.clone(), item.to.clone()?)))
    .collect()
}

/// The key in the file, once saved, of the entry at `path` in the config.
fn key_of<'a>(
  names: &'a HashMap<String, String>,
  path: &'a String,
) -> &'a String {
  names.get(path).unwrap_or(path)
}

/// The settings to write for a task to have `flat` over `defaults`.
fn over(flat: &TaskLayer, defaults: &TaskLayer) -> Mapping {
  let (flat, below) = (flat.entry().values, defaults.entry().values);
  let mut values = Mapping::new();
  for (key, value) in &flat {
    let under = below.get(key);
    if under == Some(value) {
      continue;
    }
    let env = value.as_mapping().filter(|_| key.as_str() == Some("env"));
    let value = match (env, under.and_then(Value::as_mapping)) {
      (Some(env), Some(under)) => {
        let own = env.iter().filter(|(name, v)| under.get(name) != Some(v));
        Value::Mapping(own.map(|(k, v)| (k.clone(), v.clone())).collect())
      }
      _ => value.clone(),
    };
    values.insert(key.clone(), value);
  }
  for key in below.keys().filter(|key| !flat.contains_key(*key)) {
    values.insert(key.clone(), Value::Null);
  }
  values
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::command::{Command, execute};
  use crate::kernel::kernel::Kernel;
  use crate::kernel::kernel_message::{KernelCommand, Place};
  use crate::kernel::task_path::TaskPath;
  use crate::task::config_tasks::register_idle_config_tasks;
  use crate::test_util::{TempDir, spec};

  /// A runner, its tasks idle, in a directory with these files.
  struct Rig {
    dir: TempDir,
    pc: TaskContext,
    project: Arc<Project>,
    handle: tokio::task::JoinHandle<()>,
  }

  impl Rig {
    async fn new(name: &str, files: &[(&str, &str)]) -> Rig {
      let dir = TempDir::new(name);
      for (file, text) in files {
        std::fs::write(dir.0.join(file), text).unwrap();
      }
      let kernel = Kernel::new();
      let pc = kernel.context();
      let handle = tokio::spawn(async move {
        kernel.run().await;
      });
      let config = Arc::new(Config::load_dir(&dir.0).unwrap());
      register_idle_config_tasks(&config, &pc).await.unwrap();
      Rig {
        dir,
        pc,
        project: Project::new(config),
        handle,
      }
    }

    async fn run(&self, command: Command) {
      execute(&self.pc, &self.project.config(), &command)
        .await
        .unwrap();
    }

    async fn add(&self, path: &str, yaml: &str, place: Place) {
      self
        .run(Command::Add {
          target: Target::glob(path),
          spec: spec(yaml),
          place,
          start: false,
        })
        .await;
    }

    async fn mv(&self, from: &str, to: &str, place: Place) {
      self
        .run(Command::Move {
          target: Target::glob(from),
          to: Some(Target::glob(to)),
          place,
        })
        .await;
    }

    async fn rm(&self, path: &str) {
      let target = Target::glob(path);
      self.run(Command::Remove { target }).await;
    }

    async fn plan(&self) -> SavePlan {
      save(&self.pc, &self.project, None).await.unwrap().plan
    }

    async fn save(&self, plan: &SavePlan) -> Result<(), String> {
      match save(&self.pc, &self.project, Some(plan)).await {
        Ok(result) if result.errors.is_empty() => Ok(()),
        Ok(result) => Err(result.errors.join("; ")),
        Err(err) => Err(format!("{err:#}")),
      }
    }

    fn text(&self) -> String {
      std::fs::read_to_string(self.dir.0.join(FILE)).unwrap()
    }

    /// The tasks are what the config says, in every way.
    async fn assert_settled(&self) {
      let live = Live::read(&self.pc).await;
      let config = self.project.load().unwrap();
      let base = self.project.base();
      let diff =
        tasks_diff(&base, &config.defaults, &project_dir(&config), &live);
      assert_eq!(diff.text(), "");
      let taken = reload::plan(Arc::new(config), &base, &live);
      assert_eq!(taken.len(), 0);
      assert!(self.plan().await.items.is_empty());
    }

    async fn quit(self) {
      self.pc.send(KernelCommand::Quit);
      self.handle.await.unwrap();
    }
  }

  /// Each item as `kind path`, with why it can't be saved.
  fn summary(plan: &SavePlan) -> Vec<(String, Option<&str>)> {
    let items = plan.items.iter();
    items
      .map(|item| {
        let kind = serde_yaml::to_string(&item.kind).unwrap();
        let what = format!("{} {}", kind.trim(), item.path);
        (what.trim().to_string(), item.why.as_deref())
      })
      .collect()
  }

  fn after(path: &str) -> Place {
    Place::After(TaskPath::new(path).unwrap())
  }

  #[tokio::test]
  async fn what_is_saved_is_no_longer_a_difference() {
    let text = "\
defaults: {env: {COMMON: c}, scrollback_len: 50, autorestart: always}
tasks:
  # The database.
  db: {cmd: pg}
  old: {cmd: old}
  api:
    cmd: !js '\"api\"' # computed
    deps: [db]
  web/: {collapsed: true}
  web/app: {cmd: app}
";
    let rig = Rig::new("save-all", &[(FILE, text)]).await;
    rig.assert_settled().await;
    assert!(rig.plan().await.items.is_empty());

    rig.rm("old").await;
    rig.mv("db", "data/db", Place::Last).await;
    rig
      .add(
        "lint",
        "{cmd: 'npm run lint', cwd: web, env: {TOKEN: 'a: b', COMMON: null}, \
         deps: [data/db]}",
        after("api"),
      )
      .await;
    let plan = rig.plan().await;
    assert_eq!(
      summary(&plan),
      [
        ("moved db".to_string(), None),
        ("removed old".to_string(), None),
        ("added lint".to_string(), None),
        ("order".to_string(), None),
      ]
    );
    assert_eq!(plan.items[2].env, ["TOKEN"]);
    assert_eq!(rig.text(), text);
    rig.save(&plan).await.unwrap();
    assert_eq!(
      rig.text(),
      "\
defaults: {env: {COMMON: c}, scrollback_len: 50, autorestart: always}
tasks:
  api:
    cmd: !js '\"api\"' # computed
    deps: [data/db]
  lint:
    cmd: [npm, run, lint]
    deps: [data/db]
    cwd: web
    env:
      COMMON: null
      TOKEN: \"a: b\"
    autorestart: never
  web/: {collapsed: true}
  web/app: {cmd: app}
  # The database.
  data/db: {cmd: pg}
"
    );
    rig.assert_settled().await;

    // One made from another, and a folder that moves with its tasks.
    rig
      .run(Command::Duplicate {
        target: Target::glob("lint"),
        name: None,
        path: Some(Target::glob("lint2")),
        changes: Some(spec("{label: L2}")),
        start: false,
      })
      .await;
    rig.mv("web", "ui", Place::Keep).await;
    rig.save(&rig.plan().await).await.unwrap();
    let text = rig.text();
    assert!(
      text.contains("  ui/: {collapsed: true}\n  ui/app:"),
      "{text}"
    );
    assert!(!text.contains("COMMON: c\n"), "{text}");
    rig.assert_settled().await;
    rig.quit().await;
  }

  #[tokio::test]
  async fn only_what_is_chosen_is_saved() {
    let text = "tasks:\n  a: {cmd: a}\n  b: {cmd: b}\n";
    let rig = Rig::new("save-some", &[(FILE, text)]).await;
    rig.add("tmp", "{cmd: tmp}", Place::Last).await;
    rig.mv("b", "b", Place::First).await;
    let mut plan = rig.plan().await;
    assert_eq!(
      summary(&plan),
      [("added tmp".to_string(), None), ("order".to_string(), None)]
    );
    plan.items[0].apply = false;
    rig.save(&plan).await.unwrap();
    assert_eq!(rig.text(), "tasks:\n  b: {cmd: b}\n  a: {cmd: a}\n");
    assert_eq!(
      summary(&rig.plan().await),
      [("added tmp".to_string(), None)]
    );
    rig.quit().await;
  }

  #[tokio::test]
  async fn a_project_without_a_config_gets_one() {
    let rig = Rig::new("save-new", &[]).await;
    rig.add("web/dev", "{cmd: npm run dev}", Place::Last).await;
    rig.add("db", "{cmd: pg}", Place::Last).await;
    rig.save(&rig.plan().await).await.unwrap();
    assert_eq!(
      rig.text(),
      "tasks:\n  web/dev:\n    cmd: [npm, run, dev]\n  db:\n    cmd: [pg]\n"
    );
    rig.assert_settled().await;
    rig.quit().await;
  }

  #[tokio::test]
  async fn what_is_not_sure_is_not_saved() {
    let text = "\
load: [{file: ui.yaml, at: ui}]
on_idle: {command: start, target: hooked}
tasks:
  db: {cmd: db}
  hooked: {cmd: hooked}
  js: {cmd: js, deps: !js '[\"hidden\"]'}
  hidden: {cmd: hidden}
  set: {cmd: set}
";
    let files = [
      (FILE, text),
      ("ui.yaml", "tasks:\n  app: {cmd: app, deps: [/db]}\n"),
    ];
    let rig = Rig::new("save-unsure", &files).await;
    rig.mv("hooked", "h", Place::Keep).await;
    rig.mv("ui/app", "app", Place::Keep).await;
    rig
      .run(Command::Update {
        target: Target::glob("set"),
        changes: spec("{cwd: /x}"),
        was: None,
        restart: false,
      })
      .await;
    let plan = rig.plan().await;
    assert_eq!(
      summary(&plan)[..3],
      [
        (
          "moved hooked".to_string(),
          Some("`on_idle` has it as `hooked`")
        ),
        (
          "changed set".to_string(),
          Some("it is not written one setting per line")
        ),
        ("moved ui/app".to_string(), Some("it is in ui.yaml")),
      ]
    );
    // What can't be is not, even if asked for.
    let mut all = plan.clone();
    for item in &mut all.items {
      item.apply = true;
    }
    assert!(rig.save(&all).await.unwrap_err().contains("meanwhile"));
    assert_eq!(rig.text(), text);

    // Deps that are in another file, or computed.
    for (from, why) in [
      ("db", "ui/app in ui.yaml depends on it"),
      ("hidden", "the deps of js are computed"),
    ] {
      rig.mv(from, "new", Place::Keep).await;
      let plan = rig.plan().await;
      let item = (format!("moved {from}"), Some(why));
      assert!(summary(&plan).contains(&item), "{plan:?}");
      rig.mv("new", from, Place::Keep).await;
    }
    assert_eq!(rig.text(), text);

    // A file that is not the one taken in.
    let changed = text.replace("cmd: set", "cmd: other");
    std::fs::write(rig.dir.0.join(FILE), &changed).unwrap();
    let err = save(&rig.pc, &rig.project, None).await.unwrap_err();
    assert!(err.to_string().contains("reload it first"), "{err}");
    assert_eq!(rig.text(), changed);
    rig.quit().await;
  }

  #[tokio::test]
  async fn plain_settings_are_saved() {
    let text = "\
defaults: {env: {LEVEL: info}, stop: {timeout: 9s}}
tasks:
  db:
    cmd: pg
  # The API.
  api:
    cmd: npm run dev
    cwd: web
    label: API
    deps: [db]
    env:
      PORT: '3000'
      KEEP: !js '\"k\"'
";
    let rig = Rig::new("save-set", &[(FILE, text)]).await;
    let set = async |path: &str, yaml: &str| {
      rig
        .run(Command::Update {
          target: Target::glob(path),
          changes: spec(yaml),
          was: None,
          restart: false,
        })
        .await;
    };
    set(
      "api",
      "{cmd: npm run dev -- --host, cwd: srv, label: null, deps: [], \
       autorestart: always, env: {PORT: '4000', LEVEL: debug, NEW: null}}",
    )
    .await;
    // Nothing needs it once the deps are saved too.
    rig.rm("db").await;
    rig.mv("api", "web/api", Place::Keep).await;
    let plan = rig.plan().await;
    assert!(plan.items.iter().all(|item| item.apply), "{plan:?}");
    let changed = plan.items.iter().find(|i| i.kind == SaveKind::Changed);
    assert_eq!(changed.unwrap().env, ["LEVEL", "PORT"]);
    rig.save(&plan).await.unwrap();
    assert_eq!(
      rig.text(),
      "\
defaults: {env: {LEVEL: info}, stop: {timeout: 9s}}
tasks:
  # The API.
  web/api:
    cmd: npm run dev -- --host
    cwd: srv
    env:
      PORT: \"4000\"
      KEEP: !js '\"k\"'
      LEVEL: debug
      NEW: null
    autorestart: always
"
    );
    rig.assert_settled().await;

    // Not where it would hide what else there is.
    for (yaml, why) in [
      (
        "{env: {KEEP: x}}",
        "`KEEP` is not a plain value on one line",
      ),
      ("{env: null}", "all of `env` was taken away"),
      ("{stop: SIGINT}", "`defaults` have a `stop` too"),
    ] {
      set("web/api", yaml).await;
      let plan = rig.plan().await;
      let item = ("changed web/api".to_string(), Some(why));
      assert_eq!(summary(&plan), [item]);
    }
    rig.quit().await;
  }

  /// A dep on a task that was moved is the config's still: what the
  /// config says of the deps next is taken in, and nothing is lost.
  #[tokio::test]
  async fn deps_on_a_moved_task_stay_the_configs() {
    let rig = Rig::new(
      "save-follow",
      &[(
        FILE,
        "\
on_init: {command: start, target: '**'}
tasks:
  db: {cmd: pg}
  old: {cmd: old}
  api:
    cmd: api
    deps: [db]
    log: {file: api.log}
",
      )],
    )
    .await;
    rig.mv("db", "data/db", Place::Keep).await;
    let plan = rig.plan().await;
    let kinds = |plan: &SavePlan| -> Vec<SaveKind> {
      plan.items.iter().map(|item| item.kind).collect()
    };
    assert_eq!(kinds(&plan), [SaveKind::Moved], "{plan:?}");

    let text = rig.text().replace("[db]", "[db, new]");
    let text = text + "  new: {cmd: new, deps: [db]}\n";
    std::fs::write(rig.dir.0.join(FILE), &text).unwrap();
    let mut plan = reload::plan_reload(&rig.pc, &rig.project).await.unwrap();
    let errors = reload::apply(&rig.pc, &rig.project, &mut plan).await;
    let errors = errors.unwrap();
    assert_eq!(errors, Vec::<String>::new());
    let live = Live::read(&rig.pc).await;
    let deps = |path: &str| {
      let task = live.by_path()[path].def.clone().unwrap();
      assert!(task.here().deps().is_empty(), "{path}");
      task.flat().deps().to_vec()
    };
    assert_eq!(deps("api"), ["data/db", "new"]);
    assert_eq!(deps("new"), ["data/db"]);

    // A hook for all the tasks does with one less, and a path in a
    // value is from the file.
    rig.rm("old").await;
    rig
      .run(Command::Update {
        target: Target::glob("api"),
        changes: spec("{log: {mode: append}}"),
        was: None,
        restart: false,
      })
      .await;
    rig.save(&rig.plan().await).await.unwrap();
    let text = rig.text();
    assert!(text.contains("deps: [data/db, new]"), "{text}");
    assert!(text.contains("{file: api.log, mode: append}"), "{text}");
    assert!(!text.contains("old"), "{text}");
    rig.assert_settled().await;
    rig.quit().await;
  }

  /// The deps of a task are sorted, so a new name can change their order.
  #[tokio::test]
  async fn a_renamed_dep_among_others_is_saved() {
    let text = "tasks:\n  api: {cmd: a}\n  db: {cmd: d}\n  \
                web: {cmd: w, deps: [api, db]}\n";
    let rig = Rig::new("save-deps", &[(FILE, text)]).await;
    rig.mv("db", "aa", Place::Keep).await;
    rig.save(&rig.plan().await).await.unwrap();
    assert!(rig.text().contains("deps: [api, aa]"), "{}", rig.text());
    rig.assert_settled().await;
    rig.quit().await;
  }

  #[tokio::test]
  async fn a_removed_task_others_need_is_left_out() {
    let text = "tasks:\n  db: {cmd: d}\n  api: {cmd: a, deps: [db]}\n";
    let rig = Rig::new("save-needed", &[(FILE, text)]).await;
    rig.rm("db").await;
    rig.add("lint", "{cmd: lint}", Place::Last).await;
    let plan = rig.plan().await;
    let why = Some("api depends on it");
    assert_eq!(
      summary(&plan),
      [
        ("removed db".to_string(), why),
        ("added lint".to_string(), None)
      ]
    );
    rig.save(&plan).await.unwrap();
    assert!(rig.text().contains("  db:") && rig.text().contains("  lint:"));

    // Both go together.
    rig.rm("api").await;
    rig.save(&rig.plan().await).await.unwrap();
    assert_eq!(rig.text(), "tasks:\n  lint:\n    cmd: [lint]\n");
    rig.assert_settled().await;
    rig.quit().await;
  }

  /// What is written is what the user was shown.
  #[tokio::test]
  async fn a_task_changed_meanwhile_is_not_saved() {
    let text = "tasks:\n  db: {cmd: d}\n";
    let rig = Rig::new("save-meanwhile", &[(FILE, text)]).await;
    rig.add("lint", "{cmd: lint}", Place::Last).await;
    let seen = rig.plan().await;
    rig
      .run(Command::Update {
        target: Target::glob("lint"),
        changes: spec("{cmd: lint, env: {TOKEN: secret}}"),
        was: None,
        restart: false,
      })
      .await;
    assert!(rig.save(&seen).await.unwrap_err().contains("meanwhile"));
    rig.rm("lint").await;
    rig.mv("db", "a", Place::Keep).await;
    let seen = rig.plan().await;
    rig.mv("a", "b", Place::Keep).await;
    assert!(rig.save(&seen).await.unwrap_err().contains("meanwhile"));
    assert_eq!(rig.text(), text);

    // Another task in the place of one of the file's.
    rig.rm("b").await;
    rig.add("db", "{cmd: other}", Place::Last).await;
    let err = save(&rig.pc, &rig.project, None).await.unwrap_err();
    assert!(err.to_string().contains("db is another task"), "{err}");
    rig.quit().await;
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn the_file_keeps_its_mode() {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new("save-mode", &[(FILE, "tasks: {}\n")]).await;
    let path = rig.dir.0.join(FILE);
    let mode = std::fs::Permissions::from_mode(0o600);
    std::fs::set_permissions(&path, mode).unwrap();
    rig.add("a", "{cmd: a}", Place::Last).await;
    rig.save(&rig.plan().await).await.unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    rig.quit().await;
  }

  /// A file lists its tasks together, so one of another can't be among
  /// them.
  #[tokio::test]
  async fn an_order_across_files_is_not_saved() {
    let files = [
      (
        FILE,
        "load: [ui.yaml]\ntasks:\n  a: {cmd: a}\n  b: {cmd: b}\n",
      ),
      ("ui.yaml", "tasks:\n  app: {cmd: app}\n"),
    ];
    let rig = Rig::new("save-order", &files).await;
    rig.mv("app", "app", after("a")).await;
    assert_eq!(
      summary(&rig.plan().await),
      [(
        "order".to_string(),
        Some("it mixes the tasks of other files in")
      )]
    );
    rig.mv("app", "app", Place::Last).await;
    rig.mv("b", "b", Place::First).await;
    rig.save(&rig.plan().await).await.unwrap();
    rig.assert_settled().await;
    rig.quit().await;
  }
}
