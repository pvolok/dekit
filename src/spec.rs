//! Task definitions (`layer`) and their YAML representation ([`TaskEntryYaml`]).
//! [`Source`] identifies an entry in the config. [`Base`] records the entries
//! the runner last loaded.

use std::path::Path;
use std::time::Duration;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_yaml::{Mapping, Value};

use crate::parse_shell::split_argv;

pub mod field;
pub mod flow;
pub mod layer;

pub use layer::{Def, TaskLayer, TaskSpec};

/// A YAML mapping for a task entry under `tasks:`.
/// The runner and console also use this shape for defaults and partial
/// overrides. [`TaskLayer`] holds the parsed task settings.
#[derive(
  Clone, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize,
)]
#[serde(transparent)]
pub struct TaskEntryYaml {
  pub values: Mapping,
}

impl From<Mapping> for TaskEntryYaml {
  fn from(values: Mapping) -> Self {
    Self { values }
  }
}

impl TaskEntryYaml {
  /// A task that runs this argv.
  pub fn with_cmd(argv: Vec<String>) -> TaskEntryYaml {
    let mut spec = TaskEntryYaml::default();
    spec.set_strings("cmd", argv);
    spec
  }

  pub fn get(&self, key: &str) -> Option<&Value> {
    self.values.get(key)
  }

  /// Sets or, with `None`, removes a key, keeping the keys in order.
  pub fn set(&mut self, key: &str, value: Option<Value>) {
    let key = Value::String(key.to_string());
    let Some(value) = value else {
      self.values.retain(|k, _| *k != key);
      return;
    };
    let rank = |key: &Value| {
      key
        .as_str()
        .and_then(|key| TaskLayer::KEYS.iter().position(|k| *k == key))
        .unwrap_or(usize::MAX)
    };
    // One there keeps its place, and one ranked last goes last.
    let in_order = self.values.contains_key(&key)
      || self
        .values
        .keys()
        .last()
        .is_none_or(|last| rank(last) <= rank(&key));
    self.values.insert(key, value);
    if !in_order {
      let mut entries: Vec<(Value, Value)> =
        std::mem::take(&mut self.values).into_iter().collect();
      entries.sort_by_key(|(key, _)| rank(key));
      self.values = entries.into_iter().collect();
    }
  }

  pub fn label(&self) -> Option<&str> {
    self.get("label").and_then(Value::as_str)
  }

  pub fn set_label(&mut self, label: Option<&str>) {
    self.set("label", label.map(|label| Value::String(label.to_string())));
  }

  pub fn strings(&self, key: &str) -> Vec<String> {
    match self.get(key) {
      Some(Value::Sequence(items)) => items
        .iter()
        .filter_map(|item| item.as_str().map(String::from))
        .collect(),
      _ => Vec::new(),
    }
  }

  pub fn set_strings(&mut self, key: &str, items: Vec<String>) {
    let value = (!items.is_empty())
      .then(|| Value::Sequence(items.into_iter().map(Value::String).collect()));
    self.set(key, value);
  }

  pub fn argv(&self) -> Option<Vec<String>> {
    match self.get("cmd")? {
      Value::Sequence(_) => Some(self.strings("cmd")),
      Value::String(line) => crate::parse_shell::split_argv(line).ok(),
      _ => None,
    }
  }

  /// The command as one line a shell would split back into the argv.
  pub fn cmd_line(&self) -> Option<String> {
    if let Some(script) = self.get("script").and_then(Value::as_str) {
      return Some(script.to_string());
    }
    Some(join_argv(&self.argv()?))
  }
}

/// A folder's settings as recorded in the config base and upgrade snapshots.
#[derive(
  Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize,
)]
pub struct FolderSpec {
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub collapsed: bool,
}

/// The config's entries as the runner last took them in, by path and in
/// the config's order. What a task's entry said is the task's
/// ([`Def::base`]), so only a folder's is here. A reload carried out is
/// what changes it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Base(IndexMap<String, BaseEntry>);

/// Where an entry is, and for a folder what it said.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BaseEntry {
  #[serde(flatten)]
  pub source: Source,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub spec: Option<FolderSpec>,
}

impl Base {
  /// Whether there was an entry at the path, a folder's ending in `/`.
  pub fn contains(&self, path: &str) -> bool {
    self.0.contains_key(path)
  }

  /// What the entry of the folder at the path said.
  pub fn folder(&self, path: &str) -> Option<&FolderSpec> {
    self.0.get(path)?.spec.as_ref()
  }

  /// The entries, in order.
  pub fn entries(&self) -> impl Iterator<Item = &BaseEntry> {
    self.0.values()
  }

  /// The entries' paths, in order, a folder's ending in `/`.
  pub fn paths(&self) -> impl Iterator<Item = &str> {
    self.0.keys().map(String::as_str)
  }

