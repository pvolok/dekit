//! A task's definition. `defaults`, a config entry, and what was changed
//! here, in the runner, are each a [`TaskLayer`]. A task's [`Def`] is the
//! entry over `defaults`, its base, with what was changed here over that;
//! what they say of each value together is a [`TaskSpec`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use indexmap::IndexMap;
use serde_yaml::{Mapping, Value};

use crate::cfg::{CfgCx, CfgDoc, CfgNode, CfgObj, FromCfg};
use crate::config::stop_signal::{STOP_KEYS, StopSignal, sig_from_cfg};
use crate::config::task::{
  DYNAMIC_TAG, NO_SHELL, REFUSED, TASK_SETTING_KEYS, argv_from_cfg, is_script,
  refuse_removed,
};
use crate::config::task_log::{LogMode, TaskLogConfig, names_each_task};
use crate::kernel::task::{RestartMode, STOP_TIMEOUT, TaskKind};
use crate::process::process_spec::SessionToken;
use crate::spec::field::{Field, Map, Part, layer};
use crate::spec::{TaskEntryYaml, format_duration};
use crate::task::ready::{DEFAULT_INTERVAL, Probe, ReadyCheck, ReadyConfig};

pub const DEFAULT_SCROLLBACK_LEN: usize = 1000;
pub const DEFAULT_MOUSE_SCROLL_SPEED: usize = 5;

// The plain values a field holds.

macro_rules! plain {
  ($($ty:ty: |$v:ident| $write:expr;)*) => {$(
    impl Part for $ty {
      fn read(node: &CfgNode<'_>, cx: &CfgCx) -> Result<Self> {
        <$ty as FromCfg>::from_cfg(node, cx)
      }
      fn write(&self) -> Value {
        let $v = self;
        $write
      }
    }
  )*};
}

plain! {
  String: |v| Value::String(v.clone());
  bool: |v| Value::Bool(*v);
  usize: |v| Value::from(*v as u64);
  PathBuf: |v| Value::String(crate::spec::written_path(v));
  Vec<String>: |v| Value::Sequence(v.iter().map(|s| Value::from(s.as_str())).collect());
  Vec<PathBuf>: |v| Value::Sequence(v.iter().map(Part::write).collect());
  Duration: |v| Value::String(format_duration(*v));
  RestartMode: |v| Value::from(v.name());
  SessionToken: |v| Value::from(v.name());
  LogMode: |v| Value::from(match v {
    LogMode::Append => "append",
    LogMode::Truncate => "truncate",
  });
  ReadyConfig: |v| write_ready(v);
}

impl Part for TaskKind {
  fn read(node: &CfgNode<'_>, _cx: &CfgCx) -> Result<Self> {
    match node.as_str()? {
      "service" => Ok(TaskKind::Service),
      "job" => Ok(TaskKind::Job),
      other => bail!(node.error(format!(
        "unknown type '{other}'; expected 'service' or 'job'"
      ))),
    }
  }

  fn write(&self) -> Value {
    Value::from(match self {
      TaskKind::Service => "service",
      TaskKind::Job => "job",
    })
  }
}

/// A `cmd`: an argv, read from an array as it is or from a string split
/// into words.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Argv(pub Vec<String>);

impl Part for Argv {
  fn read(node: &CfgNode<'_>, _cx: &CfgCx) -> Result<Self> {
    argv_from_cfg(node).map(Argv)
  }

  fn write(&self) -> Value {
    self.0.write()
  }
}

/// `deps`: task paths, from the root.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Deps(pub Vec<String>);

impl Part for Deps {
  fn read(node: &CfgNode<'_>, cx: &CfgCx) -> Result<Self> {
    let mut deps: Vec<String> = FromCfg::from_cfg(node, cx)?;
    deps.sort();
    deps.dedup();
    Ok(Deps(deps))
  }

  fn write(&self) -> Value {
    Value::Sequence(self.0.iter().map(|dep| dep.as_str().into()).collect())
  }
}

impl Deps {
  pub fn new(mut deps: Vec<String>) -> Deps {
    deps.sort();
    deps.dedup();
    Deps(deps)
  }

  /// With the tasks that were moved named by where they are.
  fn renamed(&self, moved: &HashMap<String, String>) -> Deps {
    let now = self.0.iter().map(|dep| moved.get(dep).unwrap_or(dep));
    Deps::new(now.cloned().collect())
  }
}

/// `cmd` for `script` and the other way around: two ways to say what a
/// task runs, so setting one sets both.
fn twin(key: &str) -> Option<&'static str> {
  match key {
    "cmd" => Some("script"),
    "script" => Some("cmd"),
    _ => None,
  }
}

