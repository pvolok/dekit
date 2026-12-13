//! Helpers for the unit tests.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::task::ConfigTask;
use crate::kernel::kernel_message::{TaskDescription, TaskInfo};
use crate::kernel::task::{TaskId, TaskKind, TaskState};
use crate::kernel::task_key::TaskSpaceId;
use crate::kernel::task_path::TaskPath;
use crate::spec::{Def, Source, TaskEntryYaml, TaskLayer};
use crate::upgrade::snapshot as snap;

/// A definition as YAML writes it.
pub fn spec(yaml: &str) -> TaskEntryYaml {
  serde_yaml::from_str(yaml).unwrap()
}

/// An entry as a layer, relative paths in it from `/p`.
pub fn layer(yaml: &str) -> TaskLayer {
  TaskLayer::from_entry(&spec(yaml), Path::new("/p")).unwrap()
}

/// A task that has what `yaml` says, with nothing changed here.
pub fn def(yaml: &str) -> Def {
  Def::of(layer(yaml)).unwrap()
}

/// The config task at `path`, in `dekit.yaml` under that key.
pub fn config_task(path: &str, yaml: &str) -> ConfigTask {
  ConfigTask {
    path: path.into(),
    source: Some(source(path)),
    layer: Arc::new(layer(yaml)),
  }
}

/// Task 1 as a snapshot has it: at `path`, with the definition `yaml` and
/// a blank screen.
pub fn saved_task(
  path: &str,
  yaml: &str,
  state: snap::TaskState,
) -> snap::Task {
  snap::Task {
    id: 1,
    space: String::new(),
    path: Some(path.to_string()),
    pinned: false,
    state,
    vetoed: false,
    killed: false,
    start_failed: false,
    stop_timed_out: false,
    saved_pin: false,
    attempts: 0,
    last_start_secs_ago: None,
    runs: 0,
    last: None,
    timer_ms: None,
    base: spec(yaml),
    changes: TaskEntryYaml::default(),
    run_spec: None,
    origin: None,
    process: frozen(),
  }
}

/// What a task with no process and a blank screen freezes to.
pub fn frozen() -> snap::ProcessTask {
  let size = crate::term::Size {
    width: 80,
    height: 24,
  };
  snap::ProcessTask {
    sd_notify: None,
    instance: None,
    screen: crate::term::screen::Screen::new(size, 0).snapshot(),
  }
}

/// The entry `key` in `dekit.yaml`.
pub fn source(key: &str) -> Source {
  Source {
    file: "dekit.yaml".into(),
    key: key.into(),
    mount: String::new(),
  }
}

/// An idle task at `path` as the entry `from` says `spec`, or the
/// runner's own that has it.
pub fn task(
  id: usize,
  path: &str,
  spec: TaskEntryYaml,
  from: Option<Source>,
) -> TaskDescription {
  let yaml = serde_yaml::to_string(&spec).unwrap();
  let def = match &from {
    Some(_) => def(&yaml),
    None => Def::new(Default::default(), layer(&yaml)).unwrap(),
  };
  described(id, path, def, from)
}

/// An idle task at `path`, defined by `def`, that comes from `origin`.
pub fn described(
  id: usize,
  path: &str,
  def: Def,
  origin: Option<Source>,
) -> TaskDescription {
  TaskDescription {
    info: TaskInfo {
      id: TaskId(id),
      space: TaskSpaceId::default_space(),
      path: Some(TaskPath::new(path).unwrap()),
      label: None,
      kind: TaskKind::Service,
      state: TaskState::Idle,
      reason: None,
      wanted: false,
      live: false,
      runs: 0,
      last: None,
      vt: None,
    },
    def: Some(def),
    origin,
  }
}

impl TaskDescription {
  /// The entry as the runner would report it over RPC.
  pub fn entry(&self) -> Option<TaskEntryYaml> {
    crate::dekit::server::rpc_task_described(self).spec
  }
}

/// The runner with these tasks and no folders.
pub fn live_with(
  tasks: impl IntoIterator<Item = TaskDescription>,
) -> crate::reload::Live {
  crate::reload::Live {
    tasks: tasks.into_iter().collect(),
    folders: Vec::new(),
  }
}

/// A fresh dir under the system temp dir; removed when dropped.
pub struct TempDir(pub PathBuf);

impl TempDir {
  pub fn new(name: &str) -> Self {
    let dir =
      std::env::temp_dir().join(format!("dekit-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
  }
}

impl Drop for TempDir {
  fn drop(&mut self) {
    let _ = std::fs::remove_dir_all(&self.0);
  }
}
