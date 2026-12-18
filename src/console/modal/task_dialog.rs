//! The dialog that adds, duplicates, and edits a task: every field of a
//! task entry in a scrollable form.
//!
//! What it edits is the layer of what is set here, over the task's base.
//! A field shows what the two give, dim where only the base says it. One
//! the user changes is set here, to nothing when emptied, whatever the
//! base says; `<C-r>` leaves it to the base again. No value is compared
//! with another to tell which it is.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use unicode_width::UnicodeWidthStr;

use crate::cfg::CfgCx;
use crate::command::Command;
use crate::config::duration::parse_duration;
use crate::config::stop_signal::{Sig, StopSignal};
use crate::console::{
  editor::Editor,
  keymap::Keymap,
  theme::Theme,
  ui_term,
  widgets::{
    border::draw_hints,
    form::{Completion, Field, FieldKind, Form, FormEvent},
  },
};
use crate::kernel::kernel_message::Place;
use crate::kernel::task::{RestartMode, TaskKind};
use crate::kernel::task_path::{
  TaskPath, is_at_or_under, overlaps, path_name, unique,
};
use crate::parse_shell::{split_argv, typed_argv};
use crate::project::relative_path;
use crate::spec::field::Field as LayerField;
use crate::spec::layer::{Argv, Deps};
use crate::spec::{
  Source, TaskEntryYaml, TaskLayer, format_duration, join_argv, written_path,
};
use crate::target::Target;
use crate::task::ready::{
  DEFAULT_INTERVAL, Probe, ReadyCheck, ReadyConfig, parse_http_url, parse_tcp,
};
use crate::term::{
  CursorStyle, Grid,
  grid::Rect,
  key::{Key, KeyCode, KeyMods},
  mouse::{MouseButton, MouseEvent, MouseEventKind},
  style::Style,
};

use super::modal::{IssueError, Modal, ModalResult};

pub enum TaskDialogMode {
  Add {
    after: Option<TaskPath>,
  },
  Duplicate {
    source: TaskPath,
  },
  Edit {
    path: String,
    running: bool,
    origin: Option<Source>,
  },
}

impl TaskDialogMode {
  /// The path of the task being edited, which is not taken by itself.
  fn own_path(&self) -> Option<&str> {
    match self {
      TaskDialogMode::Edit { path, .. } => Some(path),
      TaskDialogMode::Add { .. } | TaskDialogMode::Duplicate { .. } => None,
    }
  }
}

/// What the dialog needs to know about the runner.
pub struct DialogContext {
  /// Where relative directories are from.
  pub root: PathBuf,
  /// Every task's path, for deps and for paths already taken.
  pub paths: Vec<String>,
  /// Commands run through the system shell (mprocs.yaml).
  pub system_shell: bool,
}

#[derive(Default)]
enum Submission {
  #[default]
  Idle,
  Saving,
  /// If the update succeeds but the move fails, keep the accepted layer.
  UpdatingThenMoving(Box<TaskLayer>),
}

pub struct TaskDialog {
  mode: TaskDialogMode,
  form: Form,
  /// What the task has where nothing is set here.
  base: Arc<TaskLayer>,
  /// The last accepted overrides, including settings the form doesn't show.
  here: TaskLayer,
  cx: DialogContext,
  error: Option<String>,
  submission: Submission,
  buttons: [Rect; 2],
  /// Inside the border, as last drawn: where an editor goes.
  body: Rect,
  /// The editor the focused field is out in.
  editor: Option<Editor>,
}

/// The ready checks: config key, how the dialog says it, and what the
/// value is.
const READY: [(&str, &str, &str); 6] = [
  ("none", "it starts", ""),
  ("log", "output has", "text in the output"),
  ("tcp", "port opens", "port, or host:port"),
  ("http", "URL answers", "http://localhost:3000/health"),
  ("cmd", "command passes", "a command that exits with 0"),
  ("file", "file exists", "a path, from the task's directory"),
];
/// Signals offered to stop with; one the task has besides goes in too.
const SIGNALS: [&str; 5] =
  ["SIGTERM", "SIGINT", "SIGHUP", "SIGQUIT", "SIGKILL"];
const STOP_KEYS: &str = "keys";
const STOP_CMD: &str = "command";

// A named row keeps its original identity through edits and deletions.
// New rows have no original variable, even once the user types a name.
const ENV_VAR: &str = "env.var.";
const ENV_NEW: &str = "env.new.";
const ENV_PLACEHOLDER: &str = "NAME=value, or NAME to unset";

/// What is set or left to the base as one, by its first field's id. An
/// env row is one of its own.
const SETTINGS: [&str; 11] = [
  "cmd",
  "title",
  "cwd",
  "type",
  "restart",
  "autostart",
  "deps",
  "ready",
  "stop",
  "stop.timeout",
  "tags",
];

/// The setting a field is part of; none for what is not in the entry.
fn setting_of(id: &str) -> Option<&str> {
  match id {
    "script" => Some("cmd"),
    "stop.value" => Some("stop"),
    "ready.value" | "ready.interval" | "ready.timeout" => Some("ready"),
    _ if id.starts_with("env.") => Some(id),
    _ => SETTINGS.contains(&id).then_some(id),
  }
}