fn write_ready(ready: &ReadyConfig) -> Value {
  let s = |text: &str| Value::String(text.to_string());
  let mut map = Mapping::new();
  match &ready.check {
    ReadyCheck::Log(text) => {
      map.insert(s("log"), s(text));
    }
    ReadyCheck::SdNotify => {
      map.insert(s("sd_notify"), Value::Bool(true));
    }
    ReadyCheck::Probe { probe, interval } => {
      let (key, value) = match probe {
        Probe::Tcp { host: None, port } => ("tcp", Value::from(*port)),
        Probe::Tcp {
          host: Some(host),
          port,
        } => {
          let host = if host.contains(':') {
            format!("[{host}]")
          } else {
            host.clone()
          };
          ("tcp", s(&format!("{host}:{port}")))
        }
        Probe::Http(url) => ("http", s(&url.url)),
        Probe::Cmd { argv } => ("cmd", argv.write()),
        // From the task's directory when it runs, so as it is.
        Probe::File { path } => ("file", s(&crate::spec::written_path(path))),
      };
      map.insert(s(key), value);
      if *interval != DEFAULT_INTERVAL {
        map.insert(s("interval"), s(&format_duration(*interval)));
      }
    }
  }
  if let Some(timeout) = ready.timeout {
    map.insert(s("timeout"), s(&format_duration(timeout)));
  }
  Value::Mapping(map)
}

// `stop`: how to stop, and how long to wait before the kill.

/// A task's `stop`: each part a layer leaves out comes from the one
/// below. How to stop is one part, however it is said (`signal` with
/// `group`, `keys`, or `cmd`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StopLayer {
  pub signal: Field<StopSignal>,
  pub timeout: Field<Duration>,
}

impl Part for StopLayer {
  fn reset_parts() -> Option<Self> {
    Some(Self {
      signal: Field::Clear,
      timeout: Field::Clear,
    })
  }

  fn is_empty(&self) -> bool {
    *self == Self::default()
  }

  fn read(node: &CfgNode<'_>, cx: &CfgCx) -> Result<Self> {
    if !node.is_mapping() {
      let signal = StopSignal::Signal {
        sig: sig_from_cfg(node)?,
        group: true,
      };
      return Ok(StopLayer {
        signal: Field::Set(signal),
        timeout: Field::Inherit,
      });
    }
    let obj = node.as_obj()?;
    refuse_removed(
      &obj,
      &[NO_SHELL, ("send-keys", "'send-keys' is now 'keys'")],
    )?;
    obj.known_keys(STOP_KEYS)?;
    let signal = match (obj.get("signal"), obj.get("keys"), obj.get("cmd")) {
      (None, None, None) => Field::Inherit,
      (Some(signal), None, None) if signal.is_null() => Field::Clear,
      (Some(signal), None, None) => Field::Set(StopSignal::Signal {
        sig: sig_from_cfg(&signal)?,
        group: obj.default("group", true, cx)?,
      }),
      (None, Some(keys), None) => {
        let keys = keys.as_arr()?;
        let keys = keys.iter().map(|key| {
          crate::term::key::Key::parse(key.as_str()?)
            .map_err(|err| key.error(err))
        });
        Field::Set(StopSignal::Keys(keys.collect::<Result<_>>()?))
      }
      (None, None, Some(cmd)) => {
        Field::Set(StopSignal::Cmd(argv_from_cfg(&cmd)?))
      }
      _ => {
        bail!(obj.error("stop takes at most one of 'signal', 'keys', or 'cmd'"))
      }
    };
    if obj.get("signal").is_none()
      && let Some(group) = obj.get("group")
    {
      bail!(group.error("'group' goes with 'signal'"));
    }
    Ok(StopLayer {
      signal,
      timeout: Field::read(obj.get("timeout"), cx)?,
    })
  }

  fn write(&self) -> Value {
    let mut map = Mapping::new();
    match &self.signal {
      Field::Inherit => (),
      Field::Clear => {
        map.insert("signal".into(), Value::Null);
      }
      Field::Set(signal) => match signal {
        StopSignal::Signal { sig, group } => {
          map.insert("signal".into(), Value::from(sig.name()));
          if !group {
            map.insert("group".into(), Value::Bool(false));
          }
        }
        StopSignal::Keys(keys) => {
          let keys = keys.iter().map(|key| Value::from(key.spec().to_string()));
          map.insert("keys".into(), Value::Sequence(keys.collect()));
        }
        StopSignal::Cmd(argv) => {
          map.insert("cmd".into(), argv.write());
        }
      },
    }
    if let Some(timeout) = self.timeout.write() {
      map.insert("timeout".into(), timeout);
    }
    Value::Mapping(map)
  }

  fn over(&self, below: &Self) -> Self {
    StopLayer {
      signal: self.signal.over(&below.signal),
      timeout: self.timeout.over(&below.timeout),
    }
  }
}

impl Part for StopSignal {
  fn read(_node: &CfgNode<'_>, _cx: &CfgCx) -> Result<Self> {
    unreachable!("read with its stop")
  }

  fn write(&self) -> Value {
    StopLayer {
      signal: Field::Set(self.clone()),
      timeout: Field::Inherit,
    }
    .write()
  }
}

// `log`.

layer! {
  /// A task's `log`: each part a layer leaves out comes from the one
  /// below.
  pub struct LogLayer {
    enabled: bool = "enabled",
    dir: PathBuf = "dir",
    file: PathBuf = "file",
    mode: LogMode = "mode",
  }
}

