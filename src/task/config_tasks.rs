use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use anyhow::bail;

use crate::{
  config::{
    config::{Config, Entry},
    task::ConfigTask,
  },
  kernel::{
    kernel_message::{
      FolderDef, Place, Registration, TaskContext, TaskRegistration,
    },
    task::{RestartMode, TaskId},
    task_key::{TaskKey, TaskSpaceId},
    task_path::TaskPath,
  },
  spec::{
    Base, BaseEntry, Def, Source, TaskEntryYaml, TaskLayer, field::Field,
  },
  task::process_task::{RunCx, process_task, process_task_resumed},
  upgrade::snapshot as snap,
};

/// The config's tasks, the autostart ones pinned so they start at once:
/// how `dekit mprocs` starts.
pub async fn register_config_tasks(
  config: &Config,
  pc: &TaskContext,
) -> anyhow::Result<()> {
  register_config(config, pc, true).await
}

/// The config's tasks, none pinned: a dekit runner starts nothing until
/// asked (`up` starts the autostart ones).
pub async fn register_idle_config_tasks(
  config: &Config,
  pc: &TaskContext,
) -> anyhow::Result<()> {
  register_config(config, pc, false).await
}

/// The tasks a runner saved when it quit, as they were saved: their
/// definitions, origins, deps, and order, each idle and unpinned with a
/// fresh id around its saved screen. A task that was started gets a saved
/// pin, so `up` starts it again. Nothing comes from the config: a reload
/// brings in what changed there. Returns what could not be restored, and
/// the base for the reload without the entries of those, so that it
/// offers them again.
pub async fn register_saved_tasks(
  config: &Config,
  pc: &TaskContext,
  snapshot: &snap::Snapshot,
) -> anyhow::Result<(Vec<String>, Base)> {
  // As a dep names it: outside the default space, with its space.
  let name = |saved: &snap::Task| match saved.key() {
    Ok(Some(key)) => key.to_string(),
    Ok(None) | Err(_) => saved.path.clone().unwrap_or(saved.id.to_string()),
  };
  let mut warnings = Vec::new();
  let mut lost: HashSet<Source> = HashSet::new();
  let mut tasks: HashMap<usize, TaskRegistration> = HashMap::new();
  for saved in &snapshot.tasks {
    let id = pc.alloc_id();
    match saved_task_registration(config, id, saved, None) {
      Ok(registration) => {
        tasks.insert(saved.id, with_saved_pin(registration, saved));
      }
      Err(err) => {
        warnings
          .push(format!("saved task {} not restored: {err:#}", name(saved)));
        lost.extend(saved.origin.clone());
      }
    }
  }
  let mut base = Base::of_saved(&snapshot.config_base);
  // Listed as they were, the folders among the tasks; each named, with
  // its entry, for what is refused.
  let mut nodes = Vec::new();
  let mut named = Vec::new();
  for node in snapshot.listed() {
    match node {
      snap::Listed::Task(saved) => {
        let Some(registration) = tasks.remove(&saved.id) else {
          continue;
        };
        let source = registration.def.origin.clone();
        named.push((format!("task {}", name(saved)), source));
        nodes.push(Registration::Task(Box::new(registration)));
      }
      snap::Listed::Folder(saved) => {
        let what = format!("folder {}/", saved.path);
        match saved.def(pc.alloc_id()) {
          Ok(def) => {
            named.push((what, saved.origin.clone()));
            nodes.push(Registration::Folder(def));
          }
          Err(err) => {
            warnings.push(format!("saved {what} not restored: {err:#}"));
            lost.extend(saved.origin.clone());
          }
        }
      }
    }
  }
  let Ok(results) = pc.register_tasks(nodes).await else {
    bail!("the kernel has stopped");
  };
  for ((what, source), registered) in named.into_iter().zip(results) {
    if let Err(err) = registered {
      warnings.push(format!("saved {what} not restored: {err}"));
      lost.extend(source);
    }
  }
  for source in &lost {
    base.remove(&source.entry_path());
  }
  Ok((warnings, base))
}