type FormResult<T> = Result<T, (Option<&'static str>, String)>;

/// The key a form setting edits in a task layer.
fn layer_key(setting: &str) -> &str {
  match setting {
    "title" => "label",
    "restart" => "autorestart",
    "stop" => "stop.signal",
    key => key,
  }
}

impl TaskDialog {
  /// A dialog on a task that has `here` over `base`.
  pub fn new(
    mode: TaskDialogMode,
    base: Arc<TaskLayer>,
    here: TaskLayer,
    cx: DialogContext,
    path: String,
  ) -> Self {
    let mut fields = vec![
      Field::text("cmd", "Command", "").placeholder("npm run dev"),
      Field::text("title", "Title", ""),
      Field::text("path", "Task path", &path).placeholder("group/name"),
    ];
    match &mode {
      TaskDialogMode::Edit { running: true, .. } => fields.push(
        Field::toggle("start", "Restart now", true)
          .hint("or the change applies at its next start"),
      ),
      TaskDialogMode::Edit { running: false, .. } => (),
      TaskDialogMode::Add { .. } | TaskDialogMode::Duplicate { .. } => {
        fields.push(Field::toggle("start", "Start now", true));
      }
    }

    let own = mode.own_path();
    let others: Vec<String> = cx
      .paths
      .iter()
      .filter(|p| Some(p.as_str()) != own)
      .cloned()
      .collect();
    let restart = RestartMode::ALL.map(RestartMode::name);
    let ready = READY.iter().map(|(_, said, _)| said.to_string()).collect();
    fields.extend([
      Field::divider(),
      Field::text("cwd", "Directory", "")
        .placeholder("the project root")
        .complete(Completion::Dirs(cx.root.clone())),
      Field::choice("type", "Type", &["service", "job"], 0),
      Field::choice("restart", "Restart", &restart, 0),
      Field::toggle("autostart", "Autostart", false).hint("started by `up`"),
      Field::text("deps", "Deps", "")
        .placeholder("tasks it needs")
        .complete(Completion::Words(others)),
      Field::select("ready", "Ready when", ready, 0),
      Field::text("ready.value", "", "").inline(),
      Field::text("ready.interval", "Check every", "").placeholder("1s"),
      Field::text("ready.timeout", "Ready within", "")
        .placeholder("no limit, or 30s"),
      Field::select("stop", "Stop with", stop_options(), 0),
      Field::text("stop.value", "", "").inline(),
      Field::text("stop.timeout", "Kill after", "").placeholder("10s"),
      Field::text("tags", "Tags", "").placeholder("words"),
    ]);

    let spec = here.on(&base);
    let mut dialog = TaskDialog {
      mode,
      form: Form::new(fields),
      base,
      here,
      cx,
      error: None,
      submission: Submission::Idle,
      buttons: [Rect::default(); 2],
      body: Rect::default(),
      editor: None,
    };
    let here = &dialog.here;
    let stop = here.stop.parts().unwrap_or_default();
    for (setting, inherited) in [
      ("cmd", here.cmd.is_inherit() && here.script.is_inherit()),
      ("title", here.label.is_inherit()),
      ("cwd", here.cwd.is_inherit()),
      ("type", here.kind.is_inherit()),
      ("restart", here.autorestart.is_inherit()),
      ("autostart", here.autostart.is_inherit()),
      ("deps", here.deps.is_inherit()),
      ("ready", here.ready.is_inherit()),
      ("stop", stop.signal.is_inherit()),
      ("stop.timeout", stop.timeout.is_inherit()),
      ("tags", here.tags.is_inherit()),
    ] {
      dialog.fill(setting, &spec);
      dialog.mark(setting, |field| field.inherited = inherited);
    }
    dialog.insert_env(&spec);
    dialog.update();
    dialog
  }

  fn height_for(&self, form_height: u16) -> u16 {
    let note = u16::from(self.note().is_some());
    // Border, note, blank, fields, blank, buttons, border.
    2 + note * 2 + form_height + 2
  }

  /// What a task added now has where its entry says nothing, known once
  /// the runner said.
  fn rebase(&mut self, base: Arc<TaskLayer>) {
    for setting in SETTINGS {
      let field = self.form.field(self.id_of(setting));
      if field.is_some_and(|field| field.inherited) {
        self.fill(setting, &base);
      }
    }
    // Insert defaults before the new rows, keeping their input and focus.
    self.base = base.clone();
    self.insert_env(&base);
    self.update();
  }

  /// The id of a setting's first field: a task that runs a script has it
  /// in place of the command.
  fn id_of<'a>(&self, setting: &'a str) -> &'a str {
    match setting {
      "cmd" if self.form.field("cmd").is_none() => "script",
      setting => setting,
    }
  }

  /// Does `edit` to each field of a setting.
  fn mark(&mut self, setting: &str, mut edit: impl FnMut(&mut Field)) {
    for field in &mut self.form.fields {
      if setting_of(&field.id) == Some(setting) {
        edit(field);
      }
    }
  }

  fn set_text(&mut self, id: &str, text: &str) {
    if let Some(field) = self.form.field_mut(id) {
      field.set_text(text);
    }
  }

  fn select(&mut self, id: &str, option: &str) {
    if let Some(field) = self.form.field_mut(id) {
      field.select_option(option);
    }
  }

  /// Shows what `spec` has of a setting.
  fn fill(&mut self, setting: &str, spec: &TaskLayer) {
    let stop = spec.stop.value();
    match setting {
      "cmd" => {
        let id = self.id_of("cmd");
        let Some(field) = self.form.field_mut(id) else {
          return;
        };
        let (id, label, value) = match spec.script.value() {
          Some(script) => ("script", "Script", written_path(script)),
          None => (
            "cmd",
            "Command",
            spec
              .cmd
              .value()
              .map(|argv| join_argv(&argv.0))
              .unwrap_or_default(),
          ),
        };
        field.id = id.to_string();
        field.label = label.to_string();
        field.set_text(&value);
      }
      "title" => {
        self.set_text("title", spec.label.value().map_or("", String::as_str))
      }
      "cwd" => {
        let cwd = spec
          .cwd
          .value()
          .map(|path| relative_path(path, &self.cx.root));
        self.set_text("cwd", &cwd.unwrap_or_default());
      }
      "type" => {
        let job = spec.kind.value() == Some(&TaskKind::Job);
        self.select("type", if job { "job" } else { "service" });
      }
      "restart" => {
        let restart = spec
          .autorestart
          .value()
          .copied()
          .unwrap_or(RestartMode::Never);
        self.select("restart", restart.name());
      }
      "autostart" => {
        if let Some(field) = self.form.field_mut("autostart") {
          field.set_on(spec.autostart.value() == Some(&true));
        }
      }
      "deps" => self.set_text(
        "deps",
        &spec
          .deps
          .value()
          .map(|deps| deps.0.join(" "))
          .unwrap_or_default(),
      ),
      "ready" => self.fill_ready(spec.ready.value()),
      "stop" => {
        let (how, value) = match stop.and_then(|stop| stop.signal.value()) {
          Some(StopSignal::Signal { sig, .. }) => (sig.name(), String::new()),
          Some(StopSignal::Keys(keys)) => (
            STOP_KEYS,
            keys
              .iter()
              .map(|key| key.spec().to_string())
              .collect::<Vec<_>>()
              .join(" "),
          ),
          Some(StopSignal::Cmd(argv)) => (STOP_CMD, join_argv(argv)),
          None => (SIGNALS[0], String::new()),
        };
        self.select("stop", how);
        self.set_text("stop.value", &value);
      }
      "stop.timeout" => {
        let timeout = stop.and_then(|stop| stop.timeout.value().copied());
        self.set_text(
          "stop.timeout",
          &timeout.map(format_duration).unwrap_or_default(),
        );
      }
      "tags" => self.set_text(
        "tags",
        &spec
          .tags
          .value()
          .map(|tags| tags.join(" "))
          .unwrap_or_default(),
      ),
      _ => (),
    }
  }

  fn fill_ready(&mut self, ready: Option<&ReadyConfig>) {
    let mut every = String::new();
    let (key, value) = match ready.map(|ready| &ready.check) {
      Some(ReadyCheck::Log(text)) => ("log", text.clone()),
      Some(ReadyCheck::Probe { probe, interval }) => {
        if *interval != DEFAULT_INTERVAL {
          every = format_duration(*interval);
        }
        match probe {
          Probe::Tcp { host, port } => (
            "tcp",
            match host {
              Some(host) if host.contains(':') => format!("[{host}]:{port}"),
              Some(host) => format!("{host}:{port}"),
              None => port.to_string(),
            },
          ),
          Probe::Http(url) => ("http", url.url.clone()),
          Probe::Cmd { argv } => ("cmd", join_argv(argv)),
          Probe::File { path } => ("file", written_path(path)),
        }
      }
      Some(ReadyCheck::SdNotify) | None => ("none", String::new()),
    };
    let check = READY.iter().find(|(name, ..)| *name == key).unwrap();
    self.select("ready", check.1);
    self.set_text("ready.value", &value);
    self.set_text("ready.interval", &every);
    let timeout = ready.and_then(|ready| ready.timeout).map(format_duration);
    self.set_text("ready.timeout", &timeout.unwrap_or_default());
  }

  fn replace_env(&mut self, spec: &TaskLayer) {
    self
      .form
      .remove_fields(|field| field.id.starts_with("env."));
    self.insert_env(spec);
  }

  /// Named rows precede new ones.
  fn insert_env(&mut self, spec: &TaskLayer) {
    let base = self.base.env.value();
    let here = self.here.env.value();
    let env = spec.env.value();
    let mut after = "deps";
    let mut add = |name: &str, text: &str| {
      let label = if after == "deps" { "Env" } else { "" };
      let mut field = Field::text(&format!("{ENV_VAR}{name}"), label, text)
        .placeholder(ENV_PLACEHOLDER);
      field.inherited = here.and_then(|env| env.get(name)).is_none();
      if base.is_some_and(|env| env.get(name).is_some()) {
        field.set_placeholder(&format!("{name} is unset"));
      }
      field.masked = true;
      self.form.insert_after(after, field);
      after = "env.var";
    };
    for (name, value) in env.into_iter().flat_map(|env| &env.0) {
      add(name, &env_row(name, value));
    }
    // A reset also needs rows for local names absent from the base.
    for name in here.into_iter().flat_map(|here| here.0.keys()) {
      if env.is_none_or(|env| env.get(name).is_none()) {
        add(name, "");
      }
    }
    if after != "deps"
      && let Some(row) = self.form.field_mut("env.new.0")
    {
      row.label.clear();
    }
  }

  fn add_env_row(&mut self) {
    let first = self.env_rows().next().is_none();
    let n = self
      .env_rows()
      .filter(|row| row.id.starts_with(ENV_NEW))
      .count();
    let label = if first { "Env" } else { "" };
    let field = Field::text(&format!("{ENV_NEW}{n}"), label, "")
      .placeholder(ENV_PLACEHOLDER);
    self
      .form
      .insert_after(if first { "deps" } else { "env" }, field);
  }

  /// Leaves the setting the focus is on to the base again: an env row its
  /// variable, the empty row all of them.
  fn reset(&mut self) {
    let Some(field) = self.form.focused() else {
      return;
    };
    let (id, value) = (field.id.clone(), field.value().trim().to_string());
    let Some(setting) = setting_of(&id).map(String::from) else {
      return;
    };
    let base = self.base.clone();
    if !id.starts_with("env.") {
      self.fill(&setting, &base);
    } else {
      let typed = env_name(&value);
      match id
        .strip_prefix(ENV_VAR)
        .or((!typed.is_empty()).then_some(typed))
      {
        Some(name) => {
          let row = base.env.value().and_then(|env| env.get(name));
          let row = row.map(|value| env_row(name, value));
          self.set_text(&id, &row.unwrap_or_default());
        }
        None => {
          self.replace_env(&base);
          for field in &mut self.form.fields {
            if field.id.starts_with("env.") {
              (field.touched, field.inherited) = (true, true);
            }
          }
        }
      }
    }
    // Reset is a change too, but what it shows is the base's.
    self.mark(&setting, |field| {
      field.touch();
      field.inherited = true;
    });
    self.form.close_lists();
    self.form.reveal_focus();
    self.update();
  }

  fn title(&self) -> &'static str {
    match self.mode {
      TaskDialogMode::Add { .. } => " New task ",
      TaskDialogMode::Duplicate { .. } => " Duplicate task ",
      TaskDialogMode::Edit { .. } => " Edit task ",
    }
  }

  fn action(&self) -> &'static str {
    match self.mode {
      TaskDialogMode::Add { .. } | TaskDialogMode::Duplicate { .. } => "Add",
      TaskDialogMode::Edit { .. } => "Save",
    }
  }

  fn note(&self) -> Option<String> {
    match &self.mode {
      TaskDialogMode::Edit {
        origin: Some(origin),
        ..
      } => Some(format!(
        "From {}; changes stay here until you save them.",
        origin.file
      )),
      TaskDialogMode::Edit { origin: None, .. } => {
        Some("Added here; not in the config.".to_string())
      }
      TaskDialogMode::Add { .. } => {
        Some("What is dim is from the project's `defaults`.".to_string())
      }
      TaskDialogMode::Duplicate { .. } => None,
    }
  }

  fn value(&self, id: &str) -> String {
    self
      .form
      .field(id)
      .map(|f| f.value().trim().to_string())
      .unwrap_or_default()
  }

  /// A field's words, between blanks or commas.
  fn words(&self, id: &str) -> Vec<String> {
    self
      .value(id)
      .split(|c: char| c.is_whitespace() || c == ',')
      .filter(|word| !word.is_empty())
      .map(String::from)
      .collect()
  }

  fn env_rows(&self) -> impl Iterator<Item = &Field> {
    self.form.fields.iter().filter(|f| f.id.starts_with("env."))
  }

  /// The path the task gets while the path typed is a group, as `web/`,
  /// or nothing: its title, or its program, made a name in that group
  /// and unique.
  fn suggested_path(&self) -> String {
    let group = self.value("path");
    if !group.is_empty() && !group.ends_with('/') {
      return String::new();
    }
    let name = self.value("title");
    let base = if name.is_empty() {
      let cmd = self.value("cmd");
      cmd
        .split_whitespace()
        .next()
        .map(|prog| prog.rsplit('/').next().unwrap_or(prog).to_string())
        .unwrap_or_default()
    } else {
      name
    };
    if base.is_empty() {
      return String::new();
    }
    let path = format!("{group}{}", path_name(&base));
    unique(&path, |candidate| self.taken(candidate))
  }

  /// Fits the form to what is chosen: the path a new task would get,
  /// the fields each ready check and way to stop take, what a job takes,
  /// and an env row to type into.
  fn update(&mut self) {
    // A setting is set as a whole.
    for setting in SETTINGS {
      let mut given = false;
      self.mark(setting, |field| given |= field.touched && !field.inherited);
      if given {
        self.mark(setting, |field| {
          (field.touched, field.inherited) = (true, false);
        });
      }
    }
    let suggested = self.suggested_path();
    if let Some(field) = self.form.field_mut("path") {
      field.set_suggestion((!suggested.is_empty()).then(|| suggested.clone()));
    }
    // Without a title, the task list shows the last part of the path.
    let path = match self.value("path") {
      path if path.is_empty() || path.ends_with('/') => suggested,
      path => path,
    };
    let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let shown = if name.is_empty() {
      "the task's name"
    } else {
      name
    };
    if let Some(field) = self.form.field_mut("title") {
      field.set_placeholder(shown);
    }

    let kind = self.kind();
    let restart: Vec<&str> = RestartMode::ALL
      .into_iter()
      .filter(|restart| kind.takes_restart(*restart))
      .map(RestartMode::name)
      .collect();
    if let Some(field) = self.form.field_mut("restart") {
      let was = field.value().to_string();
      field.set_options(&restart, 1);
      // Not what the base says any more.
      if field.value() != was {
        field.touch();
      }
    }
    let check = self.ready_check();
    let (key, _, placeholder) = READY[check];
    let polls = !matches!(key, "none" | "log");
    let no_ready = !kind.takes_ready();
    for (id, hidden) in [
      ("ready", no_ready),
      ("ready.value", no_ready || key == "none"),
      ("ready.interval", no_ready || !polls),
      ("ready.timeout", no_ready || key == "none"),
    ] {
      if let Some(field) = self.form.field_mut(id) {
        field.hidden = hidden;
      }
    }
    if let Some(field) = self.form.field_mut("ready.value") {
      field.set_placeholder(placeholder);
    }
    let stop_with = self.value("stop");
    let placeholder = match stop_with.as_str() {
      STOP_KEYS => Some("<C-c>, as keys are written in the keymap"),
      STOP_CMD => Some("docker compose stop"),
      _ => None,
    };
    if let Some(field) = self.form.field_mut("stop.value") {
      field.hidden = placeholder.is_none();
      field.set_placeholder(placeholder.unwrap_or_default());
    }

    // A blank named row still represents an excluded variable.
    if self
      .env_rows()
      .last()
      .is_none_or(|row| !row.id.starts_with(ENV_NEW) || !row.value().is_empty())
    {
      self.add_env_row();
    }
  }

  fn ready_check(&self) -> usize {
    self.form.field("ready").map_or(0, Field::selected)
  }

  fn kind(&self) -> TaskKind {
    match self.value("type").as_str() {
      "job" => TaskKind::Job,
      _ => TaskKind::Service,
    }
  }

  /// Whether a path, or one above or under it, has a task already. The
  /// task edited can't move under where it is either, but it can up to a
  /// group it alone is in.
  fn taken(&self, path: &str) -> bool {
    let own = self.mode.own_path();
    self.cx.paths.iter().any(|other| match own {
      Some(own) if other == own => path != own && is_at_or_under(path, own),
      _ => overlaps(other, path),
    })
  }

  /// The path the form gives the task, or why it can't have it.
  fn path(&self) -> Result<String, String> {
    let mut path = self.value("path");
    if path.is_empty() || path.ends_with('/') {
      path = self.suggested_path();
    }
    let path = path.trim_matches('/').to_string();
    if path.is_empty() {
      return Err("a task needs a path".to_string());
    }
    TaskPath::new(&path).map_err(|err| err.to_string())?;
    if path.starts_with('@') {
      return Err("a task here can't be in another space".into());
    }
    if self.taken(&path) {
      return Err("taken, or a task is above or under it".into());
    }
    Ok(path)
  }

  /// The path the form gives the task and what it sets here, or the field
  /// that is wrong and why.
  fn build(&self) -> FormResult<(String, TaskLayer)> {
    use LayerField::{Clear, Inherit, Set};

    let mut here = self.here.clone();
    let cx = CfgCx::new(self.cx.root.clone());
    let run = self.id_of("cmd");
    let kind = self.kind();
    if self.value(run).is_empty() {
      let message = if run == "script" {
        "a task needs a script"
      } else {
        "a task needs a command"
      };
      return Err((Some(run), message.into()));
    }
    for setting in SETTINGS {
      let id = self.id_of(setting);
      let Some(field) = self.form.field(id).filter(|field| field.touched)
      else {
        continue;
      };
      if field.inherited {
        here.reset(layer_key(setting));
        continue;
      }
      let value = field.value().trim();
      let error = |err: anyhow::Error| (Some(id), err.to_string());
      match setting {
        "cmd" => {
          here.reset("cmd");
          if run == "script" {
            here.script = Set(cx.parse_path(value).map_err(error)?);
          } else {
            here.cmd = Set(Argv(
              typed_argv(value, self.cx.system_shell).map_err(error)?,
            ));
          }
        }
        "title" => {
          here.label =
            LayerField::of((!value.is_empty()).then(|| value.to_string()))
        }
        "cwd" => {
          here.cwd = if value.is_empty() {
            Clear
          } else {
            Set(cx.parse_path(value).map_err(error)?)
          }
        }
        "type" => here.kind = Set(kind),
        "restart" => {
          here.autorestart =
            Set(RestartMode::from_name(value).expect("a restart option"))
        }
        "autostart" => here.autostart = Set(field.on()),
        "deps" => here.deps = Set(Deps::new(self.words(setting))),
        "tags" => here.tags = Set(self.words(setting)),
        "ready" => here.ready = self.ready()?,
        "stop" => {
          let signal = self.stop()?;
          here.stop.edit_parts(|stop| stop.signal = Set(signal));
        }
        "stop.timeout" => {
          let timeout = LayerField::of(self.duration(setting)?);
          here.stop.edit_parts(|stop| stop.timeout = timeout);
        }
        _ => unreachable!("every setting has a field"),
      }
    }
    // Not in the form for a job. One the base has goes with the type.
    if !kind.takes_ready() && here.ready.value().is_some() {
      here.ready = Inherit;
    }
    let path = self.path().map_err(|err| (Some("path"), err))?;
    self.env(&mut here)?;
    here
      .on(&self.base)
      .validate_settings()
      .map_err(|(key, message)| {
        let id = if key == "autorestart" { "restart" } else { key };
        (Some(id), message.into())
      })?;
    Ok((path, here))
  }

  fn duration(&self, id: &'static str) -> FormResult<Option<Duration>> {
    let value = self.value(id);
    if value.is_empty() {
      return Ok(None);
    }
    parse_duration(&value)
      .map(Some)
      .map_err(|err| (Some(id), err.to_string()))
  }

  fn ready(&self) -> FormResult<LayerField<ReadyConfig>> {
    let (check, said, _) = READY[self.ready_check()];
    if check == "none" {
      return Ok(LayerField::Clear);
    }
    let value = self.value("ready.value");
    let error = |err| (Some("ready.value"), err);
    if value.is_empty() {
      return Err(error(format!("ready when {said}?")));
    }
    let check = if check == "log" {
      ReadyCheck::Log(value)
    } else {
      let probe = match check {
        "tcp" => {
          let (host, port) = parse_tcp(&value).map_err(error)?;
          Probe::Tcp { host, port }
        }
        "http" => Probe::Http(parse_http_url(&value).map_err(error)?),
        "cmd" => Probe::Cmd {
          argv: split_argv(&value).map_err(|err| error(err.to_string()))?,
        },
        "file" => Probe::File { path: value.into() },
        _ => unreachable!("a ready option"),
      };
      ReadyCheck::Probe {
        probe,
        interval: self.duration("ready.interval")?.unwrap_or(DEFAULT_INTERVAL),
      }
    };
    Ok(LayerField::Set(ReadyConfig {
      check,
      timeout: self.duration("ready.timeout")?,
    }))
  }

  fn stop(&self) -> FormResult<StopSignal> {
    let value = self.value("stop.value");
    let error = |err: anyhow::Error| (Some("stop.value"), err.to_string());
    match self.value("stop").as_str() {
      STOP_KEYS => {
        if value.is_empty() {
          return Err((Some("stop.value"), "which keys to type?".into()));
        }
        let keys = value
          .split_whitespace()
          .map(Key::parse)
          .collect::<anyhow::Result<_>>()
          .map_err(error)?;
        Ok(StopSignal::Keys(keys))
      }
      STOP_CMD if value.is_empty() => {
        Err((Some("stop.value"), "what to run?".into()))
      }
      STOP_CMD => Ok(StopSignal::Cmd(split_argv(&value).map_err(error)?)),
      signal => {
        // Who gets the signal is not in the form: keep it as it was.
        let was = self.here.stop.over(&self.base.stop);
        let group = !matches!(
          was.value().and_then(|stop| stop.signal.value()),
          Some(StopSignal::Signal { group: false, .. })
        );
        let sig = Sig::from_name(signal).expect("a signal option");
        Ok(StopSignal::Signal { sig, group })
      }
    }
  }

  /// Sets the variables the form gives, and unsets those of the base that
  /// no row has any more.
  fn env(&self, here: &mut TaskLayer) -> FormResult<()> {
    if !self.env_rows().any(|row| row.touched) {
      return Ok(());
    }
    let mut env = here.env.parts().unwrap_or_default();
    let based = self.base.env.value();
    let touched = || self.env_rows().filter(|row| row.touched);
    for row in touched() {
      let Some(name) = row.id.strip_prefix(ENV_VAR) else {
        continue;
      };
      env.0.shift_remove(name);
      let gone = !self
        .env_rows()
        .any(|row| env_name(row.value().trim()) == name);
      if !row.inherited
        && gone
        && based.is_some_and(|env| env.get(name).is_some())
      {
        env.0.insert(name.to_string(), LayerField::Clear);
      }
    }
    for row in touched().filter(|row| !row.inherited) {
      let text = row.value().trim();
      if text.is_empty() {
        continue;
      }
      let name = env_name(text);
      if name.is_empty() || name.contains(char::is_whitespace) {
        return Err((None, format!("env: '{text}' is not NAME=value")));
      }
      let value = LayerField::of(
        text.split_once('=').map(|(_, value)| value.to_string()),
      );
      env.0.insert(name.to_string(), value);
    }
    here.env = LayerField::from_parts(env);
    Ok(())
  }

  fn busy(&self) -> bool {
    !matches!(self.submission, Submission::Idle)
  }

  fn submit(&mut self) -> ModalResult {
    for field in &mut self.form.fields {
      field.error = None;
    }
    self.error = None;
    let (path, here) = match self.build() {
      Ok(built) => built,
      Err((Some(id), err)) => {
        if let Some(field) = self.form.field_mut(id) {
          field.error = Some(err);
        }
        self.form.focus(id);
        return ModalResult::Keep;
      }
      Err((None, err)) => {
        self.error = Some(err);
        return ModalResult::Keep;
      }
    };
    let start = self.form.field("start").is_some_and(Field::on);
    let mut submission = Submission::Saving;
    let commands = match &self.mode {
      // Made from the same entry as the task, `!js` values and all, with
      // what the dialog sets.
      TaskDialogMode::Duplicate { source } => vec![Command::Duplicate {
        target: Target::glob(source.as_str()),
        name: None,
        path: Some(Target::glob(&path)),
        changes: Some(here.changes()),
        start,
      }],
      TaskDialogMode::Add { after } => vec![Command::Add {
        target: Target::glob(&path),
        spec: here.changes(),
        place: after.clone().map_or(Place::Keep, Place::After),
        start,
      }],
      TaskDialogMode::Edit {
        path: old, running, ..
      } => {
        let mut commands = Vec::new();
        let moving = path != *old;
        if here != self.here {
          commands.push(Command::Update {
            target: Target::glob(old),
            changes: here.changes(),
            was: Some(self.here.changes()),
            restart: *running && start,
          });
          if moving {
            submission = Submission::UpdatingThenMoving(Box::new(here));
          }
        }
        if moving {
          commands.push(Command::Move {
            target: Target::glob(old),
            to: Some(Target::glob(&path)),
            place: Place::Keep,
          });
        }
        if commands.is_empty() {
          return ModalResult::Close;
        }
        commands
      }
    };
    self.submission = submission;
    ModalResult::Issue(commands)
  }
}