impl Part for LogLayer {
  fn reset_parts() -> Option<Self> {
    Some(Self::cleared())
  }

  fn is_empty(&self) -> bool {
    LogLayer::is_empty(self)
  }

  /// `false` turns it off; `true` or a directory turns it on. An object
  /// says what it says: a log given is on unless `enabled: false` says
  /// otherwise, here or below.
  fn read(node: &CfgNode<'_>, cx: &CfgCx) -> Result<Self> {
    let on = |on: bool| LogLayer {
      enabled: Field::Set(on),
      ..LogLayer::default()
    };
    match node.raw() {
      Value::Bool(on_or_off) => Ok(on(*on_or_off)),
      Value::String(_) => Ok(LogLayer {
        dir: Field::Set(cx.path(node)?),
        ..on(true)
      }),
      Value::Mapping(_) => {
        let obj = node.as_obj()?;
        obj.known_keys(&["enabled", "dir", "file", "mode", "append"])?;
        let mut log = LogLayer::read_fields(&obj, cx)?;
        match (obj.get("mode"), obj.get("append")) {
          (Some(_), Some(append)) => {
            bail!(append.error("Use either `mode` or `append`, not both"))
          }
          (None, Some(append)) => {
            log.mode = Field::Set(match append.as_bool()? {
              true => LogMode::Append,
              false => LogMode::Truncate,
            })
          }
          _ => (),
        }
        Ok(log)
      }
      _ => bail!(node.error("Expected bool, string, object, or null")),
    }
  }

  fn write(&self) -> Value {
    Value::Mapping(LogLayer::write(self))
  }

  fn over(&self, below: &Self) -> Self {
    LogLayer::over(self, below)
  }
}

impl LogLayer {
  /// What it says, as a log is set up from it.
  pub fn config(&self) -> TaskLogConfig {
    TaskLogConfig {
      enabled: self.enabled.value().copied(),
      dir: self.dir.value().cloned(),
      file: self.file.value().cloned(),
      mode: self.mode.value().copied(),
    }
  }

  pub fn of(log: &TaskLogConfig) -> LogLayer {
    LogLayer {
      enabled: Field::given(log.enabled),
      dir: Field::given(log.dir.clone()),
      file: Field::given(log.file.clone()),
      mode: Field::given(log.mode),
    }
  }
}

// A task.

layer! {
  /// A task's definition as one layer says it.
  pub struct TaskLayer {
    label: String = "label",
    kind: TaskKind = "type",
    cmd: Argv = "cmd",
    script: PathBuf = "script",
    deps: Deps = "deps",
    tags: Vec<String> = "tags",
    ready: ReadyConfig = "ready",
    cwd: PathBuf = "cwd",
    env: Map<String> = "env",
    add_path: Vec<PathBuf> = "add_path",
    pty: bool = "pty",
    user: String = "user",
    session: SessionToken = "session",
    autostart: bool = "autostart",
    autorestart: RestartMode = "autorestart",
    stop: StopLayer = "stop",
    log: LogLayer = "log",
    scrollback_len: usize = "scrollback_len",
    mouse_scroll_speed: usize = "mouse_scroll_speed",
  }
}

/// `defaults` says what a task runs with, but not what or which task.
const NOT_IN_DEFAULTS: &[(&str, &str)] = &[
  ("ready", "a ready check belongs to a task, not 'defaults'"),
  (
    "ready_log",
    "'ready_log' is now 'ready: {log: ...}', and a ready check belongs to a \
     task, not 'defaults'",
  ),
];

impl TaskLayer {
  /// Dependencies by path. A missing list and an empty list give the same edges.
  pub fn deps(&self) -> &[String] {
    self.deps.value().map_or(&[], |deps| &deps.0)
  }

  /// A task entry, as dekit.yaml writes one.
  pub fn read_entry(node: &CfgNode<'_>, cx: &CfgCx) -> Result<Self> {
    let obj = node.as_obj()?;
    let layer = Self::read_changes(&obj, cx)?;
    if layer.cmd.value().is_none() && layer.script.value().is_none() {
      bail!(obj.error("task must define 'cmd' or 'script'"));
    }
    Ok(layer)
  }

  /// What is changed of a task: as an entry, but for what it must have.
  fn read_changes(obj: &CfgObj<'_>, cx: &CfgCx) -> Result<Self> {
    refuse_removed(obj, REFUSED)?;
    refuse_removed(
      obj,
      &[("ready_log", "'ready_log' is now 'ready: {log: ...}'")],
    )?;
    obj.known_keys(TaskLayer::KEYS)?;
    let layer = Self::read_settings(obj, cx)?;
    if layer.script.value().is_some() && layer.cmd.value().is_some() {
      bail!(obj.error("task must define only one of 'cmd' or 'script'"));
    }
    layer.validate_settings().map_err(|(key, message)| {
      obj
        .get(key)
        .expect("the invalid field is set")
        .error(message)
    })?;
    Ok(layer)
  }

