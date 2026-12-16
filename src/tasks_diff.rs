//! What the runner has otherwise than its config as last loaded, in the
//! project's terms: the tasks changed, removed, and added here. It only
//! tells; nothing is written to a file.

use std::collections::HashSet;
use std::path::Path;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_yaml::{Mapping, Value};

use crate::project::relative_path;
use crate::reload::Live;
use crate::spec::{Base, HIDDEN_VALUE, TaskLayer, hide_env, show_value};

/// Result of `tasks-diff`.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct TasksDiff {
  /// What each file says otherwise, the files in the config's order, then
  /// what no file has.
  pub tasks: Vec<TaskDiff>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TaskDiff {
  pub kind: DiffKind,
  /// The task's path, in the config if it has it; a folder's ends in `/`.
  pub path: String,
  /// The config file that has it, from the project root, and the path
  /// that file's tasks are under.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub file: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub at: Option<String>,
  /// What a changed task has otherwise; of an added one, all that it has
  /// over `defaults`.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub keys: Vec<KeyDiff>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiffKind {
  Changed,
  /// In the config, and removed here.
  Removed,
  /// Here, and not in the config.
  Added,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct KeyDiff {
  /// A spec key, as `stop.signal` or `env.NAME`, or `path` for one moved.
  pub key: String,
  /// Absent where it is not set. A variable that is unset is null.
  #[serde(default, skip_serializing_if = "Option::is_none", with = "present")]
  pub config: Option<Value>,
  #[serde(default, skip_serializing_if = "Option::is_none", with = "present")]
  pub here: Option<Value>,
}

/// A value that is there, though null.
mod present {
  use super::*;

  pub fn serialize<S: serde::Serializer>(
    value: &Option<Value>,
    to: S,
  ) -> Result<S::Ok, S::Error> {
    value.serialize(to)
  }

  pub fn deserialize<'de, D: serde::Deserializer<'de>>(
    from: D,
  ) -> Result<Option<Value>, D::Error> {
    Value::deserialize(from).map(Some)
  }
}

/// Compares the tasks with the config as they last took it in: `base` is
/// its entries, and each task has what its own said. Paths in the values
/// are from `root`.
pub fn tasks_diff(
  base: &Base,
  defaults: &TaskLayer,
  root: &Path,
  live: &Live,
) -> TasksDiff {
  let here = live.paths();
  let placed = live.placed(|path| base.contains(path));
  let tasks = live.by_path();
  let def = |at: &str| tasks.get(at).and_then(|task| task.def.as_ref());
  let keys = |from: &TaskLayer, to: &TaskLayer| -> Vec<KeyDiff> {
    let value = |layer: &TaskLayer, key: &str| {
      layer
        .edit_value(key)
        .map(|value| relative(key, value, root))
    };
    let keys = from.changed_keys(to).into_iter();
    keys
      .map(|key| KeyDiff {
        config: value(from, &key),
        here: value(to, &key),
        key,
      })
      .collect()
  };

  let mut files: IndexMap<_, Vec<TaskDiff>> = IndexMap::new();
  for entry in base.entries() {
    let source = &entry.source;
    let path = source.entry_path();
    let (kind, keys) = match placed.get(&path) {
      None => (DiffKind::Removed, Vec::new()),
      Some(at) => {
        let moved = (*at != path).then(|| KeyDiff {
          key: "path".to_string(),
          config: Some(path.as_str().into()),
          here: Some(at.as_str().into()),
        });
        let set = def(at).map(|def| keys(def.base(), def.flat()));
        let keys = moved.into_iter().chain(set.into_iter().flatten());
        (DiffKind::Changed, keys.collect())
      }
    };
    if kind == DiffKind::Changed && keys.is_empty() {
      continue;
    }
    let at = (!source.mount.is_empty()).then(|| source.mount.clone());
    let file = files.entry((&source.file, &source.mount)).or_default();
    file.push(TaskDiff {
      kind,
      path,
      file: Some(source.file.clone()),
      at,
      keys,
    });
  }
  let in_base: HashSet<&String> =
    base.paths().filter_map(|path| placed.get(path)).collect();
  let added = here.iter().filter(|path| !in_base.contains(path));
  let added = added.filter_map(|path| {
    let keys = match def(path) {
      Some(def) => keys(defaults, def.flat()),
      None if path.ends_with('/') => Vec::new(),
      // Not made from a definition: a config has no such task.
      None => return None,
    };
    Some(TaskDiff {
      kind: DiffKind::Added,
      path: path.clone(),
      file: None,
      at: None,
      keys,
    })
  });
  TasksDiff {
    tasks: files.into_values().flatten().chain(added).collect(),
  }
}

/// The settings of an entry, the paths in them from the project root.
pub fn relative_entry(values: &mut Mapping, root: &Path) {
  for (key, value) in values {
    let key = key.as_str().unwrap_or_default();
    *value = relative(key, std::mem::take(value), root);
  }
}

/// The value with the paths in it from the project root.
pub fn relative(key: &str, value: Value, root: &Path) -> Value {
  let path = |value: Value| match value {
    Value::String(path) => relative_path(Path::new(&path), root).into(),
    value => value,
  };
  match (key, value) {
    ("cwd" | "script" | "log.dir" | "log.file", value) => path(value),
    ("add_path", Value::Sequence(paths)) => {
      Value::Sequence(paths.into_iter().map(path).collect())
    }
    ("log", Value::Mapping(mut log)) => {
      for key in ["dir", "file"] {
        if let Some(at) = log.get_mut(key) {
          *at = path(std::mem::take(at));
        }
      }
      Value::Mapping(log)
    }
    (_, value) => value,
  }
}

/// What a `TasksDiff` reads as, one line each.
enum Line {
  Blank,
  /// Where the tasks under it are.
  File(String),
  Task {
    mark: &'static str,
    path: String,
  },
  Key {
    key: String,
    value: String,
  },
}

impl DiffKind {
  /// As a diff marks it.
  pub fn mark(self) -> &'static str {
    match self {
      DiffKind::Changed => "~",
      DiffKind::Removed => "-",
      DiffKind::Added => "+",
    }
  }
}