/// A variable as a row has it: `NAME=value`, or `NAME` to unset it.
fn env_row(name: &str, value: &LayerField<String>) -> String {
  match value.value() {
    None => name.to_string(),
    Some(value) => format!("{name}={value}"),
  }
}

/// The variable a row is of.
fn env_name(row: &str) -> &str {
  row.split_once('=').map_or(row, |(name, _)| name).trim()
}

/// The editor's screen over `area`, with its cursor.
fn render_editor(editor: &Editor, area: Rect, grid: &mut Grid, theme: &Theme) {
  editor.resize(area.size());
  let frame = editor.frame();
  ui_term::render_frame(&frame, area, grid, &theme.palette);
  grid.cursor_pos = None;
  ui_term::place_cursor(&frame, area, grid);
}

fn stop_options() -> Vec<String> {
  let options = SIGNALS.into_iter().chain([STOP_KEYS, STOP_CMD]);
  options.map(String::from).collect()
}

impl Modal for TaskDialog {
  fn handle_key(&mut self, key: &Key) -> ModalResult {
    if self.busy() {
      return ModalResult::Keep;
    }
    if let Some(editor) = &self.editor {
      editor.key(key.clone());
      return ModalResult::Keep;
    }
    if (key.code, key.mods) == (KeyCode::Char('r'), KeyMods::CONTROL) {
      self.reset();
      return ModalResult::Keep;
    }
    let event = self.form.handle_key(key);
    self.update();
    match event {
      FormEvent::Submit => self.submit(),
      FormEvent::Cancel => ModalResult::Close,
      FormEvent::Keep => ModalResult::Keep,
      FormEvent::Edit => match self.form.focused() {
        Some(field) => ModalResult::Edit {
          text: field.value().to_string(),
          // The command is shell, for the editor to color.
          suffix: if field.id == "cmd" { ".sh" } else { ".txt" },
          size: self.body.size(),
        },
        None => ModalResult::Keep,
      },
    }
  }