  /// Check the settings of a partial or merged layer. Keep the key so
  /// the caller can point to the field in the config or the form.
  pub fn validate_settings(&self) -> Result<(), (&'static str, &'static str)> {
    // A missing file fails when the task starts, as a missing program does.
    if self.script.value().is_some_and(|path| !is_script(path)) {
      return Err(("script", "script must be a .js or .mjs file"));
    }
    if self
      .tags
      .value()
      .is_some_and(|tags| tags.iter().any(|tag| tag == DYNAMIC_TAG))
    {
      return Err((
        "tags",
        "'dynamic' is the runner's tag: every task not from the config has it",
      ));
    }
    let kind = self.kind.value().copied().unwrap_or_default();
    if self.ready.value().is_some() && !kind.takes_ready() {
      return Err((
        "ready",
        "a job takes no 'ready': its dependents wait until it exits 0",
      ));
    }
    if let Some(restart) = self.autorestart.value()
      && !kind.takes_restart(*restart)
    {
      return Err(("autorestart", "a job can't use 'autorestart: always'"));
    }
    Ok(())
  }

  /// `defaults:`, which says only what tasks run with.
  pub fn read_defaults(node: &CfgNode<'_>, cx: &CfgCx) -> Result<Self> {
    let obj = node.as_obj()?;
    refuse_removed(&obj, REFUSED)?;
    refuse_removed(&obj, NOT_IN_DEFAULTS)?;
    obj.known_keys(TASK_SETTING_KEYS)?;
    Self::read_settings(&obj, cx)
  }

  fn read_settings(obj: &CfgObj<'_>, cx: &CfgCx) -> Result<Self> {
    let layer = Self::read_fields(obj, cx)?;
    if let Some(user) = obj.get("user")
      && layer.user.value().is_some_and(String::is_empty)
    {
      bail!(user.error("user is empty"));
    }
    Ok(layer)
  }

  /// An entry as the runner is given one: relative paths in it from
  /// `dir`.
  pub fn from_entry(
    entry: &TaskEntryYaml,
    dir: &std::path::Path,
  ) -> Result<Self> {
    let cx = CfgCx::new(dir.to_path_buf());
    let values = Value::Mapping(entry.values.clone());
    TaskLayer::read_entry(&CfgDoc::from_value(values).root(), &cx)
  }

  /// What was changed here, as the runner is given it or saved it:
  /// relative paths in it are from `dir`.
  pub fn from_changes(
    changes: &TaskEntryYaml,
    dir: &std::path::Path,
  ) -> Result<Self> {
    let cx = CfgCx::new(dir.to_path_buf());
    let doc = CfgDoc::from_value(Value::Mapping(changes.values.clone()));
    Self::read_changes(&doc.root().as_obj()?, &cx)
  }

  /// What `from_changes` reads back: each key set with its value, one
  /// taken away as null, and none that is not changed.
  pub fn changes(&self) -> TaskEntryYaml {
    TaskEntryYaml::from(self.write())
  }

  /// This layer over `below`. `cmd` and `script` are two ways to say what
  /// a task runs: one takes the place of the other. A job takes no `ready`.
  pub fn on(&self, below: &TaskLayer) -> TaskLayer {
    let mut flat = self.over(below);
    if self.cmd.value().is_some() {
      flat.script = self.script.clone();
    }
    if self.script.value().is_some() {
      flat.cmd = self.cmd.clone();
    }
    // A task made a job here leaves the ready check it had as a service.
    let job = self.kind.value().is_some_and(|kind| !kind.takes_ready());
    if job && self.ready.is_inherit() {
      flat.ready = Field::Inherit;
    }
    flat
  }

  /// Settings explicitly supplied by this layer, including resets.
  pub fn explicit_keys(&self) -> Vec<String> {
    self.edit_keys(None)
  }

  /// Effective settings that differ, in config order. An empty list
  /// has the same effect as an absent list, even if set explicitly.
  pub fn changed_keys(&self, other: &Self) -> Vec<String> {
    self.edit_keys(Some(other))
  }

  fn empty_list(&self, key: &str) -> bool {
    match key {
      "deps" => self.deps().is_empty(),
      "tags" => self.tags.value().is_none_or(Vec::is_empty),
      "add_path" => self.add_path.value().is_none_or(Vec::is_empty),
      _ => false,
    }
  }

  /// Expand compound settings into the units an edit can change.
  fn edit_keys(&self, other: Option<&Self>) -> Vec<String> {
    let mut keys = Vec::new();
    for key in self.field_keys(other) {
      match key {
        "stop" => {
          let stop = self.stop.parts().unwrap_or_default();
          let empty = StopLayer::default();
          let rhs = other.map(|o| o.stop.value().unwrap_or(&empty));
          if stop.signal.include_key(rhs.map(|r| &r.signal)) {
            keys.push("stop.signal".into());
          }
          if stop.timeout.include_key(rhs.map(|r| &r.timeout)) {
            keys.push("stop.timeout".into());
          }
        }
        "log" => {
          let log = self.log.parts().unwrap_or_default();
          let empty = LogLayer::default();
          let rhs = other.map(|o| o.log.value().unwrap_or(&empty));
          keys.extend(
            log
              .field_keys(rhs)
              .into_iter()
              .map(|key| format!("log.{key}")),
          );
        }
        "env" => {
          let left = self.env.value();
          let right = other.and_then(|o| o.env.value());
          let names: indexmap::IndexSet<_> = left
            .into_iter()
            .chain(right)
            .flat_map(|env| env.0.keys())
            .collect();
          for name in names {
            let a = left.and_then(|env| env.get(name));
            let b = right.and_then(|env| env.get(name));
            if other.is_none() || a != b {
              keys.push(format!("env.{name}"));
            }
          }
          // All of them taken away at once.
          if other.is_none() && left.is_none() {
            keys.push("env".to_string());
          }
        }
        _ => {
          if !self.empty_list(key)
            || !other.is_some_and(|rhs| rhs.empty_list(key))
          {
            keys.push(key.to_string());
          }
        }
      }
    }
    keys
  }