/// A saved process task with its saved definition, around its screen
/// and, when it is still this runner's, its child.
pub fn saved_task_registration(
  config: &Config,
  task_id: TaskId,
  saved: &snap::Task,
  instance: Option<snap::Instance>,
) -> anyhow::Result<TaskRegistration> {
  let here = TaskLayer::from_changes(&saved.changes, &project_dir(config))?;
  let base = TaskLayer::from_flat(&saved.base)?;
  let run = saved.run_spec.as_ref();
  let mut registration = process_task_resumed(
    &RunCx::of(config),
    task_id,
    saved.key()?,
    Def::new(Arc::new(base), here)?,
    run
      .map(|run| TaskLayer::from_flat(run).and_then(Def::of))
      .transpose()?,
    &saved.process.screen,
    instance,
    saved.process.sd_notify.clone(),
  )?;
  registration.def.origin = saved.origin.clone();
  registration.def.pinned = saved.pinned;
  Ok(registration)
}

/// A task restored at a runner start: unpinned, and with a saved pin if it
/// was started (or still had a saved pin) when it was saved.
fn with_saved_pin(
  mut registration: TaskRegistration,
  saved: &snap::Task,
) -> TaskRegistration {
  registration.def.pinned = false;
  registration.def.saved_pin = saved.pinned || saved.saved_pin;
  registration
}

/// Registers the config tasks, listed as the config has them. They are
/// pinned if they autostart and `pin_autostart`.
async fn register_config(
  config: &Config,
  pc: &TaskContext,
  pin_autostart: bool,
) -> anyhow::Result<()> {
  let registrations = config_registrations(config, pc, pin_autostart)?;
  let Ok(results) = pc.register_tasks(registrations).await else {
    bail!("the kernel has stopped");
  };
  for (entry, registered) in config.entries().iter().zip(results) {
    if let Err(err) = registered {
      match entry {
        Entry::Task(cfg) => {
          bail!("Failed to register task '{}': {}", cfg.path, err)
        }
        Entry::Folder(folder) => {
          bail!("Failed to register folder '{}/': {}", folder.path, err)
        }
      }
    }
  }
  Ok(())
}

/// A registration for each config task and folder, in the config's order
/// and with a fresh id, a task pinned if it autostarts and
/// `pin_autostart`.
pub fn config_registrations(
  config: &Config,
  pc: &TaskContext,
  pin_autostart: bool,
) -> anyhow::Result<Vec<Registration>> {
  check_deps(config)?;
  config
    .entries()
    .into_iter()
    .map(|entry| match entry {
      Entry::Task(cfg) => {
        config_task_registration(config, cfg, pc.alloc_id(), pin_autostart)
          .map(Registration::from)
      }
      Entry::Folder(folder) => Ok(Registration::Folder(FolderDef {
        id: pc.alloc_id(),
        space: TaskSpaceId::default_space(),
        path: TaskPath::new(&folder.path)?,
        place: Place::Last,
        settings: folder.settings(),
      })),
    })
    .collect()
}

/// The registration of a config task as its entry says it.
pub fn config_task_registration(
  config: &Config,
  cfg: &ConfigTask,
  task_id: TaskId,
  pin_autostart: bool,
) -> anyhow::Result<TaskRegistration> {
  let key = TaskPath::new(&cfg.path).ok().map(TaskKey::default_space);
  let registration = Def::of(cfg.flat(&config.defaults)).and_then(|def| {
    let autostart = def.spec().autostart;
    let registration = process_task(&RunCx::of(config), task_id, key, def)?;
    Ok((registration, autostart))
  });
  let (mut registration, autostart) = registration
    .map_err(|err| anyhow::anyhow!("task '{}': {err:#}", cfg.path))?;
  registration.def.origin = cfg.source.clone();
  registration.def.pinned = pin_autostart && autostart;
  Ok(registration)
}

/// The base of a config just taken in: its entries, a folder's with
/// what it says.
pub fn config_base(config: &Config) -> Base {
  config
    .entries()
    .into_iter()
    .filter_map(|entry| {
      let spec = match entry {
        Entry::Task(_) => None,
        Entry::Folder(folder) => Some(folder.spec()),
      };
      let source = entry.source().cloned()?;
      Some(BaseEntry { source, spec })
    })
    .collect()
}