  pub fn remove(&mut self, path: &str) {
    self.0.shift_remove(path);
  }

  /// As a snapshot saves it.
  pub fn saved(&self) -> Vec<BaseEntry> {
    self.entries().cloned().collect()
  }

  /// As a snapshot saved it.
  pub fn of_saved(entries: &[BaseEntry]) -> Base {
    entries.iter().cloned().collect()
  }
}

/// Entries in that order.
impl FromIterator<BaseEntry> for Base {
  fn from_iter<I: IntoIterator<Item = BaseEntry>>(entries: I) -> Self {
    let entries = entries.into_iter();
    Base(entries.map(|e| (e.source.entry_path(), e)).collect())
  }
}

/// A task's or folder's entry in the config: the file, relative to the
/// project root, and its key under `tasks:` there. `mount` is the path the file's
/// tasks are under (`load: {at: ...}`).
#[derive(
  Clone,
  Debug,
  Default,
  Deserialize,
  Eq,
  Hash,
  Ord,
  PartialEq,
  PartialOrd,
  Serialize,
)]
pub struct Source {
  pub file: String,
  pub key: String,
  #[serde(default, skip_serializing_if = "String::is_empty")]
  pub mount: String,
}

impl Source {
  /// The path of the task or folder the entry is at.
  pub fn path(&self) -> String {
    let key = self.key.strip_suffix('/').unwrap_or(&self.key);
    crate::kernel::task_path::join(&self.mount, key)
  }

  /// The same, a folder's ending in `/`: a task and a folder are never
  /// the same entry.
  pub fn entry_path(&self) -> String {
    match self.is_folder() {
      true => format!("{}/", self.path()),
      false => self.path(),
    }
  }

  /// Whether this path is the one the entry is at.
  pub fn is_at(&self, path: Option<&str>) -> bool {
    path == Some(self.path().as_str())
  }

  /// Whether it is a folder's entry: its key ends in `/`.
  pub fn is_folder(&self) -> bool {
    self.key.ends_with('/')
  }
}

/// A path as a config writes it: `/` between its parts on every platform,
/// so a file written on Windows reads the same elsewhere.
pub fn written_path(path: &Path) -> String {
  let path = path.to_string_lossy();
  if cfg!(windows) {
    path.replace('\\', "/")
  } else {
    path.into_owned()
  }
}

/// The largest unit that states it exactly: `90s`, `2m`, `250ms`.
pub fn format_duration(duration: Duration) -> String {
  let ms = duration.as_millis();
  if ms == 0 || !ms.is_multiple_of(1000) {
    return format!("{ms}ms");
  }
  let s = ms / 1000;
  if s.is_multiple_of(3600) {
    format!("{}h", s / 3600)
  } else if s.is_multiple_of(60) {
    format!("{}m", s / 60)
  } else {
    format!("{s}s")
  }
}

/// An argv as one line `split_argv` reads back, as a shell would: words
/// with spaces or specials quoted.
pub fn join_argv(argv: &[String]) -> String {
  argv
    .iter()
    .enumerate()
    .map(|(i, arg)| {
      let plain = !arg.is_empty()
        && !arg.starts_with('~')
        && arg.chars().all(|c| {
          c.is_alphanumeric() || "-_./:=,+@%^~".contains(c) || !c.is_ascii()
        })
        // The program can be a keyword or an assignment too.
        && (i > 0 || split_argv(arg).is_ok_and(|words| words == [arg.as_str()]));
      if plain {
        arg.clone()
      } else if !arg.contains('\'') {
        format!("'{arg}'")
      } else {
        let mut quoted = String::from('"');
        for c in arg.chars() {
          if matches!(c, '"' | '\\' | '$' | '`') {
            quoted.push('\\');
          }
          quoted.push(c);
        }
        quoted.push('"');
        quoted
      }
    })
    .collect::<Vec<_>>()
    .join(" ")
}

/// What shows in place of a variable's value.
pub const HIDDEN_VALUE: &str = "••••";

/// Hides the value of a variable, `env.NAME`: what it is set to can be a
/// secret. One that is unset, or not there, still shows as such.
pub fn hide_env(key: &str, value: &mut Option<Value>) {
  if key.starts_with("env.")
    && let Some(value) = value.as_mut().filter(|value| !value.is_null())
  {
    *value = HIDDEN_VALUE.into();
  }
}