  /// Render only the setting shown in a reload preview.
  pub fn edit_value(&self, key: &str) -> Option<Value> {
    match key.split_once('.') {
      Some(("env", name)) => self.env.value()?.get(name)?.write(),
      Some(("log", name)) => self.log.value()?.field_value(name),
      Some(("stop", "timeout")) => {
        Some(self.stop.value()?.timeout.value()?.write())
      }
      Some(("stop", "signal")) => {
        let signal = self.stop.value()?.signal.value()?;
        match signal {
          StopSignal::Signal { sig, group: true } => {
            Some(Value::from(sig.name()))
          }
          _ => Some(signal.write()),
        }
      }
      _ if self.empty_list(key) => None,
      _ => self.field_value(key),
    }
  }

  /// Copy an edit from another layer, including the twin of a run setting.
  pub fn take(&mut self, key: &str, from: &TaskLayer) {
    match key.split_once('.') {
      Some(("stop", part)) => {
        let from = from.stop.parts().unwrap_or_default();
        self.stop.edit_parts(|stop| match part {
          "signal" => stop.signal = from.signal,
          "timeout" => stop.timeout = from.timeout,
          _ => (),
        });
      }
      Some(("log", part)) => {
        let from = from.log.parts().unwrap_or_default();
        self.log.edit_parts(|log| {
          log.take_key(part, &from);
        });
      }
      Some(("env", name)) => self.env.edit_parts(|env| {
        match from.env.value().and_then(|env| env.get(name)) {
          Some(field) => {
            env.0.insert(name.to_string(), field.clone());
          }
          None => {
            env.0.shift_remove(name);
          }
        }
      }),
      _ => {
        self.take_key(key, from);
        if let Some(twin) = twin(key) {
          self.take_key(twin, from);
        }
      }
    }
  }

  /// Says nothing of `key` any more: the layer below decides.
  pub fn reset(&mut self, key: &str) {
    self.take(key, &TaskLayer::default());
  }

  /// Says nothing of `key` any more if that makes no difference over
  /// `below`.
  pub fn settle(&mut self, key: &str, below: &TaskLayer) {
    let mut without = self.clone();
    without.reset(key);
    let before = self.on(below);
    let after = without.on(below);
    // Even an empty log object enables logging.
    if before.log.value().is_some() == after.log.value().is_some()
      && before.changed_keys(&after).is_empty()
    {
      *self = without;
    }
  }

  /// The layer with the tasks that were moved named so in its deps.
  pub fn rename_deps(&self, moved: &HashMap<String, String>) -> TaskLayer {
    let mut layer = self.clone();
    if let Field::Set(deps) = &mut layer.deps {
      *deps = deps.renamed(moved);
    }
    layer
  }

  /// Effective values with absolute paths and dependencies from the root.
  pub fn entry(&self) -> TaskEntryYaml {
    let mut map = self.write();
    // A flat entry describes the effective values. Keep explicit nulls
    // inside env (unset), but omit empty lists and cleared settings.
    for key in ["stop", "log"] {
      if let Some(Value::Mapping(parts)) = map.get_mut(key) {
        parts.retain(|_, part| !part.is_null());
      }
    }
    map.retain(|key, value| match (key.as_str(), value) {
      (Some("deps" | "tags" | "add_path"), Value::Sequence(list)) => {
        !list.is_empty()
      }
      (Some("env" | "stop"), Value::Mapping(parts)) => !parts.is_empty(),
      (_, value) => !value.is_null(),
    });
    TaskEntryYaml::from(map)
  }

  /// What `entry` gave, read back; `defaults` alone has one too.
  pub fn from_flat(flat: &TaskEntryYaml) -> Result<Self> {
    let doc = CfgDoc::from_value(Value::Mapping(flat.values.clone()));
    let obj = doc.root().as_obj()?;
    obj.known_keys(TaskLayer::KEYS)?;
    Self::read_fields(&obj, &CfgCx::new(PathBuf::from("/")))
  }
}

// What a task runs.

/// What a task runs: a program, or a script dekit runs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Run {
  Cmd(Vec<String>),
  Script(PathBuf),
}