impl TaskDiff {
  /// The variables with their names, and no values.
  pub fn hidden(mut self) -> TaskDiff {
    for key in &mut self.keys {
      hide_env(&key.key, &mut key.config);
      hide_env(&key.key, &mut key.here);
    }
    self
  }

  /// What one of its keys has, or what became of it, on one line.
  pub fn value_text(&self, key: &KeyDiff) -> String {
    match self.kind {
      DiffKind::Added => show_added(key),
      _ => show_change(&key.key, key.config.as_ref(), key.here.as_ref()),
    }
  }
}

impl TasksDiff {
  /// Nothing but what the config says is here.
  pub const NOTHING: &'static str = "The tasks match the config.";

  /// The variables with their names, and no values.
  pub fn hidden(self) -> TasksDiff {
    TasksDiff {
      tasks: self.tasks.into_iter().map(TaskDiff::hidden).collect(),
    }
  }

  fn lines(&self) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut last = None;
    for task in &self.tasks {
      let at = (&task.file, &task.at);
      if last != Some(at) {
        if last.is_some() {
          lines.push(Line::Blank);
        }
        last = Some(at);
        lines.push(Line::File(match at {
          (Some(file), Some(at)) => format!("{file}  (at {at})"),
          (Some(file), None) => file.clone(),
          (None, _) => "Not in the config".to_string(),
        }));
      }
      lines.push(Line::Task {
        mark: task.kind.mark(),
        path: task.path.clone(),
      });
      lines.extend(task.keys.iter().map(|key| Line::Key {
        key: key.key.clone(),
        value: task.value_text(key),
      }));
    }
    lines
  }

  /// The lines as text, the values in a column.
  pub fn text(&self) -> String {
    self.render(&crate::dekit::output::StreamStyle::plain())
  }

  /// The lines rendered with optional ANSI styling.
  pub fn render(&self, style: &crate::dekit::output::StreamStyle) -> String {
    let lines = self.lines();
    let keys = lines.iter().filter_map(|line| match line {
      Line::Key { key, .. } => Some(key.chars().count()),
      _ => None,
    });
    let width = keys.max().unwrap_or(0);
    let mut text = String::new();
    for line in lines {
      match line {
        Line::Blank => (),
        Line::File(file) => text.push_str(&style.bold(&file)),
        Line::Task { mark, path } => {
          let styled_mark = style.change_mark(mark);
          let styled_path = match mark {
            "+" => style.green(&path),
            "-" => style.red(&path),
            _ => style.bold(&path),
          };
          text.push_str(&format!("  {styled_mark} {styled_path}"));
        }
        Line::Key { key, value } => {
          let pad = " ".repeat(width.saturating_sub(key.chars().count()));
          text.push_str(&format!("      {}{pad}  {value}", style.dim(&key)));
        }
      }
      text.push('\n');
    }
    text
  }

  /// The text for an agent that is to write it into the config, with what
  /// it has to know of the files.
  pub fn for_agent(&self) -> String {
    if self.tasks.is_empty() {
      return format!("{}\n", Self::NOTHING);
    }
    format!("{}\n{AGENT_NOTE}", self.text())
  }
}