  fn editor(&mut self, editor: Editor) {
    self.editor = Some(editor);
  }

  fn edited(&mut self, edited: Result<String, String>) {
    self.editor = None;
    match edited {
      Ok(text) => {
        self.form.edited(&text);
        self.error = None;
        self.update();
      }
      Err(err) => self.error = Some(err),
    }
  }

  fn handle_mouse(&mut self, mouse: &MouseEvent) -> ModalResult {
    if self.busy() {
      return ModalResult::Keep;
    }
    if let Some(editor) = &self.editor {
      let (x, y) = (mouse.x as u16, mouse.y as u16);
      if self.body.contains(x, y) {
        editor.mouse(mouse.clone().translate(self.body));
      }
      return ModalResult::Keep;
    }
    if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
      let (x, y) = (mouse.x as u16, mouse.y as u16);
      if self.buttons[0].contains(x, y) {
        return ModalResult::Close;
      }
      if self.buttons[1].contains(x, y) {
        return self.submit();
      }
    }
    self.form.handle_mouse(mouse);
    self.update();
    ModalResult::Keep
  }

  fn handle_paste(&mut self, text: &str) -> ModalResult {
    if let Some(editor) = &self.editor {
      editor.paste(text);
      return ModalResult::Keep;
    }
    if !self.busy() {
      self.form.paste(text);
      self.update();
    }
    ModalResult::Keep
  }

  /// Closes on a click outside, unless that would drop what was typed or
  /// what is being saved.
  fn click_outside(&mut self) -> ModalResult {
    let edited = self.form.fields.iter().any(|field| field.touched);
    if self.busy() || edited || self.editor.is_some() {
      ModalResult::Keep
    } else {
      ModalResult::Close
    }
  }

  fn issued(&mut self, result: Result<(), IssueError>) -> ModalResult {
    let submission = std::mem::take(&mut self.submission);
    match result {
      Ok(()) => ModalResult::Close,
      Err(IssueError { done, message }) => {
        // The edit went in: saving again only moves it.
        if let Submission::UpdatingThenMoving(here) = submission
          && done > 0
        {
          self.here = *here;
          self.replace_env(&self.here.on(&self.base));
          for field in &mut self.form.fields {
            if setting_of(&field.id).is_some() {
              field.touched = false;
            }
          }
          self.form.focus("path");
          self.update();
        }
        self.error = Some(message);
        ModalResult::Keep
      }
    }
  }

  fn defaults(&mut self, defaults: &TaskEntryYaml) {
    if let TaskDialogMode::Add { .. } = self.mode {
      match TaskLayer::from_flat(defaults) {
        Ok(base) => self.rebase(Arc::new(base)),
        Err(err) => log::warn!("Can't read the runner's defaults: {err:#}"),
      }
    }
  }

  fn size(&self, frame: Rect) -> (u16, u16) {
    let max_height = frame.height.saturating_sub(2).max(10).min(frame.height);
    let height = self.height_for(self.form.height()).min(max_height);
    (84.min(frame.width), height)
  }

  fn render(&mut self, grid: &mut Grid, _keymap: &Keymap, theme: &Theme) {
    let area = self.area(grid.area());
    let style = theme.block.modal();
    let mut block = style.draw(grid, area);
    self.body = block.inner();
    if let Some(editor) = &self.editor {
      let label = self.form.focused_label().trim();
      let title = format!(" {} -> {label} ", self.title().trim());
      block.title(&title, style.title);
      return render_editor(editor, self.body, grid, theme);
    }
    block.title(self.title(), style.title);
    let mut inner = block.inner().inner((0, 1));
    if let Some(note) = self.note() {
      grid.draw_text(inner.take_top(1), &note, style.dim);
      inner.take_top(1);
    }
    let buttons_row = inner.take_bottom(1);
    inner.take_bottom(1);
    grid.cursor_pos = self.form.render(grid, inner, &style, theme);
    grid.cursor_style = CursorStyle::BlinkingBar;

    let mut row = buttons_row;
    let action = if self.busy() {
      format!("[ {}… ]", self.action())
    } else {
      format!("[ {} ]", self.action())
    };
    let cancel = "[ Cancel ]";
    let primary = Style {
      bg: theme.block.border_focused.into(),
      fg: theme.block.modal_bg.into(),
      ..style.text
    }
    .set_bold(true);
    self.buttons[1] = row.take_right(action.width() as u16);
    grid.draw_text(self.buttons[1], &action, primary);
    row.take_right(2);
    self.buttons[0] = row.take_right(cancel.width() as u16);
    grid.draw_text(self.buttons[0], cancel, style.text);
    row.take_right(2);
    if let Some(error) = &self.error {
      grid.draw_text(row, error, style.error);
    }

    let submit = self.action().to_lowercase();
    let mut hints = vec![("<Tab>", "next")];
    match self.form.focused() {
      Some(f) if f.mask().is_some() => {
        hints.push(("<Space>", "show the value"))
      }
      Some(Field {
        kind: FieldKind::Text { .. },
        ..
      }) => hints.push(("<M-e>", "editor")),
      _ => (),
    }
    match self.form.focused().map(|f| &f.kind) {
      Some(FieldKind::Text { complete, .. })
        if !matches!(complete, Completion::None) =>
      {
        hints.push(("<C-n>", "complete"));
      }
      Some(FieldKind::Choice { dropdown: true, .. }) => {
        hints.push(("<Space>", "choose"));
      }
      _ => (),
    }
    let resets = self
      .form
      .focused()
      .is_some_and(|field| setting_of(&field.id).is_some() && !field.inherited);
    if resets {
      hints.push(("<C-r>", "reset"));
    }
    hints.extend([("<CR>", submit.as_str()), ("<Esc>", "cancel")]);
    draw_hints(grid, area, &hints, &style);
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_yaml::Value;
  use std::path::Path;

  fn cx() -> DialogContext {
    DialogContext {
      root: PathBuf::from("/proj"),
      paths: vec!["db".into(), "web/api".into()],
      system_shell: false,
    }
  }

  fn key(code: KeyCode) -> Key {
    Key::new(code, KeyMods::NONE)
  }

  fn typed(dialog: &mut TaskDialog, text: &str) {
    for c in text.chars() {
      dialog.handle_key(&key(KeyCode::Char(c)));
    }
  }

  /// Focuses the row of a variable and shows its value.
  fn reveal(dialog: &mut TaskDialog, id: &str) {
    dialog.form.focus(id);
    dialog.handle_key(&key(KeyCode::Char(' ')));
  }

  fn issued(result: ModalResult) -> Vec<Command> {
    match result {
      ModalResult::Issue(commands) => commands,
      _ => panic!("nothing issued"),
    }
  }

  #[test]
  fn adds_a_task_under_the_group_with_a_path_from_its_program() {
    let mut dialog = TaskDialog::new(
      TaskDialogMode::Add {
        after: Some(TaskPath::new("web/api").unwrap()),
      },
      Arc::default(),
      TaskLayer::default(),
      cx(),
      "web/".into(),
    );
    typed(&mut dialog, "npm run 'my dev'");
    let commands = issued(dialog.handle_key(&key(KeyCode::Enter)));
    let [
      Command::Add {
        target,
        spec,
        place,
        start: true,
        ..
      },
    ] = &commands[..]
    else {
      panic!("{commands:?}")
    };
    assert_eq!(target.to_string(), "web/npm");
    assert_eq!(*place, Place::After(TaskPath::new("web/api").unwrap()));
    assert_eq!(spec.argv().unwrap(), ["npm", "run", "my dev"]);
    assert_eq!(spec.label(), None);
  }

  /// Nor under itself, but up to the group it alone is in, whose place
  /// it takes.
  #[test]
  fn an_edited_task_cannot_move_under_itself() {
    let dialog = edit("{cmd: [api]}");
    assert!(dialog.taken("web/api/dev"));
    assert!(!dialog.taken("web"));
    assert!(!dialog.taken("web/api"));
    assert!(!dialog.taken("api"));
    assert!(dialog.taken("db/x"));
  }

  #[test]
  fn refuses_a_taken_path_and_a_bad_command_in_place() {
    let mut dialog = TaskDialog::new(
      TaskDialogMode::Add { after: None },
      Arc::default(),
      TaskLayer::default(),
      cx(),
      String::new(),
    );
    typed(&mut dialog, "a && b");
    assert!(matches!(
      dialog.handle_key(&key(KeyCode::Enter)),
      ModalResult::Keep
    ));
    assert!(dialog.form.field("cmd").unwrap().error.is_some());

    let mut dialog = TaskDialog::new(
      TaskDialogMode::Add { after: None },
      Arc::default(),
      TaskLayer::default(),
      cx(),
      String::new(),
    );
    typed(&mut dialog, "x");
    dialog.form.focus("path");
    typed(&mut dialog, "web");
    assert!(matches!(
      dialog.handle_key(&key(KeyCode::Enter)),
      ModalResult::Keep
    ));
    assert!(dialog.form.field("path").unwrap().error.is_some());
  }

  #[test]
  fn edits_only_what_changed_and_moves_on_a_new_path() {
    let spec = canonical(
      "{cmd: [cargo, run], cwd: /proj/api, autorestart: never, \
       env: {A: '1'}, log: {dir: /tmp}}",
    );
    let mut dialog = TaskDialog::new(
      TaskDialogMode::Edit {
        path: "web/api".into(),
        running: true,
        origin: None,
      },
      Arc::new(layer(&spec)),
      TaskLayer::default(),
      cx(),
      "web/api".into(),
    );
    assert_eq!(dialog.value("cwd"), "api", "shown from the root");
    // Nothing changed: nothing to do.
    assert!(matches!(
      dialog.handle_key(&key(KeyCode::Enter)),
      ModalResult::Close
    ));
    dialog.form.focus("title");
    typed(&mut dialog, "API");
    dialog.form.focus("env.new.0");
    typed(&mut dialog, "B=2");
    dialog.form.focus("path");
    dialog.handle_key(&Key::new(KeyCode::Char('u'), KeyMods::CONTROL));
    typed(&mut dialog, "api");
    let commands = issued(dialog.handle_key(&key(KeyCode::Enter)));
    let [
      Command::Update {
        target,
        changes: new,
        was: Some(was),
        restart: true,
      },
      Command::Move { to: Some(to), .. },
    ] = &commands[..]
    else {
      panic!("{commands:?}")
    };
    // Made from what was set when the dialog opened: nothing.
    assert_eq!(*was, TaskEntryYaml::default());
    assert_eq!(target.to_string(), "web/api");
    assert_eq!(to.to_string(), "api");
    // What was touched, and nothing else.
    assert_eq!(*new, changes("{label: API, env: {B: '2'}}"));
  }

  /// A duplicate is one command: a copy of the task that has what the
  /// dialog says.
  #[test]
  fn a_duplicate_is_a_copy_with_what_the_dialog_says() {
    let mut dialog = TaskDialog::new(
      TaskDialogMode::Duplicate {
        source: TaskPath::new("web/api").unwrap(),
      },
      Arc::new(layer(&canonical("{cmd: [api]}"))),
      TaskLayer {
        label: crate::spec::field::Field::Set("api 2".into()),
        ..TaskLayer::default()
      },
      cx(),
      "web/api_2".into(),
    );
    typed(&mut dialog, " --v2");
    let commands = issued(dialog.handle_key(&key(KeyCode::Enter)));
    let [
      Command::Duplicate {
        target,
        name: None,
        path: Some(path),
        changes: Some(here),
        start: true,
      },
    ] = &commands[..]
    else {
      panic!("{commands:?}")
    };
    assert_eq!(
      (target.to_string(), path.to_string()),
      ("web/api".into(), "web/api_2".into())
    );
    assert_eq!(*here, changes("{cmd: [api, --v2], label: api 2}"));
  }

  /// An edit that went in before its move failed is not sent again:
  /// saving once more only moves the task.
  #[test]
  fn after_a_failed_move_saving_again_only_moves() {
    let mut dialog = edit("{cmd: [api]}");
    typed(&mut dialog, " --v2");
    dialog.form.focus("path");
    dialog.handle_key(&Key::new(KeyCode::Char('u'), KeyMods::CONTROL));
    typed(&mut dialog, "api");
    let commands = issued(dialog.handle_key(&key(KeyCode::Enter)));
    assert!(matches!(
      &commands[..],
      [Command::Update { .. }, Command::Move { .. }]
    ));
    let failed = IssueError {
      done: 1,
      message: "a task already exists at 'api'".into(),
    };
    assert!(matches!(dialog.issued(Err(failed)), ModalResult::Keep));
    let commands = issued(dialog.handle_key(&key(KeyCode::Enter)));
    assert!(
      matches!(&commands[..], [Command::Move { .. }]),
      "{commands:?}"
    );
  }

  #[test]
  fn a_failed_move_keeps_both_sides_of_an_env_rename() {
    let mut dialog = edit("{cmd: [api], env: {A: a}}");
    reveal(&mut dialog, "env.var.A");
    dialog.handle_key(&Key::new(KeyCode::Char('u'), KeyMods::CONTROL));
    typed(&mut dialog, "B=b");
    dialog.set_text("path", "api");
    let commands = issued(dialog.submit());
    assert!(matches!(
      &commands[..],
      [Command::Update { .. }, Command::Move { .. }]
    ));
    let failed = IssueError {
      done: 1,
      message: "move failed".into(),
    };
    assert!(matches!(dialog.issued(Err(failed)), ModalResult::Keep));
    assert_eq!(dialog.value("env.var.A"), "A");
    assert_eq!(dialog.value("env.var.B"), "B=b");
    assert_eq!(dialog.form.focused().unwrap().id, "path");

    dialog.form.focus("env.new.0");
    dialog.handle_key(&Key::new(KeyCode::Char('r'), KeyMods::CONTROL));
    assert_eq!(dialog.value("env.var.A"), "A=a");
    let commands = issued(dialog.submit());
    let [
      Command::Update {
        changes: here,
        was: Some(was),
        ..
      },
      Command::Move { .. },
    ] = &commands[..]
    else {
      panic!("{commands:?}");
    };
    assert_eq!(*was, changes("{env: {A: null, B: b}}"));
    assert_eq!(*here, TaskEntryYaml::default());
  }

  #[test]
  fn a_failed_update_can_be_retried_without_losing_edits() {
    let mut dialog = edit("{cmd: [api]}");
    typed(&mut dialog, " --v2");
    dialog.set_text("path", "api");
    let first = issued(dialog.submit());
    assert!(matches!(
      dialog.handle_key(&key(KeyCode::Enter)),
      ModalResult::Keep
    ));
    let failed = IssueError {
      done: 0,
      message: "update failed".into(),
    };
    assert!(matches!(dialog.issued(Err(failed)), ModalResult::Keep));
    let retry = issued(dialog.submit());
    assert_eq!(first, retry);
  }

  fn layer(flat: &TaskEntryYaml) -> TaskLayer {
    TaskLayer::from_flat(flat).unwrap()
  }

  /// What is set here, as it is kept.
  fn changes(yaml: &str) -> TaskEntryYaml {
    let here = serde_yaml::from_str::<TaskEntryYaml>(yaml).unwrap();
    let here = TaskLayer::from_changes(&here, Path::new("/proj")).unwrap();
    here.changes()
  }

  /// All that an entry gives, as it is kept.
  fn canonical(yaml: &str) -> TaskEntryYaml {
    let spec = serde_yaml::from_str::<TaskEntryYaml>(yaml).unwrap();
    TaskLayer::from_entry(&spec, Path::new("/proj"))
      .unwrap()
      .entry()
  }

  /// A paste goes into the field with the focus, on one line; a click
  /// outside closes the dialog only while nothing was typed.
  #[test]
  fn a_paste_goes_into_the_field_and_a_click_outside_keeps_it() {
    let mut dialog = edit("{cmd: [api]}");
    assert!(matches!(dialog.click_outside(), ModalResult::Close));
    dialog.form.focus("cmd");
    dialog.handle_key(&Key::new(KeyCode::Char('u'), KeyMods::CONTROL));
    dialog.handle_paste("cargo run\n  --release\n");
    assert_eq!(dialog.value("cmd"), "cargo run   --release");
    assert!(matches!(dialog.click_outside(), ModalResult::Keep));
  }

  fn edit(spec: &str) -> TaskDialog {
    edit_over(spec, "{}")
  }

  /// The dialog on a task with `here` set over `base`.
  fn edit_over(base: &str, here: &str) -> TaskDialog {
    let here = serde_yaml::from_str::<TaskEntryYaml>(here).unwrap();
    TaskDialog::new(
      TaskDialogMode::Edit {
        path: "web/api".into(),
        running: false,
        origin: None,
      },
      Arc::new(layer(&canonical(base))),
      TaskLayer::from_changes(&here, Path::new("/proj")).unwrap(),
      cx(),
      "web/api".into(),
    )
  }

  fn saved(dialog: &mut TaskDialog) -> TaskEntryYaml {
    let commands = issued(dialog.handle_key(&key(KeyCode::Enter)));
    let [Command::Update { changes: here, .. }] = &commands[..] else {
      panic!("{commands:?}")
    };
    here.clone()
  }

  fn choose(dialog: &mut TaskDialog, id: &str, option: &str) {
    dialog.form.focus(id);
    dialog.handle_key(&key(KeyCode::Char(' ')));
    for _ in 0..10 {
      if dialog.form.focused().unwrap().value() == option {
        break;
      }
      dialog.handle_key(&key(KeyCode::Right));
    }
    assert_eq!(dialog.value(id), option);
  }

  fn shown(dialog: &TaskDialog, id: &str) -> bool {
    let index = dialog.form.fields.iter().position(|f| f.id == id).unwrap();
    dialog.form.shown(index)
  }

  #[test]
  fn an_equivalent_edit_needs_no_update() {
    let mut dialog = edit_over(
      "{cmd: [api]}",
      "{cwd: /proj/web, deps: [cache, db], stop: {timeout: 1m}}",
    );
    for (id, value) in [
      ("cwd", "./tmp/../web"),
      ("deps", "db cache db"),
      ("stop.timeout", "60s"),
    ] {
      let field = dialog.form.field_mut(id).unwrap();
      field.set_text(value);
      field.touch();
    }
    assert!(matches!(dialog.submit(), ModalResult::Close));
  }

  #[test]
  fn editing_a_signal_keeps_the_group_and_unshown_settings() {
    let mut dialog = edit_over(
      "{cmd: [api], stop: {signal: SIGINT, group: false}}",
      "{pty: false, stop: {timeout: 3s}, log: {enabled: true}}",
    );
    choose(&mut dialog, "stop", "SIGTERM");
    assert_eq!(
      saved(&mut dialog),
      changes(
        "{pty: false, stop: {signal: SIGTERM, group: false, timeout: 3s}, \
         log: {enabled: true}}"
      ),
    );
  }

  #[test]
  fn invalid_edits_point_to_the_field() {
    for (id, value, reason) in [
      ("script", "web.sh", ".js or .mjs"),
      ("tags", "web dynamic", "runner's tag"),
      ("cwd", "<CONFIG_DIR>/web", "not supported"),
      ("stop.timeout", "25h", "longer than 24h"),
    ] {
      let mut dialog = edit("{script: /proj/web.js}");
      let field = dialog.form.field_mut(id).unwrap();
      field.set_text(value);
      field.touch();
      let (field, message) = dialog.build().unwrap_err();
      assert_eq!(field, Some(id));
      assert!(message.contains(reason), "{message}");
    }
  }

  #[test]
  fn editing_a_ready_timeout_preserves_the_check() {
    for check in [
      "log: listening",
      "tcp: '[::1]:5432', interval: 250ms",
      "http: http://localhost:3000/health",
      "cmd: [check, 'two words']",
      "file: ./web.ready",
    ] {
      let mut dialog = edit(&format!("{{cmd: [api], ready: {{{check}}}}}"));
      dialog.form.focus("ready.timeout");
      typed(&mut dialog, "30s");
      assert_eq!(
        saved(&mut dialog),
        changes(&format!("{{ready: {{{check}, timeout: 30s}}}}")),
      );
    }
  }

  #[test]
  fn ready_takes_the_fields_of_its_check() {
    let mut dialog = edit("{cmd: [pg]}");
    assert!(shown(&dialog, "ready"));
    dialog.form.focus("ready");
    for id in ["ready.value", "ready.interval", "ready.timeout"] {
      assert!(!shown(&dialog, id), "{id} while it starts");
    }
    choose(&mut dialog, "ready", "output has");
    assert!(shown(&dialog, "ready.value") && shown(&dialog, "ready.timeout"));
    assert!(
      !shown(&dialog, "ready.interval"),
      "the output is not polled"
    );
    choose(&mut dialog, "ready", "port opens");
    assert!(shown(&dialog, "ready.interval"));
    dialog.form.focus("ready.value");
    typed(&mut dialog, "5432");
    dialog.form.focus("ready.interval");
    typed(&mut dialog, "2s");
    assert_eq!(
      saved(&mut dialog).get("ready").unwrap(),
      &serde_yaml::from_str::<Value>("{tcp: 5432, interval: 2s}").unwrap()
    );
  }

  /// Off is written, not left out: `defaults` would turn it back on.
  #[test]
  fn autostart_turned_off_says_so() {
    let mut dialog = edit("{cmd: [pg], autostart: true}");
    dialog.form.focus("autostart");
    dialog.handle_key(&key(KeyCode::Char(' ')));
    assert_eq!(
      saved(&mut dialog).get("autostart"),
      Some(&Value::Bool(false))
    );
  }

  /// A new task's dialog sends what was typed and no more: the runner
  /// adds `defaults`, and the dialog says so.
  #[test]
  fn a_new_task_sends_only_what_was_typed() {
    let mut dialog = TaskDialog::new(
      TaskDialogMode::Add { after: None },
      Arc::default(),
      TaskLayer::default(),
      cx(),
      String::new(),
    );
    assert!(dialog.note().unwrap().contains("`defaults`"));
    typed(&mut dialog, "pg");
    let commands = issued(dialog.handle_key(&key(KeyCode::Enter)));
    let [Command::Add { spec, .. }] = &commands[..] else {
      panic!("{commands:?}")
    };
    assert_eq!(*spec, canonical("{cmd: [pg]}"));
  }

  /// Emptied is none, whatever the entry says; reset is what it says,
  /// shown dim. Setting a field to what the entry says sets it all the
  /// same.
  #[test]
  fn a_field_is_set_emptied_or_reset() {
    let reset = |dialog: &mut TaskDialog, id: &str| {
      dialog.form.focus(id);
      dialog.handle_key(&Key::new(KeyCode::Char('r'), KeyMods::CONTROL));
    };
    let empty = |dialog: &mut TaskDialog, id: &str| {
      dialog.form.focus(id);
      dialog.handle_key(&Key::new(KeyCode::Char('u'), KeyMods::CONTROL));
    };
    let base = "{cmd: [api], label: API, cwd: /proj/a, deps: [db], tags: [t]}";
    let mut dialog = edit(base);
    assert!(dialog.form.fields.iter().all(|f| {
      f.inherited || setting_of(&f.id).is_none() || f.id == "env.new.0"
    }));
    for id in ["title", "cwd", "deps", "tags"] {
      empty(&mut dialog, id);
      assert!(!dialog.form.field(id).unwrap().inherited);
    }
    let none = "{label: null, cwd: null, deps: [], tags: []}";
    assert_eq!(saved(&mut dialog), changes(none));

    let mut dialog = edit_over(base, "{cmd: [mine], label: Mine, cwd: null}");
    assert_eq!(dialog.value("title"), "Mine");
    assert_eq!(dialog.value("cwd"), "");
    assert!(!dialog.form.field("cwd").unwrap().inherited);
    for id in ["cmd", "title", "cwd"] {
      reset(&mut dialog, id);
      assert!(dialog.form.field(id).unwrap().inherited);
    }
    assert_eq!(dialog.value("cwd"), "a");
    assert_eq!(saved(&mut dialog), TaskEntryYaml::default());

    let mut dialog = edit("{cmd: [api], autostart: true}");
    dialog.form.focus("autostart");
    dialog.handle_key(&key(KeyCode::Char(' ')));
    dialog.handle_key(&key(KeyCode::Char(' ')));
    assert_eq!(saved(&mut dialog), changes("{autostart: true}"));
  }

  /// Each variable is set, unset, or reset by itself; the empty row
  /// resets them all.
  #[test]
  fn each_variable_is_a_field_of_its_own() {
    let ctrl = |c| Key::new(KeyCode::Char(c), KeyMods::CONTROL);
    let base = "{cmd: [api], env: {A: a, B: b, C: c}}";
    let mut dialog = edit(base);
    reveal(&mut dialog, "env.var.A");
    dialog.handle_key(&ctrl('u'));
    reveal(&mut dialog, "env.var.B");
    typed(&mut dialog, "2");
    let here = "{env: {A: null, B: b2}}";
    assert_eq!(saved(&mut dialog), changes(here));

    // Opened again, the one unset has a row that says so.
    let mut dialog = edit_over(base, here);
    assert_eq!(dialog.env_rows().count(), 4);
    assert_eq!(dialog.value("env.var.A"), "A");
    dialog.form.focus("env.var.A");
    dialog.handle_key(&ctrl('r'));
    assert_eq!(dialog.value("env.var.A"), "A=a");
    assert_eq!(saved(&mut dialog), changes("{env: {B: b2}}"));

    let mut dialog = edit_over(base, here);
    dialog.form.focus("env.new.0");
    dialog.handle_key(&ctrl('r'));
    assert_eq!(saved(&mut dialog), TaskEntryYaml::default());

    let mut dialog = edit_over(base, "{env: {FUTURE: null}}");
    reveal(&mut dialog, "env.var.B");
    typed(&mut dialog, "2");
    assert_eq!(saved(&mut dialog), changes("{env: {FUTURE: null, B: b2}}"));
  }

  #[test]
  fn new_rows_do_not_collide_with_variable_names() {
    let mut dialog = edit("{cmd: [api], env: {new.0: old}}");
    dialog.form.focus("env.new.0");
    typed(&mut dialog, "OTHER=added");
    reveal(&mut dialog, "env.var.new.0");
    typed(&mut dialog, "2");
    assert_eq!(
      saved(&mut dialog),
      changes("{env: {new.0: old2, OTHER: added}}"),
    );
  }

  /// A new task shows the project's `defaults` once the runner says them,
  /// under what was typed by then, and sets none of them.
  #[test]
  fn a_new_task_shows_the_defaults() {
    let mut dialog = TaskDialog::new(
      TaskDialogMode::Add { after: None },
      Arc::default(),
      TaskLayer::default(),
      cx(),
      String::new(),
    );
    typed(&mut dialog, "pg");
    dialog.form.focus("env.new.0");
    typed(&mut dialog, "B=2");
    let defaults = "{autostart: true, stop: SIGINT, env: {A: a}}";
    dialog.defaults(&serde_yaml::from_str(defaults).unwrap());
    assert_eq!(dialog.form.focused().unwrap().id, "env.new.0");
    assert_eq!(dialog.value("cmd"), "pg");
    assert_eq!(dialog.value("stop"), "SIGINT");
    assert!(dialog.form.field("autostart").unwrap().on());
    let rows: Vec<&str> = dialog.env_rows().map(Field::value).collect();
    assert_eq!(rows, ["A=a", "B=2", ""]);
    let commands = issued(dialog.handle_key(&key(KeyCode::Enter)));
    let [Command::Add { spec, .. }] = &commands[..] else {
      panic!("{commands:?}")
    };
    assert_eq!(*spec, canonical("{cmd: [pg], env: {B: '2'}}"));
  }

  #[test]
  fn a_job_takes_no_ready_check_and_no_restart_always() {
    let mut dialog =
      edit("{cmd: [make], autorestart: always, ready: {log: done}}");
    dialog.form.focus("type");
    dialog.handle_key(&key(KeyCode::Right));
    assert!(!shown(&dialog, "ready"));
    assert_eq!(dialog.value("restart"), "on-failure");
    let spec = saved(&mut dialog);
    assert_eq!(spec.get("type"), Some(&Value::from("job")));
    assert_eq!(spec.get("autorestart"), Some(&Value::from("on-failure")));
    // Not set: made a service again, it has the entry's check.
    assert_eq!(spec.get("ready"), None);
  }

  /// A value of the task shows once asked for, and takes no keys before;
  /// one typed here is in sight.
  #[test]
  fn values_of_variables_are_hidden_until_shown() {
    let drawn = |dialog: &mut TaskDialog| {
      let size = crate::term::Size {
        width: 80,
        height: 40,
      };
      let mut grid = Grid::new(size, 0);
      dialog.render(&mut grid, &Keymap::default(), &Theme::dark());
      (0..40)
        .map(|row| grid.row_text(row) + "\n")
        .collect::<String>()
    };
    let mut dialog = edit("{cmd: [api], env: {TOKEN: secret}}");
    dialog.form.focus("env.var.TOKEN");
    let text = drawn(&mut dialog);
    assert!(text.contains("TOKEN=••••"), "{text}");
    assert!(!text.contains("secret"), "{text}");
    typed(&mut dialog, "x");
    dialog.handle_paste("y");
    assert!(matches!(dialog.submit(), ModalResult::Close));

    reveal(&mut dialog, "env.var.TOKEN");
    assert!(drawn(&mut dialog).contains("TOKEN=secret"));
    typed(&mut dialog, "2");
    assert_eq!(saved(&mut dialog), changes("{env: {TOKEN: secret2}}"));
  }

  /// `defaults` that come while a list is open add rows before it.
  #[test]
  fn defaults_leave_an_open_list_where_it_is() {
    let mut dialog = TaskDialog::new(
      TaskDialogMode::Add { after: None },
      Arc::default(),
      TaskLayer::default(),
      cx(),
      String::new(),
    );
    dialog.form.focus("stop");
    dialog.handle_key(&key(KeyCode::Char(' ')));
    let defaults = "{env: {A: a, B: b}}";
    dialog.defaults(&serde_yaml::from_str(defaults).unwrap());
    let mut grid = Grid::new(
      crate::term::Size {
        width: 80,
        height: 40,
      },
      0,
    );
    dialog.render(&mut grid, &Keymap::default(), &Theme::dark());
    dialog.handle_key(&key(KeyCode::Char('j')));
    dialog.handle_key(&key(KeyCode::Enter));
    assert_eq!(dialog.value("stop"), "SIGINT");
  }

  #[test]
  fn stop_with_a_signal_keys_or_a_command() {
    let mut dialog = edit("{cmd: [up], stop: SIGUSR2}");
    assert_eq!(dialog.value("stop"), "SIGUSR2", "its own signal is offered");
    assert!(!shown(&dialog, "stop.value"));
    choose(&mut dialog, "stop", "command");
    assert!(shown(&dialog, "stop.value"));
    assert!(matches!(
      dialog.handle_key(&key(KeyCode::Enter)),
      ModalResult::Keep
    ));
    assert_eq!(dialog.form.focused().unwrap().id, "stop.value");
    typed(&mut dialog, "docker compose stop");
    assert_eq!(
      saved(&mut dialog).get("stop").unwrap(),
      &serde_yaml::from_str::<Value>("{cmd: [docker, compose, stop]}").unwrap()
    );

    let mut dialog = edit("{cmd: [up], stop: {keys: ['<C-c>'], timeout: 5s}}");
    assert_eq!(dialog.value("stop.value"), "<C-c>");
    choose(&mut dialog, "stop", "SIGINT");
    dialog.form.focus("stop.timeout");
    dialog.handle_key(&Key::new(KeyCode::Char('u'), KeyMods::CONTROL));
    // Emptied, it is the limit of nobody: not the entry's 5s.
    assert_eq!(
      saved(&mut dialog).get("stop").unwrap(),
      &serde_yaml::from_str::<Value>("{signal: SIGINT, timeout: null}")
        .unwrap()
    );
  }

  #[test]
  fn changing_the_stop_timeout_keeps_a_cleared_method() {
    let mut dialog = edit_over("{cmd: [up], stop: SIGINT}", "{stop: null}");
    dialog.form.focus("stop.timeout");
    typed(&mut dialog, "9s");
    assert_eq!(
      saved(&mut dialog),
      changes("{stop: {signal: null, timeout: 9s}}")
    );
  }

  #[test]
  fn sizes_and_scrolls_when_short() {
    let mut dialog = edit("{cmd: [api]}");
    assert!(shown(&dialog, "cwd"));
    assert!(shown(&dialog, "tags"));
    assert_eq!(dialog.size(Rect::new(0, 0, 60, 40)).0, 60);
    assert_eq!(dialog.size(Rect::new(0, 0, 80, 40)).0, 80);
    assert_eq!(dialog.size(Rect::new(0, 0, 120, 40)).0, 84);
    assert_eq!(dialog.size(Rect::new(0, 0, 200, 40)).0, 84);
    // Clamps height with room for a margin when the screen is short.
    assert_eq!(dialog.size(Rect::new(0, 0, 120, 14)).1, 12);

    let mut grid = Grid::new(
      crate::term::Size {
        width: 100,
        height: 14,
      },
      0,
    );
    dialog.form.focus("tags");
    dialog.render(&mut grid, &Keymap::default(), &Theme::dark());
    let screen: String = (0..14).map(|row| grid.row_text(row) + "\n").collect();
    assert!(screen.contains("Tags"), "{screen}");
    assert!(dialog.form.scroll_top() > 0);
  }
}