/// A task's definition resolved: the layers merged, and what none of
/// them says as dekit has it.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskSpec {
  pub label: Option<String>,
  pub kind: TaskKind,
  pub run: Run,
  pub tags: Vec<String>,
  pub ready: Option<ReadyConfig>,
  pub cwd: Option<PathBuf>,
  /// `None` takes the variable away.
  pub env: IndexMap<String, Option<String>>,
  pub add_path: Vec<PathBuf>,
  pub pty: bool,
  pub user: Option<String>,
  pub session: Option<SessionToken>,
  pub autostart: bool,
  pub autorestart: RestartMode,
  pub stop: StopSignal,
  pub stop_timeout: Duration,
  pub log: Option<TaskLogConfig>,
  pub scrollback_len: usize,
  pub mouse_scroll_speed: usize,
}

impl TaskSpec {
  /// Its own tags, and `autostart` for one that autostarts.
  pub fn all_tags(&self) -> Vec<String> {
    let mut tags = self.tags.clone();
    if self.autostart {
      tags.push(crate::config::task::AUTOSTART_TAG.to_string());
    }
    tags
  }

  /// The merged layer `layer` resolved.
  pub fn resolve(layer: &TaskLayer) -> Result<TaskSpec> {
    let run = match (layer.cmd.value(), layer.script.value()) {
      (Some(cmd), None) => Run::Cmd(cmd.0.clone()),
      (None, Some(script)) => Run::Script(script.clone()),
      (None, None) => bail!("expected 'cmd' or 'script'"),
      (Some(_), Some(_)) => bail!("a task runs one of 'cmd' or 'script'"),
    };
    layer
      .validate_settings()
      .map_err(|(_, message)| anyhow::anyhow!(message))?;
    let kind = layer.kind.value().copied().unwrap_or_default();
    let ready = layer.ready.value().cloned();
    let autorestart = layer
      .autorestart
      .value()
      .copied()
      .unwrap_or(RestartMode::Never);
    let stop = layer.stop.value().cloned().unwrap_or_default();
    let env = layer.env.value().map(|env| {
      let vars = env.0.iter().filter_map(|(name, field)| {
        Some((name.clone(), field.get()?.cloned()))
      });
      vars.collect()
    });
    Ok(TaskSpec {
      label: layer.label.value().cloned(),
      kind,
      run,
      tags: layer.tags.value().cloned().unwrap_or_default(),
      ready,
      cwd: layer.cwd.value().cloned(),
      env: env.unwrap_or_default(),
      add_path: layer.add_path.value().cloned().unwrap_or_default(),
      pty: layer.pty.value().copied().unwrap_or(true),
      user: layer.user.value().cloned(),
      session: layer.session.value().copied(),
      autostart: layer.autostart.value().copied().unwrap_or(false),
      autorestart,
      stop: stop.signal.value().cloned().unwrap_or_default(),
      stop_timeout: stop.timeout.value().copied().unwrap_or(STOP_TIMEOUT),
      log: layer.log.value().map(LogLayer::config),
      scrollback_len: layer
        .scrollback_len
        .value()
        .copied()
        .unwrap_or(DEFAULT_SCROLLBACK_LEN),
      mouse_scroll_speed: layer
        .mouse_scroll_speed
        .value()
        .copied()
        .unwrap_or(DEFAULT_MOUSE_SCROLL_SPEED),
    })
  }
}

/// A task's definition: its base, what was changed here, and what comes
/// of the two.
#[derive(Clone, Debug, PartialEq)]
pub struct Def {
  base: Arc<TaskLayer>,
  here: TaskLayer,
  flat: TaskLayer,
  spec: Arc<TaskSpec>,
}

impl Def {
  pub fn new(base: Arc<TaskLayer>, here: TaskLayer) -> Result<Def> {
    let flat = here.on(&base);
    let spec = Arc::new(TaskSpec::resolve(&flat)?);
    Ok(Def {
      base,
      here,
      flat,
      spec,
    })
  }

  /// A task that has what `base` says, with nothing changed here.
  pub fn of(base: TaskLayer) -> Result<Def> {
    Def::new(Arc::new(base), TaskLayer::default())
  }

  /// What the task's entry gave over `defaults`, as the runner last took
  /// them in; for one added here, `defaults` alone.
  pub fn base(&self) -> &Arc<TaskLayer> {
    &self.base
  }

  /// What was changed here: what the user set, even to what the base
  /// says too.
  pub fn here(&self) -> &TaskLayer {
    &self.here
  }

  /// Every value it has, whoever says it.
  pub fn flat(&self) -> &TaskLayer {
    &self.flat
  }

  pub fn spec(&self) -> &Arc<TaskSpec> {
    &self.spec
  }

  /// The definition over another base, as a reload gives it: what is set
  /// here stays, but for what that base says too.
  pub fn rebase(&self, base: Arc<TaskLayer>) -> Result<Def> {
    let mut here = self.here.clone();
    for key in self.here.explicit_keys() {
      here.settle(&key, &base);
    }
    Def::new(base, here)
  }

  /// The definition with the tasks that were moved named so in its deps,
  /// whoever says them.
  pub fn rename_deps(&self, moved: &HashMap<String, String>) -> Result<Def> {
    let base = self.base.rename_deps(moved);
    Def::new(Arc::new(base), self.here.rename_deps(moved))
  }