/// What a task `add` registers has: `defaults`, and all of `spec` as
/// changes made here. Relative paths in it are from the project root. One
/// that says nothing of `autorestart` is never restarted, whatever
/// `defaults` say: a command run once would be rerun for ever.
pub fn added_task(
  config: &Config,
  spec: &TaskEntryYaml,
) -> anyhow::Result<Def> {
  let mut here = TaskLayer::from_entry(spec, &project_dir(config))?;
  if here.autorestart.is_inherit()
    && config.defaults.autorestart.value().is_some()
  {
    here.autorestart = Field::Set(RestartMode::Never);
  }
  Def::new(config.defaults.clone(), here)
}

/// What a task `add` registers has where its entry says nothing.
pub fn added_defaults(config: &Config) -> TaskEntryYaml {
  let mut defaults = config.defaults.entry();
  defaults.set("autorestart", None);
  defaults
}

/// Where relative paths typed at runtime are from.
pub fn project_dir(config: &Config) -> std::path::PathBuf {
  match &config.runner {
    Some(runner) => runner.root.clone(),
    None => current_dir(),
  }
}

/// `project_dir` with no runner, as for mprocs.yaml.
pub fn current_dir() -> std::path::PathBuf {
  std::env::current_dir().unwrap_or_else(|_| Path::new("/").into())
}

/// Refuses a config whose tasks' deps are not all tasks of the config, or
/// where one needs itself.
pub fn check_deps(config: &Config) -> anyhow::Result<()> {
  let mut name_to_index = HashMap::new();
  for (index, task_config) in config.tasks.iter().enumerate() {
    let name = task_config.path.as_str();
    if name_to_index.insert(name, index).is_some() {
      bail!("Duplicate task name '{}'.", name);
    }
  }
  let mut dep_indexes_by_task = Vec::with_capacity(config.tasks.len());
  for task_config in &config.tasks {
    let mut dep_indexes = Vec::with_capacity(task_config.deps().len());
    for dep_name in task_config.deps() {
      let Some(dep_index) = name_to_index.get(dep_name.as_str()) else {
        bail!(
          "Process '{}' depends on unknown process '{}'.",
          task_config.path,
          dep_name
        );
      };
      dep_indexes.push(*dep_index);
    }
    dep_indexes_by_task.push(dep_indexes);
  }
  validate_task_dep_cycles(config, &dep_indexes_by_task)
}

#[derive(Clone, Copy, PartialEq)]
enum VisitState {
  Unvisited,
  Visiting,
  Visited,
}

fn validate_task_dep_cycles(
  config: &Config,
  deps_by_task: &[Vec<usize>],
) -> anyhow::Result<()> {
  let mut states = vec![VisitState::Unvisited; config.tasks.len()];
  let mut stack = Vec::new();

  for index in 0..config.tasks.len() {
    visit_task_deps(index, config, deps_by_task, &mut states, &mut stack)?;
  }
  Ok(())
}

fn visit_task_deps(
  index: usize,
  config: &Config,
  deps_by_task: &[Vec<usize>],
  states: &mut [VisitState],
  stack: &mut Vec<usize>,
) -> anyhow::Result<()> {
  match states[index] {
    VisitState::Visited => return Ok(()),
    VisitState::Visiting => {
      let cycle_start = stack.iter().position(|&i| i == index).unwrap_or(0);
      let mut cycle = stack[cycle_start..]
        .iter()
        .map(|&i| config.tasks[i].path.as_str())
        .collect::<Vec<_>>();
      cycle.push(config.tasks[index].path.as_str());
      bail!("Process dependency cycle detected: {}.", cycle.join(" -> "));
    }
    VisitState::Unvisited => {}
  }

  states[index] = VisitState::Visiting;
  stack.push(index);
  for dep_index in &deps_by_task[index] {
    visit_task_deps(*dep_index, config, deps_by_task, states, stack)?;
  }
  stack.pop();
  states[index] = VisitState::Visited;
  Ok(())
}

#[cfg(test)]
mod tests {
  use crate::kernel::{
    kernel::Kernel,
    kernel_message::{KernelCommand, SpaceSelector, TaskSelector},
  };
  use crate::spec::BaseEntry;

  use super::*;

  fn task_config(name: &str, deps: &[&str]) -> ConfigTask {
    let yaml = format!("{{cmd: ['true'], deps: [{}]}}", deps.join(", "));
    crate::test_util::config_task(name, &yaml)
  }

