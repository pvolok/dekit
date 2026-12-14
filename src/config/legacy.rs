use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use crate::cfg::CfgCx;
use crate::config::config::Config;
use crate::config::hook::Hook;
use crate::config::keymap::KeymapConfig;
use crate::config::log::LogConfig;
use crate::config::task::ConfigTask;
use crate::config::task_log::TaskLogConfig;
use crate::config::tui::{
  EventBindings, SidebarConfig, ThemeMode, TipsConfig, TuiConfig,
};
use crate::kernel::task::RestartMode;
use crate::kernel::task_path::{path_name, unique};
use crate::spec::TaskLayer;
use crate::spec::field::{Field, Map};
use crate::spec::layer::{Argv, Deps, LogLayer, StopLayer};
use crate::task::config_tasks::current_dir;

impl From<crate::mprocs::config::Config> for Config {
  fn from(legacy: crate::mprocs::config::Config) -> Self {
    let cx = CfgCx::new(current_dir());
    let defaults = TaskLayer {
      log: log_layer(legacy.proc_log, &cx),
      scrollback_len: Field::Set(legacy.scrollback_len),
      mouse_scroll_speed: Field::Set(legacy.mouse_scroll_speed),
      ..TaskLayer::default()
    };
    // A proc's name is its label, and its path the name made a path.
    let mut taken = HashSet::new();
    let paths: HashMap<String, String> = legacy
      .procs
      .iter()
      .map(|proc| {
        let path = unique(&path_name(&proc.name), |path| taken.contains(path));
        taken.insert(path.clone());
        (proc.name.clone(), path)
      })
      .collect();
    Config {
      runner: None,
      log: LogConfig::default(),
      tasks: legacy
        .procs
        .into_iter()
        .map(|proc| task_config(&paths, proc, &cx))
        .collect(),
      folders: Vec::new(),
      defaults: Arc::new(defaults),
      tui: TuiConfig {
        sidebar: SidebarConfig {
          title: legacy.proc_list_title,
          width: legacy.proc_list_width,
        },
        tips: TipsConfig {
          show: !legacy.hide_keymap_window,
        },
        zoom_tip: true,
        theme: ThemeMode::Auto,
        on: EventBindings::builtin(),
      },
      keymap: KeymapConfig::classic(),
      on_init: legacy.on_init.map(Hook::LegacyAction),
      on_idle: legacy.on_all_finished.map(Hook::LegacyAction),
      system_shell: true,
      warnings: Vec::new(),
      watched: Vec::new(),
      agent: None,
    }
  }
}

/// A log with its paths whole.
fn log_layer(log: Option<TaskLogConfig>, cx: &CfgCx) -> Field<LogLayer> {
  let whole = |path: Option<PathBuf>| path.map(|path| cx.resolve_path(path));
  Field::given(log.map(|log| {
    LogLayer::of(&TaskLogConfig {
      dir: whole(log.dir),
      file: whole(log.file),
      ..log
    })
  }))
}