  /// What was changed here with its label set to `label`, or to none.
  pub fn labeled(&self, label: Option<String>) -> TaskLayer {
    let mut here = self.here.clone();
    here.label = match label {
      Some(label) => Field::Set(label),
      None if self.base.label.value().is_some() => Field::Clear,
      None => Field::Inherit,
    };
    here
  }

  /// What was changed here as a copy has it. A log file named the same for
  /// every task stays the original's: the copy logs under its own name in
  /// the directory, or nowhere without one.
  pub fn for_copy(&self) -> TaskLayer {
    let mut here = self.here.clone();
    if let Some(log) = self.flat.log.value()
      && log.file.value().is_some_and(|file| !names_each_task(file))
    {
      let own = LogLayer {
        enabled: match log.dir.value() {
          Some(_) => Field::Inherit,
          None => Field::Set(false),
        },
        file: Field::Clear,
        ..LogLayer::default()
      };
      here.log = Field::Set(own).over(&here.log);
    }
    here
  }
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use super::*;
  use crate::config::stop_signal::Sig;

  fn layer(yaml: &str) -> TaskLayer {
    let value: Value = serde_yaml::from_str(yaml).unwrap();
    let mut doc = CfgDoc::from_value(value);
    let mut scope = crate::config::js::Scope::new(&crate::runner::RunnerSpec {
      kind: crate::runner::RunnerKind::Project,
      root: "/p".into(),
    });
    scope
      .resolve_keys(doc.value_mut(), Path::new("/p"), |_| true)
      .unwrap();
    let cx = CfgCx::new(PathBuf::from("/p"));
    TaskLayer::read_fields(&doc.root().as_obj().unwrap(), &cx).unwrap()
  }

  #[test]
  fn effective_comparisons_ignore_absent_values_but_keep_explicit_resets() {
    let empty = TaskLayer::default();
    let reset = layer(
      "{label: null, deps: [], tags: [], add_path: [], env: null, stop: null, log: null}",
    );
    assert_ne!(reset, empty);
    assert!(reset.changed_keys(&empty).is_empty());
    assert!(empty.changed_keys(&reset).is_empty());
    assert_eq!(
      reset.explicit_keys(),
      [
        "label",
        "deps",
        "tags",
        "env",
        "add_path",
        "stop.signal",
        "stop.timeout",
        "log.enabled",
        "log.dir",
        "log.file",
        "log.mode",
      ]
    );
    for key in reset.explicit_keys() {
      assert_eq!(reset.edit_value(&key), None, "{key}");
    }
    let unset = layer("{env: {A: null}}");
    assert_eq!(unset.changed_keys(&reset), ["env.A"]);
    assert_eq!(unset.edit_value("env.A"), Some(Value::Null));
  }

  #[test]
  fn previews_group_stop_methods_and_compare_nested_settings_separately() {
    let before = layer(
      "{stop: {signal: SIGINT, timeout: 1s}, log: {enabled: true, dir: /tmp}}",
    );
    let after = layer(
      "{stop: {signal: SIGINT, group: false, timeout: 1s}, log: {enabled: true, dir: null}}",
    );
    assert_eq!(before.changed_keys(&after), ["stop.signal", "log.dir"]);
    assert_eq!(before.edit_value("stop.signal"), Some("SIGINT".into()));
    assert_eq!(
      after.edit_value("stop.signal"),
      Some(serde_yaml::from_str("{signal: SIGINT, group: false}").unwrap())
    );
    assert_eq!(after.edit_value("stop.timeout"), Some("1s".into()));
    assert_eq!(after.edit_value("log.dir"), None);
    let keys = layer("{stop: {keys: ['<C-c>']}}");
    assert_eq!(keys.explicit_keys(), ["stop.signal"]);
    assert_eq!(
      keys.edit_value("stop.signal"),
      keys.entry().get("stop").cloned()
    );
  }

  #[test]
  fn expressions_and_literals_give_the_same_layers() {
    let task = layer(
      r#"{cmd: [node, !js 'ctx.dir'], env: {B: !js 'null'}, stop: {signal: SIGINT, group: !js 'true'}, log: {append: !js 'false'}}"#,
    );
    let literal = layer(
      "{cmd: [node, /p], env: {B: null}, stop: {signal: SIGINT}, log: {mode: truncate}}",
    );
    assert_eq!(task, literal);
  }

  #[test]
  fn a_js_layer_value_combines_with_the_one_below() {
    let defaults =
      layer("{env: {B: '1'}, stop: {signal: SIGINT, timeout: 30s}}");
    let entry =
      layer("{cmd: [x], env: !js '({A: \"1\"})', stop: !js '\"SIGHUP\"'}");
    let merged = entry.over(&defaults);
    let spec = TaskSpec::resolve(&merged).unwrap();
    assert_eq!(
      spec.env,
      IndexMap::from([
        ("B".to_string(), Some("1".to_string())),
        ("A".to_string(), Some("1".to_string())),
      ])
    );
    assert_eq!(spec.stop_timeout, Duration::from_secs(30));
    assert!(matches!(
      spec.stop,
      StopSignal::Signal { sig: Sig::Hup, .. }
    ));
  }