  fn config(tasks: Vec<ConfigTask>) -> Config {
    Config {
      tasks,
      ..Config::make_default()
    }
  }

  /// The task list shows a task's label, or else its path's name; a
  /// label that was the path would stay behind when the task moves.
  #[test]
  fn a_config_task_has_only_the_label_it_is_given() {
    let config = config(vec![task_config("tui/forge", &[])]);
    let label = |cfg: &ConfigTask| {
      config_task_registration(&config, cfg, TaskId(1), false)
        .unwrap()
        .def
        .label
    };
    assert_eq!(label(&config.tasks[0]), None);
    let labeled = crate::test_util::config_task(
      "tui/forge",
      "{cmd: ['true'], label: Forge}",
    );
    assert_eq!(label(&labeled).as_deref(), Some("Forge"));
  }

  #[test]
  fn accepts_deps_on_tasks_of_the_config() {
    let config = config(vec![
      task_config("db", &[]),
      task_config("api", &["db"]),
      task_config("web", &["api", "db"]),
    ]);
    check_deps(&config).unwrap();
  }

  #[test]
  fn reject_unknown_dep() {
    let config = config(vec![task_config("api", &["db"])]);
    let err = check_deps(&config).unwrap_err();
    assert_eq!(
      err.to_string(),
      "Process 'api' depends on unknown process 'db'."
    );
  }

  #[test]
  fn reject_dep_cycle() {
    let config = config(vec![
      task_config("api", &["worker"]),
      task_config("worker", &["db"]),
      task_config("db", &["api"]),
    ]);
    let err = check_deps(&config).unwrap_err();
    assert_eq!(
      err.to_string(),
      "Process dependency cycle detected: api -> worker -> db -> api."
    );
  }

  /// A task that depends on a later one is listed where the config has it.
  #[tokio::test]
  async fn lists_tasks_as_the_config_has_them() {
    let mut config = Config::make_default();
    config.tasks = vec![
      task_config("web", &["db"]),
      task_config("api/a", &["db"]),
      task_config("db", &[]),
      task_config("api/b", &[]),
    ];
    let kernel = Kernel::new();
    let pc = kernel.context();
    let handle = tokio::spawn(kernel.run());

    register_config_tasks(&config, &pc).await.unwrap();

    let tasks = pc.list_tasks(TaskSelector::all()).await;
    let names: Vec<String> = tasks.iter().map(|task| task.name()).collect();
    assert_eq!(names, ["web", "api/a", "api/b", "db"]);

    pc.send(KernelCommand::Quit);
    handle.await.unwrap();
  }