/// A proc as a task: its paths whole, as in any definition.
fn task_config(
  paths: &HashMap<String, String>,
  legacy: crate::mprocs::config::ProcConfig,
  cx: &CfgCx,
) -> ConfigTask {
  let cmd = match legacy.cmd {
    crate::mprocs::config::CmdConfig::Cmd { cmd } => cmd,
    crate::mprocs::config::CmdConfig::Shell { shell } => {
      crate::parse_shell::system_argv(&shell)
    }
  };
  let deps: Vec<String> = legacy
    .deps
    .into_iter()
    .map(|dep| paths.get(&dep).cloned().unwrap_or(dep))
    .collect();
  let env = legacy.env.map(|env| {
    Map(
      env
        .into_iter()
        .map(|(name, value)| (name, Field::of(value)))
        .collect(),
    )
  });
  let layer = TaskLayer {
    label: Field::Set(legacy.name.clone()),
    cmd: Field::Set(Argv(cmd)),
    deps: match deps.is_empty() {
      true => Field::Inherit,
      false => Field::Set(Deps::new(deps)),
    },
    cwd: Field::given(legacy.cwd.map(|cwd| cx.resolve_path(cwd))),
    env: Field::given(env),
    add_path: Field::given((!legacy.add_path.is_empty()).then(|| {
      let paths = legacy.add_path.iter();
      paths.map(|path| cx.resolve_path(path)).collect()
    })),
    autostart: Field::Set(legacy.autostart),
    autorestart: Field::Set(match legacy.autorestart {
      true => RestartMode::OnFailure,
      false => RestartMode::Never,
    }),
    stop: Field::Set(StopLayer {
      signal: Field::Set(legacy.stop),
      timeout: Field::Inherit,
    }),
    log: log_layer(legacy.log, cx),
    scrollback_len: Field::Set(legacy.scrollback_len),
    mouse_scroll_speed: Field::Set(legacy.mouse_scroll_speed),
    ..TaskLayer::default()
  };
  ConfigTask {
    path: paths[&legacy.name].clone(),
    source: None,
    layer: Arc::new(layer),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::config::task_log::default_log_filename;
  use crate::mprocs::{config::ConfigContext, settings::Settings};

  #[test]
  fn names_procs_by_label_at_paths_made_from_their_names() {
    let yaml = "procs:\n  npm run dev: 'true'\n  web: 'true'\n  web/dev: 'true'\n  \
                build:watch: {shell: 'true', deps: [npm run dev, web/dev]}\n  \
                npm_run_dev: 'true'\n";
    let legacy = crate::mprocs::config::Config::from_value(
      &serde_yaml::from_str(yaml).unwrap(),
      &ConfigContext {
        path: "mprocs.yaml".into(),
      },
      &Settings::default(),
    )
    .unwrap();
    let config = Config::from(legacy);
    let tasks: Vec<(&str, &str)> = config
      .tasks
      .iter()
      .map(|task| {
        (
          task.path.as_str(),
          task.layer.label.value().unwrap().as_str(),
        )
      })
      .collect();
    assert_eq!(
      tasks,
      [
        ("npm_run_dev", "npm run dev"),
        ("web", "web"),
        ("web_dev", "web/dev"),
        ("build_watch", "build:watch"),
        ("npm_run_dev-2", "npm_run_dev"),
      ]
    );
    assert_eq!(config.tasks[3].deps(), ["npm_run_dev", "web_dev"]);
    for task in &config.tasks {
      let def = crate::spec::Def::of(task.flat(&config.defaults)).unwrap();
      assert_eq!(def.spec().label.as_ref(), task.layer.label.value());
      assert_eq!(def.flat().cmd, task.layer.cmd);
      assert!(task.source.is_none());
    }
    // The log files are named as mprocs named them.
    for task in &config.tasks[..4] {
      assert_eq!(
        default_log_filename(&task.path),
        default_log_filename(task.layer.label.value().unwrap())
      );
    }
  }
  /// A proc's paths are from the current directory, and whole as in any
  /// definition, so an edit made from what it has is taken.
  #[tokio::test]
  async fn a_proc_with_relative_paths_can_be_edited() {
    use crate::command::{Command, execute};
    use crate::target::Target;
    use crate::task::config_tasks::register_idle_config_tasks;
    let yaml = "proc_log: {dir: logs}\nprocs:\n  web:\n    cmd: [web]\n    \
                cwd: app/../web\n    add_path: bin\n    log: {file: out.log}\n";
    let legacy = crate::mprocs::config::Config::from_value(
      &serde_yaml::from_str(yaml).unwrap(),
      &ConfigContext {
        path: "mprocs.yaml".into(),
      },
      &Settings::default(),
    )
    .unwrap();
    let config = Config::from(legacy);
    let dir = current_dir();
    let flat = config.tasks[0].flat(&config.defaults);
    assert_eq!(flat.cwd.value(), Some(&dir.join("web")));
    assert_eq!(flat.add_path.value(), Some(&vec![dir.join("bin")]));
    let log = flat.log.value().unwrap();
    assert_eq!(log.file.value(), Some(&dir.join("out.log")));
    let defaults = config.defaults.log.value().unwrap();
    assert_eq!(defaults.dir.value(), Some(&dir.join("logs")));

    let kernel = crate::kernel::kernel::Kernel::new();
    let pc = kernel.context();
    let handle = tokio::spawn(kernel.run());
    register_idle_config_tasks(&config, &pc).await.unwrap();
    let mut spec = crate::reload::describe(&pc)
      .await
      .remove(0)
      .entry()
      .unwrap();
    spec.set_label(Some("Web"));
    let update = Command::Update {
      target: Target::glob("web"),
      changes: crate::test_util::spec("{label: Web}"),
      was: Some(Default::default()),
      restart: false,
    };
    execute(&pc, &config, &update).await.unwrap();
    let tasks = crate::reload::describe(&pc).await;
    assert_eq!(tasks[0].entry(), Some(spec));
    pc.send(crate::kernel::kernel_message::KernelCommand::Quit);
    handle.await.unwrap();
  }
}