  #[test]
  fn layers_merge_part_by_part_and_clear() {
    let defaults = layer(
      "{env: {A: '1', B: '2'}, stop: {signal: SIGINT, timeout: 5s}, cwd: /d}",
    );
    let entry = layer(
      "{cmd: [x], env: {B: '3', A: null}, stop: {timeout: 9s}, cwd: null}",
    );
    let merged = entry.over(&defaults);
    let spec = TaskSpec::resolve(&merged).unwrap();
    assert_eq!(spec.cwd, None);
    assert_eq!(
      spec.env,
      IndexMap::from([
        ("A".to_string(), None),
        ("B".to_string(), Some("3".to_string()))
      ])
    );
    assert_eq!(
      spec.stop,
      StopSignal::Signal {
        sig: Sig::Int,
        group: true
      }
    );
    assert_eq!(spec.stop_timeout, Duration::from_secs(9));
  }

  #[test]
  fn a_whole_reset_survives_folding_a_partial_edit_into_it() {
    let defaults = layer(
      "{stop: {signal: SIGINT, timeout: 5s}, log: {dir: /logs, file: /fixed}}",
    );
    let entry = layer("{cmd: [x], stop: null, log: null}");
    let here = layer("{stop: {timeout: 9s}, log: {mode: truncate}}");
    let folded =
      layer(&serde_yaml::to_string(&here.on(&entry).changes()).unwrap());
    let live = here.on(&entry.on(&defaults));
    let written = folded.on(&defaults);
    assert_eq!(
      TaskSpec::resolve(&written).unwrap(),
      TaskSpec::resolve(&live).unwrap()
    );
    let expected =
      layer("{cmd: [x], stop: {timeout: 9s}, log: {mode: truncate}}");
    assert!(written.changed_keys(&expected).is_empty());
  }

  /// `env: null` takes away every variable `defaults` give, as `null` does
  /// for any other key; for one variable, it unsets that.
  #[test]
  fn a_null_env_has_none_of_the_defaults() {
    let read = |yaml: &str| {
      let doc = CfgDoc::from_value(serde_yaml::from_str(yaml).unwrap());
      let cx = CfgCx::new(PathBuf::from("/p"));
      TaskLayer::read_entry(&doc.root(), &cx).unwrap()
    };
    let defaults = layer("{env: {A: '1', B: '2'}}");
    let entry = read("{cmd: [x], env: null}");
    assert_eq!(entry.on(&defaults).entry(), read("{cmd: [x]}").entry());
    // Written as it was read, and still under what is set here.
    let written = serde_yaml::to_string(&entry.write()).unwrap();
    assert_eq!(layer(&written), entry);
    let here = layer("{env: {B: '3'}}").on(&entry.on(&defaults));
    assert_eq!(here.entry(), read("{cmd: [x], env: {B: '3'}}").entry());

    let one = read("{cmd: [x], env: {A: null}}").on(&defaults);
    let has = read("{cmd: [x], env: {A: null, B: '2'}}");
    assert_eq!(one.entry(), has.entry());
  }

  /// What a snapshot saves reads back as it was, down to a variable that
  /// is unset, and refuses a key this version doesn't know.
  #[test]
  fn a_flat_definition_reads_back_the_same() {
    for yaml in [
      "{cmd: [node, !js 'ctx.dir'], cwd: !js 'ctx.dir', env: {A: null, B: !js \"'b'\"}, log: {dir: logs, mode: truncate}, stop: SIGHUP, deps: [b, a]}",
      // `defaults` alone: no task, and no `cmd`.
      "{env: {A: '1'}, stop: {timeout: 5s}}",
    ] {
      let flat = layer(yaml);
      let json = serde_json::to_string(&flat.entry()).unwrap();
      let saved: TaskEntryYaml = serde_json::from_str(&json).unwrap();
      assert_eq!(TaskLayer::from_flat(&saved).unwrap(), flat, "{yaml}");
    }
    let later = TaskEntryYaml::from(Mapping::from_iter([(
      Value::from("future"),
      Value::from(true),
    )]));
    let err = TaskLayer::from_flat(&later).unwrap_err().to_string();
    assert!(err.contains("future"), "{err}");
  }

  /// An object combines with `defaults`: under `log: false` it stays off
  /// until something turns it on; on its own it logs.
  #[test]
  fn a_log_object_combines_with_defaults() {
    let logs = |defaults: &str, task: &str| {
      let merged = layer(task).over(&layer(defaults));
      let spec = TaskSpec::resolve(&merged).unwrap();
      spec.log.is_some_and(|log| log.enabled())
    };
    assert!(logs("{}", "{cmd: [x], log: {dir: /l}}"));
    assert!(!logs("{log: false}", "{cmd: [x], log: {dir: /l}}"));
    assert!(logs("{log: false}", "{cmd: [x], log: /l}"));
    assert!(logs(
      "{log: false}",
      "{cmd: [x], log: {enabled: true, dir: /l}}"
    ));
  }
}