  /// A saved task that cannot be restored leaves the others as they were,
  /// and its entry goes from the base, so a reload offers it again.
  #[tokio::test]
  async fn restores_what_depends_on_a_task_that_cannot_be() {
    let mut snapshot =
      snap::decode(include_bytes!("../upgrade/fixtures/v2-orchestration.json"))
        .unwrap();
    let source = |key: &str| Source {
      file: "dekit.yaml".into(),
      key: key.into(),
      mount: String::new(),
    };
    let spec = crate::test_util::spec;
    // In a space of its own, with a definition that does not parse.
    snapshot.tasks[0].space = "tools".to_string();
    snapshot.tasks[0].base = spec("{cmd: [db], autorestart: sometimes}");
    snapshot.tasks[0].origin = Some(source("db"));
    let saved = [source("db"), source("web")]
      .map(|source| BaseEntry { source, spec: None });
    snapshot.config_base = saved.into();
    snapshot.tasks[2].base = spec("{cmd: [api], deps: ['@tools/db', migrate]}");
    let kernel = Kernel::new();
    let pc = kernel.context();
    let handle = tokio::spawn(kernel.run());
    let (warnings, base) =
      register_saved_tasks(&Config::make_default(), &pc, &snapshot)
        .await
        .unwrap();
    assert_eq!(base.paths().collect::<Vec<_>>(), ["web"]);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
      warnings[0].starts_with("saved task @tools/db not restored"),
      "{warnings:?}"
    );
    let names: Vec<String> = explain_all(&pc)
      .await
      .into_iter()
      .map(|(name, ..)| name)
      .collect();
    assert_eq!(names, ["api", "migrate", "web", "worker"]);
    let tasks = pc.describe(TaskSelector::all()).await;
    let api = tasks.iter().find(|t| t.info.name() == "api").unwrap();
    assert_eq!(api.def.as_ref().unwrap().flat().deps().len(), 2);
    let api = TaskSelector::Glob(SpaceSelector::default_space(), "api".into());
    let explained = pc.explain(api).await.remove(0);
    let edges: Vec<&str> =
      explained.deps.iter().map(|dep| dep.name.as_str()).collect();
    assert_eq!(edges, ["migrate"]);
    pc.send(KernelCommand::Quit);
    handle.await.unwrap();
  }

  /// A restart keeps the entry a task was made from as written, and the
  /// file a copy's goes in.
  #[tokio::test]
  async fn a_saved_task_keeps_its_entry_as_written() {
    use crate::command::{Command, execute};
    let dir = crate::test_util::TempDir::new("saved-entry");
    let root = dunce::canonicalize(&dir.0).unwrap();
    let write = |file: &str, text: &str| {
      std::fs::write(root.join(file), text).unwrap();
    };
    write("dekit.yaml", "load: [{file: web.yaml, at: web}]\n");
    write(
      "web.yaml",
      "tasks:\n  api:\n    cmd: [api]\n    cwd: !js ctx.dir\n",
    );
    let config = Config::load_dir(&root).unwrap();
    let kernel = Kernel::new();
    let pc = kernel.context();
    let handle = tokio::spawn(kernel.run());
    register_idle_config_tasks(&config, &pc).await.unwrap();
    let duplicate = Command::Duplicate {
      target: crate::target::Target::glob("web/api"),
      name: None,
      path: Some(crate::target::Target::glob("web/copy")),
      changes: None,
      start: false,
    };
    execute(&pc, &config, &duplicate).await.unwrap();
    let before = pc.describe(TaskSelector::all()).await;
    let (tx, rx) = tokio::sync::oneshot::channel();
    pc.send(KernelCommand::Freeze(tx));
    let frozen = rx.await.unwrap().unwrap();
    pc.send(KernelCommand::Thaw);
    pc.send(KernelCommand::Quit);
    handle.await.unwrap();
    let mut snapshot =
      snap::decode(include_bytes!("../upgrade/fixtures/v2.json")).unwrap();
    snapshot.tasks = frozen.tasks;
    snapshot.folders = frozen.folders;
    let mut bytes = Vec::new();
    snap::encode(&snapshot, &mut bytes).unwrap();
    let snapshot = snap::decode(&bytes).unwrap();

    let kernel = Kernel::new();
    let pc = kernel.context();
    let handle = tokio::spawn(kernel.run());
    register_saved_tasks(&config, &pc, &snapshot).await.unwrap();
    let after = pc.describe(TaskSelector::all()).await;
    let origins =
      |tasks: &[crate::kernel::kernel_message::TaskDescription]| {
        tasks.iter().map(|t| t.origin.clone()).collect::<Vec<_>>()
      };
    assert_eq!(after.len(), 2);
    assert_eq!(origins(&after), origins(&before));
    pc.send(KernelCommand::Quit);
    handle.await.unwrap();
  }

  #[tokio::test]
  async fn registers_before_returning() {
    let mut config = Config::make_default();
    config.tasks = vec![task_config("db", &[]), task_config("api", &["db"])];
    let kernel = Kernel::new();
    let pc = kernel.context();
    let handle = tokio::spawn(kernel.run());

    register_config_tasks(&config, &pc).await.unwrap();

    assert_eq!(pc.list_tasks(TaskSelector::all()).await.len(), 2);
    let explains = pc
      .explain(TaskSelector::Glob(
        SpaceSelector::default_space(),
        "api".to_string(),
      ))
      .await;
    assert_eq!(explains.len(), 1);
    assert_eq!(explains[0].deps[0].name, "db");

    pc.send(KernelCommand::Quit);
    handle.await.unwrap();
  }

  async fn explain_all(pc: &TaskContext) -> Vec<(String, bool, bool)> {
    let explains = pc.explain(TaskSelector::all()).await;
    let mut pins: Vec<(String, bool, bool)> = explains
      .into_iter()
      .map(|e| (e.name, e.pinned, e.saved_pin))
      .collect();
    pins.sort();
    pins
  }

  /// A dekit runner starts nothing until asked; `dekit mprocs` still
  /// starts its autostart tasks at once.
  #[tokio::test]
  async fn only_mprocs_pins_autostart_tasks_at_registration() {
    for mprocs in [false, true] {
      let mut config = Config::make_default();
      config.tasks = vec![crate::test_util::config_task(
        "web",
        "{cmd: [sleep, '60'], autostart: true}",
      )];
      let kernel = Kernel::new();
      let pc = kernel.context();
      let handle = tokio::spawn(kernel.run());
      if mprocs {
        register_config_tasks(&config, &pc).await.unwrap();
      } else {
        register_idle_config_tasks(&config, &pc).await.unwrap();
      }
      assert_eq!(explain_all(&pc).await, [("web".to_string(), mprocs, false)]);
      // No SIGCHLD waiter in unit tests: remove the task so quit can end.
      pc.send(KernelCommand::Remove(TaskSelector::all(), None));
      pc.send(KernelCommand::Quit);
      handle.await.unwrap();
    }
  }

  /// At a runner start the saved tasks come back unpinned; the ones that
  /// were started, or still had a saved pin, get a saved pin for `up`.
  #[tokio::test]
  async fn saved_tasks_come_back_unpinned_with_saved_pins() {
    let snapshot =
      snap::decode(include_bytes!("../upgrade/fixtures/v2-orchestration.json"))
        .unwrap();
    let kernel = Kernel::new();
    let pc = kernel.context();
    let handle = tokio::spawn(kernel.run());
    let (warnings, _) =
      register_saved_tasks(&Config::make_default(), &pc, &snapshot)
        .await
        .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let pins: Vec<(String, bool, bool)> = [
      ("api", true),
      ("db", true),
      ("migrate", false),
      ("web", true),
      ("worker", true),
    ]
    .into_iter()
    .map(|(name, saved_pin)| (name.to_string(), false, saved_pin))
    .collect();
    assert_eq!(explain_all(&pc).await, pins);
    pc.send(KernelCommand::Quit);
    handle.await.unwrap();
  }

  /// Saved folders come back where they were listed, as they were; one
  /// that can't is dropped from the base, so a reload offers it again.
  #[tokio::test]
  async fn saved_folders_come_back() {
    let mut snapshot =
      snap::decode(include_bytes!("../upgrade/fixtures/v2-orchestration.json"))
        .unwrap();
    let source = |key: &str| Source {
      file: "dekit.yaml".into(),
      key: key.into(),
      mount: String::new(),
    };
    let folder = |id, path: &str, after, collapsed| snap::Folder {
      id,
      space: String::new(),
      path: path.to_string(),
      after,
      collapsed,
      origin: Some(source(&format!("{path}/"))),
    };
    let db = snapshot.tasks[0].id;
    snapshot.folders = vec![
      folder(100, "first", None, false),
      folder(101, "infra", Some(db), true),
      folder(102, "bad path", Some(101), false),
    ];
    let saved = ["first/", "infra/", "bad path/"].map(|key| BaseEntry {
      source: source(key),
      spec: Some(Default::default()),
    });
    snapshot.config_base = saved.into();
    let kernel = Kernel::new();
    let pc = kernel.context();
    let handle = tokio::spawn(kernel.run());
    let (warnings, base) =
      register_saved_tasks(&Config::make_default(), &pc, &snapshot)
        .await
        .unwrap();
    assert_eq!(
      warnings,
      [
        "saved folder bad path/ not restored: invalid task path: path \
         contains invalid character: ' '"
      ]
    );
    let keys: Vec<&str> = base.paths().collect();
    assert_eq!(keys, ["first/", "infra/"]);
    let folders = pc.folders(TaskSpaceId::default_space()).await;
    let folders: Vec<(String, bool)> = folders
      .iter()
      .map(|f| (f.path.to_string(), f.settings.collapsed))
      .collect();
    assert_eq!(
      folders,
      [("first".to_string(), false), ("infra".to_string(), true)]
    );
    pc.send(KernelCommand::Quit);
    handle.await.unwrap();
  }
}
