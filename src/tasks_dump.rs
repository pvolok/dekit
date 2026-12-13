//! The tasks a runner has, written as a config: what `dekit.yaml` in the
//! project's root would say for them to be as they are.

use std::path::Path;

use indexmap::IndexMap;
use serde::Serialize;
use serde_yaml::{Mapping, Value};

use crate::protocol::rpc::RpcTaskInfo;
use crate::spec::{HIDDEN_VALUE, TaskEntryYaml, TaskLayer, flow::flow};
use crate::tasks_diff::relative_entry;

#[derive(Clone, Debug, Default, Serialize)]
pub struct TasksDump {
  /// The entries by path, in list order.
  pub tasks: IndexMap<String, TaskEntryYaml>,
}

impl TasksDump {
  /// The tasks a config can have: those made from a definition, outside
  /// other spaces. Paths in the values are from `root`.
  pub fn of(tasks: &[RpcTaskInfo], root: &Path) -> anyhow::Result<TasksDump> {
    let mut dump = TasksDump::default();
    for task in tasks.iter().filter(|task| !task.path.starts_with('@')) {
      let Some(spec) = &task.spec else {
        continue;
      };
      // Read, for its keys to come in the order an entry has them.
      let mut entry = TaskLayer::from_flat(spec)?.entry();
      relative_entry(&mut entry.values, root);
      dump.tasks.insert(task.path.clone(), entry);
    }
    Ok(dump)
  }

  /// Takes the values of the variables out; whether there were any.
  pub fn hide_env(&mut self) -> bool {
    let envs = self.tasks.values_mut().filter_map(|entry| {
      entry.values.get_mut("env").and_then(Value::as_mapping_mut)
    });
    let mut hidden = false;
    for (_, value) in envs.flatten().filter(|(_, value)| !value.is_null()) {
      *value = HIDDEN_VALUE.into();
      hidden = true;
    }
    hidden
  }

  pub fn text(&self) -> String {
    if self.tasks.is_empty() {
      return "tasks: {}\n".to_string();
    }
    let mut text = "tasks:\n".to_string();
    for (path, entry) in &self.tasks {
      for line in entry_text(path, &entry.values).lines() {
        text.push_str(&format!("  {line}\n"));
      }
    }
    text
  }
}

/// An entry as YAML, each setting on a line and each variable on its own.
pub fn entry_text(path: &str, values: &Mapping) -> String {
  let mut text = format!("{}:\n", flow(&path.into()));
  for (key, value) in values {
    let key = flow(key);
    match value
      .as_mapping()
      .filter(|env| key == "env" && !env.is_empty())
    {
      Some(env) => {
        text.push_str("  env:\n");
        for (name, value) in env {
          let line = format!("    {}: {}\n", flow(name), flow(value));
          text.push_str(&line);
        }
      }
      None => text.push_str(&format!("  {key}: {}\n", flow(value))),
    }
  }
  text
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::config::config::Config;
  use crate::test_util::TempDir;

  /// The tasks of this config, dumped from its own directory.
  fn dump(config: &Config, root: &Path) -> TasksDump {
    let tasks: Vec<RpcTaskInfo> = config
      .tasks
      .iter()
      .enumerate()
      .map(|(id, task)| {
        let flat = task.layer.on(&config.defaults);
        serde_json::from_value(serde_json::json!({
          "id": id, "path": task.path, "state": "idle", "spec": flat.entry(),
        }))
        .unwrap()
      })
      .collect();
    TasksDump::of(&tasks, root).unwrap()
  }

  /// A dump put in place of the config gives the same tasks, whatever
  /// their settings, with `defaults` written out.
  #[test]
  fn a_dump_loads_as_the_same_tasks() {
    let dir = TempDir::new("tasks-dump");
    let root = dunce::canonicalize(&dir.0).unwrap();
    let load = |text: &str| {
      std::fs::write(root.join("dekit.yaml"), text).unwrap();
      Config::load_dir(&root).unwrap()
    };
    let config = load(
      r#"
defaults: {env: {COMMON: c, GONE: g}, scrollback_len: 50}
tasks:
  web/api:
    label: "The: API #1"
    cmd: ["sh", "-c", "echo \"$A\" 'b', [c] \\ \n next", "", "yes", "010"]
    cwd: web
    env: {A: "a: b # c", NUM: "1", EMPTY: "", GONE: null}
    deps: [db]
    tags: [x, "on"]
    ready: {http: "http://localhost:3000/health"}
    autorestart: on-failure
    stop: {signal: SIGINT, group: false, timeout: 9s}
    log: {dir: logs, file: "{name}.log", mode: truncate}
    add_path: [bin, /opt/bin]
  db: {cmd: pg -D 'my data', ready: {log: "ready to accept"}, autostart: true}
  job: {script: run.js, type: job, pty: false, stop: {keys: ["<C-c>"]}}
  quiet: {cmd: [q], cwd: /elsewhere, log: false}
"#,
    );
    let first = dump(&config, &root);
    let text = first.text();
    assert!(text.contains("    cwd: web\n"), "{text}");
    assert!(text.contains("    script: run.js\n"), "{text}");
    assert!(text.contains("{dir: logs, "), "{text}");
    assert!(text.contains("      GONE: null\n"), "{text}");
    let again = load(&text);
    let flat = |config: &Config| -> Vec<(String, TaskEntryYaml)> {
      let tasks = config.tasks.iter();
      tasks
        .map(|task| {
          let flat = task.layer.on(&config.defaults);
          (task.path.clone(), flat.entry())
        })
        .collect()
    };
    assert_eq!(flat(&again), flat(&config), "{text}");
    assert_eq!(dump(&again, &root).text(), text);

    let mut hidden = first;
    assert!(hidden.hide_env());
    let text = hidden.text();
    assert!(text.contains("      NUM: ••••\n"), "{text}");
    assert!(text.contains("      GONE: null\n"), "{text}");
    assert!(!text.contains("a: b # c"), "{text}");
    load("tasks: {}\n");
    assert_eq!(TasksDump::default().text(), "tasks: {}\n");
  }
}