/// The value as a short line for a diff: a string as it is, anything
/// else in flow style, `[sh, -c, "a b"]`.
pub fn show_value(value: Option<&Value>) -> String {
  match value {
    None => "—".to_string(),
    Some(Value::String(text)) => text.clone(),
    Some(value) => flow::flow(value),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn removing_a_key_keeps_the_others_in_order() {
    // In the order a spec lists keys, so only the removal moves any.
    let mut spec: TaskEntryYaml = serde_yaml::from_str(
      "{cmd: [a], deps: [x], tags: [t], cwd: /x, env: {A: '1', B: '2', C: '3'}}",
    )
    .unwrap();
    spec.set("cmd", None);
    let keys: Vec<&str> =
      spec.values.keys().filter_map(Value::as_str).collect();
    assert_eq!(keys, ["deps", "tags", "cwd", "env"]);
  }

  fn round_trip(yaml: &str) -> TaskEntryYaml {
    let entry: TaskEntryYaml = serde_yaml::from_str(yaml).unwrap();
    let written = TaskLayer::from_entry(&entry, Path::new("/proj"))
      .unwrap()
      .entry();
    let again = TaskLayer::from_entry(&written, Path::new("/x"))
      .unwrap()
      .entry();
    assert_eq!(written, again, "{yaml}");
    written
  }

  #[test]
  fn reads_back_what_it_writes() {
    let spec = round_trip(
      "
label: Web
type: job
cmd: npm run 'my script'
deps: [db, cache]
tags: [front]
cwd: web
env: {A: '1', B: null}
add_path: [bin]
autostart: true
autorestart: on-failure
stop: {signal: SIGINT, group: false, timeout: 90s}
log: {dir: logs, mode: truncate}
scrollback_len: 5000
",
    );
    assert_eq!(spec.get("cwd").unwrap(), "/proj/web");
    assert_eq!(spec.strings("deps"), ["cache", "db"]);
    assert_eq!(
      spec.argv().unwrap(),
      ["npm", "run", "my script"].map(String::from)
    );
    assert_eq!(spec.cmd_line().unwrap(), "npm run 'my script'");
    assert_eq!(spec.get("type").unwrap(), "job");

    for yaml in [
      "cmd: x\nready: {log: listening, timeout: 1m}",
      "cmd: x\nready: {tcp: 5432}",
      "cmd: x\nready: {tcp: 'db:5432', interval: 250ms}",
      "cmd: x\nready: {tcp: '[::1]:80'}",
      "cmd: x\nready: {http: 'http://localhost:3000/health'}",
      "cmd: x\nready: {cmd: [pg_isready]}",
      "cmd: x\nready: {file: /tmp/ok}",
      #[cfg(unix)]
      "cmd: x\nready: {sd_notify: true, timeout: 30s}",
      "cmd: x\nstop: SIGHUP",
      "cmd: x\nstop: {keys: ['<C-c>', '<Enter>']}",
      "cmd: x\nstop: {cmd: [podman, compose, down]}",
      "cmd: x\nlog: false",
      "cmd: x\nlog: true",
      "script: /proj/a.js",
    ] {
      round_trip(yaml);
    }
  }

  #[test]
  fn keys_stay_in_order() {
    let mut a: TaskEntryYaml = serde_yaml::from_str("cmd: [x]").unwrap();
    a.set(
      "env",
      Some(serde_yaml::from_str("{A: '1', B: '2'}").unwrap()),
    );
    a.set_label(Some("X"));
    let keys: Vec<&str> = a.values.keys().filter_map(Value::as_str).collect();
    assert_eq!(keys, ["label", "cmd", "env"]);
  }

  #[test]
  fn shows_values_as_flow_yaml() {
    let value: Value =
      serde_yaml::from_str("[sleep, '60', a b, 'yes']").unwrap();
    assert_eq!(show_value(Some(&value)), r#"[sleep, "60", "a b", "yes"]"#);
    assert_eq!(show_value(None), "—");
  }

  #[test]
  fn durations_and_argv_lines() {
    assert_eq!(format_duration(Duration::from_millis(250)), "250ms");
    assert_eq!(format_duration(Duration::from_secs(90)), "90s");
    assert_eq!(format_duration(Duration::from_secs(120)), "2m");
    assert_eq!(format_duration(Duration::from_secs(7200)), "2h");
    for argv in [
      &["a", "b c", "it's", "", "$HOME"][..],
      &["sh", "-c", "echo 'hi' $HOME `id`"],
      &["ls", "~/x", "a~b"],
      &["FOO=1", "x"],
      &["if", "then"],
    ] {
      let argv: Vec<String> = argv.iter().map(|arg| arg.to_string()).collect();
      let line = join_argv(&argv);
      assert_eq!(split_argv(&line).unwrap(), argv, "{line}");
    }
    let words = |line: &str| split_argv(line).unwrap();
    assert_eq!(join_argv(&words("make CC=gcc a~b")), "make CC=gcc a~b");
    assert_eq!(join_argv(&words("'if' then")), "'if' then");
  }
}