const AGENT_NOTE: &str = "\
This is how the running tasks differ from the config files: `~` is changed, \
with the config's value and the running one, `-` was removed, and `+` is in \
no file. Edit the files so that they say what is running.
- Paths and deps are written here in full. In a file marked `(at PATH)`, task \
keys and deps leave PATH out, and a dep on a task outside PATH starts with `/`.
- A changed `path` is a task that was moved or renamed: change its key, \
and its name in the deps on it.
- Relative paths in values are from the project root. In a file, they are \
from that file's directory.
- Where the file computes a value with `!js`, keep the expression if it can \
still give the value.
Then run `dekit reload --yes` and `dekit tasks-diff`: no differences means \
you are done.
";

fn show_added(key: &KeyDiff) -> String {
  match &key.here {
    Some(Value::Null) if key.key.starts_with("env.") => "unset".to_string(),
    Some(Value::String(text)) if text == HIDDEN_VALUE => {
      "set (hidden)".to_string()
    }
    here => show_value(here.as_ref()),
  }
}

/// A change of a key's value on one line; of a hidden one, what became of
/// it.
fn show_change(key: &str, was: Option<&Value>, now: Option<&Value>) -> String {
  if !key.starts_with("env.") {
    return format!("{} → {}", show_value(was), show_value(now));
  }
  let hidden =
    |value: Option<&Value>| value.is_some_and(|value| value == HIDDEN_VALUE);
  if !hidden(was) && !hidden(now) {
    let show = |value: Option<&Value>| match value {
      Some(Value::Null) => "unset".to_string(),
      value => show_value(value),
    };
    return format!("{} → {}", show(was), show(now));
  }
  let what = match (was, now) {
    (Some(Value::String(_)), Some(Value::String(_))) => "changed (hidden)",
    (_, Some(Value::String(_))) => "set (hidden)",
    (_, Some(_)) => "unset",
    (_, None) => "left out",
  };
  what.to_string()
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::spec::{BaseEntry, Source};
  use crate::test_util::{described, layer, live_with, source, spec, task};

  fn def(base: &str, here: &str) -> crate::spec::Def {
    let here = TaskLayer::from_changes(&spec(here), "/p".as_ref()).unwrap();
    crate::spec::Def::new(layer(base).into(), here).unwrap()
  }

  fn entry(source: Source) -> BaseEntry {
    BaseEntry { source, spec: None }
  }

  fn web(key: &str) -> Source {
    Source {
      file: "packages/web/tasks.yaml".into(),
      key: key.into(),
      mount: "web".into(),
    }
  }

  fn sample() -> TasksDiff {
    let base: Base = [
      entry(source("db")),
      entry(source("api")),
      entry(web("dev")),
      entry(source("old-worker")),
    ]
    .into_iter()
    .collect();
    let api = def(
      "{cmd: [api], cwd: /p/services/api, env: {PORT: '1', A: a, B: b}}",
      "{cwd: /p/services/api2, env: {PORT: '2', A: null, C: c, B: b}}",
    );
    let dev = def("{cmd: [vite], deps: [db]}", "{deps: [db, web/build]}");
    let live = live_with([
      described(1, "api", api, Some(source("api"))),
      described(2, "web/dev", dev, Some(web("dev"))),
      described(3, "db", def("{cmd: [pg]}", "{}"), Some(source("db"))),
      task(
        4,
        "web/lint",
        spec(
          "{cmd: [npm, run, lint], deps: [web/build], env: {K: v, L: null}}",
        ),
        None,
      ),
    ]);
    tasks_diff(&base, &TaskLayer::default(), "/p".as_ref(), &live)
  }

  #[test]
  fn tells_what_is_otherwise_by_file() {
    assert_eq!(
      sample().hidden().text(),
      "\
dekit.yaml
  ~ api
      cwd       services/api → services/api2
      env.PORT  changed (hidden)
      env.A     unset
      env.C     set (hidden)
  - old-worker

packages/web/tasks.yaml  (at web)
  ~ web/dev
      deps      [db] → [db, web/build]

Not in the config
  + web/lint
      cmd       [npm, run, lint]
      deps      [web/build]
      env.K     set (hidden)
      env.L     unset
"
    );
  }

  #[test]
  fn values_are_hidden_everywhere_or_shown() {
    let shown = sample();
    let hidden = serde_json::to_string(&shown.clone().hidden()).unwrap();
    for value in ["\"1\"", "\"2\"", "\"a\"", "\"c\"", "\"v\""] {
      assert!(!hidden.contains(value), "{value} in {hidden}");
    }
    let text = shown.text();
    assert!(text.contains("env.PORT  1 → 2\n"), "{text}");
    assert!(text.contains("env.A     a → unset\n"), "{text}");
    assert!(text.contains("env.K     v\n"), "{text}");
    assert!(shown.for_agent().contains("env.PORT  1 → 2\n"));
  }

  #[test]
  fn reads_back_as_it_was_sent() {
    let sent = sample();
    let json = serde_json::to_string(&sent).unwrap();
    let read: TasksDiff = serde_json::from_str(&json).unwrap();
    assert_eq!(read.tasks, sent.tasks);
  }

  /// A task not from the config is compared with `defaults`, as an entry
  /// written for it would be laid over them.
  #[test]
  fn an_added_task_leaves_out_what_defaults_say() {
    let read = |yaml| TaskLayer::from_flat(&spec(yaml)).unwrap();
    let defaults = read("{cwd: /p/x, env: {A: a}}");
    let here = read("{cmd: [x], env: {B: b}}");
    let added = crate::spec::Def::new(defaults.clone().into(), here).unwrap();
    let live = live_with([described(1, "x", added, None)]);
    let diff = tasks_diff(&Base::default(), &defaults, "/p".as_ref(), &live);
    let keys: Vec<&str> =
      diff.tasks[0].keys.iter().map(|k| k.key.as_str()).collect();
    assert_eq!(keys, ["cmd", "env.B"]);
    let none = live_with([]);
    let diff = tasks_diff(&Base::default(), &defaults, "/p".as_ref(), &none);
    assert_eq!(diff.text(), "");
  }
}
