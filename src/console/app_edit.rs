//! The console's part in changing tasks: the task dialog, the task
//! menu, moving tasks by key and by drag, and the config changes dialog.
//! Whatever has to wait on a runner runs in a spawned future, which posts
//! back what to do on the console once it is done.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::command::Command;
use crate::console::{
  action::{Action, RunnerTab},
  modal::{
    config_error::ConfigErrorModal,
    menu::{MenuItem, MenuModal},
    modal::{IssueError, Modal, ModalResult},
    reload::ReloadModal,
    remove_task::RemoveTaskModal,
    save::SaveModal,
    task_dialog::{DialogContext, TaskDialog, TaskDialogMode},
  },
  state::{Drag, Drop, Toast},
  task_tree::{Group, Node},
};
use crate::kernel::{
  kernel_message::Place,
  task_path::{TaskPath, is_at_or_under},
};
use crate::protocol::{RpcRequest, rpc::DefaultsResult};
use crate::reload::{Plan, ReloadResult};
use crate::spec::{Def, TaskLayer, field::Field};
use crate::target::Target;
use crate::tasks_save::{SavePlan, SaveResult};
use crate::term::{
  grid::Rect,
  mouse::{MouseButton, MouseEvent, MouseEventKind},
};

use super::{App, AppMsg, RunnerId, runners::config_changes};
use crate::console::ui_tasks::{INDENT, PAD};

/// The menu item for what the config and the tasks differ in.
pub(super) const CONFIG_ITEM: &str = "Config changes…";
/// The menu item to write to dekit.yaml what was done to the tasks here.
pub(super) const SAVE_ITEM: &str = "Save to dekit.yaml…";

/// How long a toast stays.
const TOAST: Duration = Duration::from_secs(4);

/// What one of the console's own futures does on the console once it is
/// done, to the console as it is by then.
pub struct ConsoleMsg(Box<dyn FnOnce(&mut App) + Send>);

impl ConsoleMsg {
  pub(super) fn new(f: impl FnOnce(&mut App) + Send + 'static) -> Self {
    ConsoleMsg(Box::new(f))
  }
}

/// Posts to the console from its futures.
#[derive(Clone)]
pub(super) struct Poster(tokio::sync::mpsc::UnboundedSender<AppMsg>);

impl Poster {
  pub(super) fn post(&self, f: impl FnOnce(&mut App) + Send + 'static) {
    let _ = self.0.send(AppMsg::Post(ConsoleMsg::new(f)));
  }
}

#[derive(Clone, Copy)]
pub(super) enum Purpose {
  Edit,
  Duplicate,
  Copy,
}

impl App {
  pub(super) fn poster(&self) -> Poster {
    Poster(self.tx.clone())
  }

  /// Runs `f` off the console, then on the console what it returns.
  pub(super) fn spawn<F, R>(&self, f: F)
  where
    F: Future<Output = R> + Send + 'static,
    R: FnOnce(&mut App) + Send + 'static,
  {
    let post = self.poster();
    tokio::spawn(async move { post.post(f.await) });
  }

  /// Runs `f` off the console, then shows the modal it makes, or why the
  /// config does not load, unless another was opened meanwhile: that is
  /// what the user moved on to. Its commands go to `runner`.
  pub(super) fn spawn_modal<F>(&self, runner: Option<RunnerId>, f: F)
  where
    F: Future<Output = anyhow::Result<Option<Box<dyn Modal>>>> + Send + 'static,
  {
    let seq = self.modal_seq;
    let root = runner
      .or_else(|| self.focused().map(|runner| runner.id))
      .map_or_else(std::env::temp_dir, |id| self.root(id));
    self.spawn(async move {
      let modal = f.await;
      move |app: &mut App| {
        let modal = match modal {
          Ok(Some(modal)) => modal,
          Ok(None) => return,
          Err(err) => Box::new(ConfigErrorModal::new(&err, &root)),
        };
        if app.modal_seq == seq {
          app.open(modal);
          app.modal_runner = runner;
        }
      }
    });
  }

  /// Closes the modal. When the focus moved under it, input pauses.
  pub(super) fn close_modal(&mut self) {
    self.modal = None;
    if let Some(paused) = self.pause_after.take() {
      self.open(Box::new(paused));
    }
  }

  /// Shows a modal in place of any other.
  pub(super) fn open(&mut self, modal: Box<dyn Modal>) {
    self.modal = Some(modal);
    self.modal_seq += 1;
    self.modal_runner = None;
  }

  /// The modal that was opened as number `seq`, while it is open.
  pub(super) fn modal_at(&mut self, seq: u64) -> Option<&mut Box<dyn Modal>> {
    self.modal.as_mut().filter(|_| self.modal_seq == seq)
  }

  /// `open`, for a modal whose commands go to `runner`.
  pub(super) fn open_for(&mut self, runner: RunnerId, modal: Box<dyn Modal>) {
    self.open(modal);
    self.modal_runner = Some(runner);
  }

  pub(super) fn toast(&mut self, text: impl Into<String>, error: bool) {
    self.state.toast = Some(Toast {
      text: text.into(),
      error,
      until: Instant::now() + TOAST,
    });
    self.dirty = true;
  }

  pub(super) fn handle_console_msg(&mut self, ConsoleMsg(f): ConsoleMsg) {
    f(self);
  }

  /// A runner's project directory, or where `dekit mprocs` runs.
  fn root(&self, runner: RunnerId) -> std::path::PathBuf {
    match self.runner(runner).and_then(|r| r.link.runner()) {
      Some(spec) => spec.root.clone(),
      None => std::env::current_dir()
        .unwrap_or_else(|_| std::path::Path::new("/").into()),
    }
  }

  /// How the commands modal `issuer` issued went: to it while it is open,
  /// as a toast otherwise. A task it added to `runner` is selected where
  /// that is shown.
  pub(super) fn issued(
    &mut self,
    issuer: u64,
    runner: RunnerId,
    result: Result<(), IssueError>,
    added: Option<String>,
  ) {
    if self.modal_seq == issuer
      && let Some(runner) = self.runners.iter().find(|r| r.id == runner)
      && let tab = self.state.tab_mut()
      && tab.shows(runner.id)
    {
      let path = added.and_then(|p| super::list_path(runner.prefix(tab), &p));
      if let Some(path) = path {
        tab.tasks.select_listed(path);
      }
    }
    match self.modal_at(issuer) {
      Some(modal) => {
        let result = modal.issued(result);
        self.modal_result(result);
      }
      None => {
        if let Err(err) = result {
          self.toast(err.message, true);
        }
      }
    }
  }

  /// Carries a modal's result out.
  pub(super) fn modal_result(&mut self, result: ModalResult) {
    let runner = self
      .modal_runner
      .or_else(|| self.focused().map(|runner| runner.id));
    match result {
      ModalResult::Keep => (),
      ModalResult::Close => self.close_modal(),
      ModalResult::CloseWith(text) => {
        self.close_modal();
        self.toast(text, false);
      }
      ModalResult::Update(step) => self.update_step(step),
      ModalResult::Run(action) => {
        self.close_modal();
        // A pending project switch can finish while Quit is open.
        if matches!(action, Action::Quit | Action::Down)
          && runner != self.focused().map(|r| r.id)
        {
          return;
        }
        // For the runner it was opened for, whatever is in focus by now.
        if let (Action::Command { command }, Some(runner)) = (&action, runner) {
          return self.issue_on(runner, (**command).clone());
        }
        self.handle_action(action);
      }
      ModalResult::Issue(commands) => {
        if let Some(runner) = runner {
          self.issue_for_modal(runner, commands);
        }
      }
      ModalResult::ApplyReload(plan) => {
        self.close_modal();
        if let Some(runner) = runner {
          self.apply_reload(runner, *plan);
        }
      }
      ModalResult::ShowSave => {
        self.close_modal();
        if let Some(runner) = runner {
          self.show_save(runner);
        }
      }
      ModalResult::Save(plan) => {
        self.close_modal();
        if let Some(runner) = runner {
          self.save(runner, plan);
        }
      }
      ModalResult::Copy { text, toast } => {
        self.yank(text);
        self.toast(toast, false);
      }
      ModalResult::Edit { text, suffix, size } => {
        self.edit_for_modal(text, suffix, size)
      }
    }
  }

  /// Opens the user's editor for the modal that asked, which shows it,
  /// then gives it the text back while it is open.
  fn edit_for_modal(
    &mut self,
    text: String,
    suffix: &'static str,
    size: crate::term::Size,
  ) {
    let issuer = self.modal_seq;
    let poster = self.poster();
    let render = poster.clone();
    let opened = crate::console::editor::Editor::open(
      &text,
      suffix,
      size,
      move || render.post(|app| app.dirty = true),
      move |edited| {
        poster.post(move |app| {
          if let Some(modal) = app.modal_at(issuer) {
            modal.edited(edited.map_err(|err| format!("{err:#}")));
            app.dirty = true;
          }
        })
      },
    );
    if let Some(modal) = &mut self.modal {
      match opened {
        Ok(editor) => modal.editor(editor),
        Err(err) => modal.edited(Err(format!("{err:#}"))),
      }
    }
  }

  /// Runs the commands one after another on a runner, then tells the
  /// modal.
  fn issue_for_modal(&mut self, runner: RunnerId, commands: Vec<Command>) {
    let Some(link) = self.runner(runner).map(|r| r.link.clone()) else {
      return;
    };
    let issuer = self.modal_seq;
    self.spawn(async move {
      let mut added = None;
      let mut result = Ok(());
      for (done, command) in commands.iter().enumerate() {
        let request = RpcRequest::Command(command.clone());
        if let Err(err) = link.request(request).await {
          let message = err.to_string();
          result = Err(IssueError { done, message });
          break;
        }
        let made = match command {
          Command::Add { target, .. } => Some(target),
          Command::Duplicate { path, .. } => path.as_ref(),
          _ => None,
        };
        if let Some(target) = made
          && let Ok(key) = target.key()
        {
          added = Some(key.path.to_string());
        }
      }
      move |app: &mut App| app.issued(issuer, runner, result, added)
    });
  }

  /// Issues a command on the focused runner now; a failure shows as a
  /// toast.
  pub(super) fn issue(&self, command: Command) {
    if let Some(runner) = self.focused().map(|runner| runner.id) {
      self.issue_on(runner, command);
    }
  }

  pub(super) fn issue_on(&self, runner: RunnerId, command: Command) {
    self.issue_then(runner, command, |app, result| {
      if let Err(err) = result {
        app.toast(err, true);
      }
    });
  }

  /// Issues a command, then does `then` on the console with how it went.
  pub(super) fn issue_then(
    &self,
    runner: RunnerId,
    command: Command,
    then: impl FnOnce(&mut App, Result<(), String>) + Send + 'static,
  ) {
    let Some(link) = self.runner(runner).map(|r| r.link.clone()) else {
      return;
    };
    self.spawn(async move {
      let result = link
        .request(RpcRequest::Command(command))
        .await
        .map(drop)
        .map_err(|err| err.to_string());
      move |app: &mut App| then(app, result)
    });
  }

  fn dialog_context(&self, runner: RunnerId) -> DialogContext {
    DialogContext {
      root: self.root(runner),
      paths: self.remote_paths(runner),
      system_shell: self.config.system_shell,
    }
  }

  pub(super) fn show_add_task(&mut self) {
    let Some(runner) = self.focused().map(|runner| runner.id) else {
      return self.toast("Open a project first.", false);
    };
    let (group, after) = match self.state.tab().tasks.selected() {
      Some((path, Node::Group(_))) => {
        match self.runner_at(path.as_str()).and_then(|(_, rest)| rest) {
          Some(rest) => (format!("{rest}/"), None),
          None => (String::new(), None),
        }
      }
      Some((_, Node::Task(task))) => {
        let path = self.remote_path(task).and_then(|p| TaskPath::new(p).ok());
        let group = path
          .as_ref()
          .and_then(TaskPath::parent)
          .filter(|parent| !parent.is_root())
          .map(|parent| format!("{parent}/"))
          .unwrap_or_default();
        (group, path)
      }
      None => (String::new(), None),
    };
    let dialog = TaskDialog::new(
      TaskDialogMode::Add { after },
      Default::default(),
      TaskLayer::default(),
      self.dialog_context(runner),
      group,
    );
    self.open_for(runner, Box::new(dialog));
    let Some(link) = self.runner(runner).map(|r| r.link.clone()) else {
      return;
    };
    // Shown once they come: typing starts right away.
    let seq = self.modal_seq;
    self.spawn(async move {
      let result = link.ask::<DefaultsResult>(RpcRequest::Defaults {}).await;
      move |app: &mut App| match (result, app.modal_at(seq)) {
        (Ok(result), Some(modal)) => {
          modal.defaults(&result.defaults);
          app.dirty = true;
        }
        (Ok(_), _) => (),
        (Err(err), _) => log::warn!("Can't get the `defaults`: {err:#}"),
      }
    });
  }

  pub(super) fn show_edit_task(&mut self, purpose: Purpose) {
    let Some(task) = self.state.current_task() else {
      return self.toast("Select a task first.", false);
    };
    let Some(spec) = task.spec.clone() else {
      return self.toast("This task can't be edited.", true);
    };
    let (runner, active) = (task.runner, task.status.is_active());
    let origin = task.origin.clone();
    let label = task.label.clone();
    let path = self.remote_path(task).unwrap_or_default();
    // With nothing set here, all it has is its base's.
    let base = task.base.clone().unwrap_or_else(|| spec.clone());
    let here = task.changes.clone().unwrap_or_default();
    let root = self.root(runner);
    let def = TaskLayer::from_flat(&base).and_then(|base| {
      Def::new(Arc::new(base), TaskLayer::from_changes(&here, &root)?)
    });
    let def = match def {
      Ok(def) => def,
      Err(err) => return self.toast(format!("Can't read it: {err:#}"), true),
    };
    match purpose {
      Purpose::Copy => match spec.cmd_line() {
        Some(line) => {
          self.yank(line);
          self.toast("Copied the command.", false);
        }
        None => self.toast("This task runs no command.", true),
      },
      Purpose::Edit => {
        let mode = TaskDialogMode::Edit {
          path: path.clone(),
          running: active,
          origin,
        };
        let dialog = TaskDialog::new(
          mode,
          def.base().clone(),
          def.here().clone(),
          self.dialog_context(runner),
          path,
        );
        self.open_for(runner, Box::new(dialog));
      }
      Purpose::Duplicate => {
        let source = match TaskPath::new(path) {
          Ok(source) => source,
          Err(err) => {
            return self.toast(format!("Can't duplicate task: {err}"), true);
          }
        };
        let copy_path = self.unique_path(runner, source.as_str());
        let mut here = def.for_copy();
        if let Some(label) = spec.label().map(String::from).or(label) {
          here.label = Field::Set(self.unique_label(runner, &label, None));
        }
        let dialog = TaskDialog::new(
          TaskDialogMode::Duplicate { source },
          def.base().clone(),
          here,
          self.dialog_context(runner),
          copy_path,
        );
        self.open_for(runner, Box::new(dialog));
      }
    }
  }

  pub(super) fn show_remove(&mut self) {
    let (runner, modal) = match self.state.tab().tasks.selected() {
      Some((_, Node::Task(task))) => (
        task.runner,
        RemoveTaskModal {
          target: Target::Id(task.remote),
          what: format!("task {}", task.name()),
          running: task.status.is_active(),
        },
      ),
      Some((path, Node::Group(group))) => {
        let Some((runner, Some(rest))) = self.runner_at(path.as_str()) else {
          return self.toast("A runner's tasks are removed one by one.", false);
        };
        (
          runner,
          RemoveTaskModal {
            target: Target::glob(&rest),
            what: match group.len() {
              0 => format!("{} {rest}/", group_noun(group)),
              n => format!("{} {rest}/ and its {n} tasks", group_noun(group)),
            },
            running: self.state.tab().tasks.any_active(path),
          },
        )
      }
      None => return,
    };
    self.open_for(runner, Box::new(modal));
  }

  /// The menu for the selected row, or with `none` for the list itself.
  pub(super) fn show_task_menu(&mut self, anchor: Option<Rect>, none: bool) {
    let keymap = &self.keymap;
    let item =
      |label: &str, action: Action| MenuItem::new(label, action, keymap);
    let selected_area = if none {
      None
    } else {
      self.state.tab().tasks.selected_area()
    };
    let selected = if none {
      None
    } else {
      self.state.tab().tasks.selected()
    };
    let (title, items) = match selected {
      Some((path, Node::Task(task))) => {
        let active = task.status.is_active();
        let mut items = vec![
          if active {
            item("Stop", Action::StopTask { task: None })
          } else {
            item("Start", Action::StartTask { task: None })
          },
          item("Restart", Action::RestartTask { task: None }),
          item("Force restart", Action::ForceRestartTask { task: None }),
          item("Kill", Action::KillTask { task: None }).enabled(active),
          item("Edit…", Action::ShowEditTask).separated(),
          item("Duplicate…", Action::ShowDuplicateTask),
          item("Copy command", Action::CopyTaskCommand),
          item("Move up", Action::MoveTaskUp),
          item("Move down", Action::MoveTaskDown),
          item("Zoom", Action::Zoom).separated(),
        ];
        items.push(item("Remove…", Action::ShowRemoveTask).separated());
        (path.to_string(), items)
      }
      Some((path, Node::Group(group))) => {
        let runner = self.runner_at(path.as_str());
        let of_runner = runner.as_ref().is_some_and(|(_, rest)| rest.is_none());
        let mut items = vec![
          item("Start all", Action::StartTask { task: None }),
          item("Stop all", Action::StopTask { task: None })
            .enabled(self.state.tab().tasks.any_active(path)),
          item("Restart all", Action::RestartTask { task: None }),
          item("Add a task here…", Action::ShowAddTask).separated(),
          if group.collapsed {
            item("Expand", Action::Expand)
          } else {
            item("Collapse", Action::Collapse)
          },
        ];
        if of_runner {
          if self.project_in_focus() {
            items.push(item(CONFIG_ITEM, Action::ShowReload));
            items.push(item(SAVE_ITEM, Action::ShowSave));
          }
        } else {
          items.extend([
            item("Move up", Action::MoveTaskUp),
            item("Move down", Action::MoveTaskDown),
            item(
              &format!("Remove {}…", group_noun(group)),
              Action::ShowRemoveTask,
            )
            .separated(),
          ]);
        }
        (format!("{path}/"), items)
      }
      None if self.focused().is_none() => {
        let pick = |tab| Action::ShowRunnerSelect { tab };
        let items = vec![
          item("Open project", pick(RunnerTab::Open)),
          item("Switch project", pick(RunnerTab::Switch)),
        ];
        ("projects".to_string(), items)
      }
      None => {
        let mut items = vec![item("Add a task…", Action::ShowAddTask)];
        if self.project_in_focus() {
          items.push(item(CONFIG_ITEM, Action::ShowReload));
          items.push(item(SAVE_ITEM, Action::ShowSave));
        }
        ("tasks".to_string(), items)
      }
    };
    let anchor = anchor
      .or(selected_area.map(|area| Rect {
        x: area.x + PAD + 2,
        ..area
      }))
      .unwrap_or_else(|| self.state.tab().tasks.area());
    self.open(Box::new(
      MenuModal::new(anchor, items)
        .title(title)
        .keep(selected_area),
    ));
  }

  /// Swaps the selected task or group with the one beside it.
  pub(super) fn move_selected(&mut self, down: bool) {
    let Some((path, _)) = self.state.tab().tasks.selected() else {
      return;
    };
    let path = path.clone();
    let Some((runner, Some(from))) = self.runner_at(path.as_str()) else {
      return;
    };
    let siblings = self.state.tab().tasks.siblings(&path);
    let Some(at) = siblings.iter().position(|s| *s == path) else {
      return;
    };
    let beside = |at: usize| -> Option<TaskPath> {
      let (_, rest) = self.runner_at(siblings[at].as_str())?;
      TaskPath::new(rest?).ok()
    };
    let place = match (down, at) {
      (true, at) if at + 1 < siblings.len() => match beside(at + 1) {
        Some(after) => Place::After(after),
        None => return,
      },
      (false, 0) | (true, _) => return,
      (false, 1) => Place::First,
      (false, at) => match beside(at - 2) {
        Some(after) => Place::After(after),
        None => return,
      },
    };
    self.issue_on(
      runner,
      Command::Move {
        target: Target::glob(&from),
        to: None,
        place,
      },
    );
  }

  /// A runner's config changes. With none in the config to
  /// pick from, the reload at once, for what it has besides its tasks.
  pub(super) fn show_reload(&mut self, id: RunnerId) {
    let Some(runner) = self.runner(id) else {
      return;
    };
    if runner.link.runner().is_none() {
      return;
    }
    let link = runner.link.clone();
    let post = self.poster();
    self.spawn_modal(Some(id), async move {
      let (plan, diff) = config_changes(&link).await?;
      if plan.len() == 0 {
        let apply = RpcRequest::Reload {
          apply: true,
          plan: None,
        };
        link.request(apply).await?;
        if diff.tasks.is_empty() {
          post.post(|app| app.toast("The tasks match the config.", false));
          return Ok(None);
        }
      }
      let modal: Box<dyn Modal> = Box::new(ReloadModal::new(plan, diff));
      Ok(Some(modal))
    });
  }

  fn apply_reload(&mut self, runner: RunnerId, reloading: Plan) {
    let Some(link) = self.runner(runner).map(|r| r.link.clone()) else {
      return;
    };
    // Never the config's defaults in place of what the user chose.
    let plan = match serde_json::to_value(&reloading) {
      Ok(plan) => plan,
      Err(err) => {
        return self.toast(format!("Can't send the choices: {err}"), true);
      }
    };
    self.spawn(async move {
      let request = RpcRequest::Reload {
        apply: true,
        plan: Some(plan),
      };
      let result = link.ask::<ReloadResult>(request).await;
      let errors = result.map(|result| result.errors);
      move |app: &mut App| match errors.as_deref() {
        Ok([]) => app.toast("Reloaded the config.", false),
        Ok(errors @ [first, ..]) => app.toast(
          format!("Reloaded, but {} failed: {first}", errors.len()),
          true,
        ),
        Err(err) => app.toast(format!("{err:#}"), true),
      }
    });
  }

  /// What can be saved to the runner's dekit.yaml.
  pub(super) fn show_save(&mut self, runner: RunnerId) {
    let Some(runner) = self.runner(runner) else {
      return;
    };
    let project = runner.prefix(self.state.tab()).to_owned();
    if runner.link.runner().is_none() {
      return;
    }
    let (id, link) = (runner.id, runner.link.clone());
    let post = self.poster();
    self.spawn_modal(Some(id), async move {
      let request = RpcRequest::TasksSave { plan: None };
      let plan = link.ask::<SaveResult>(request).await?.plan;
      if plan.items.is_empty() {
        post.post(|app| app.toast("There is nothing to save.", false));
        return Ok(None);
      }
      let modal: Box<dyn Modal> = Box::new(SaveModal::new(plan, project));
      Ok(Some(modal))
    });
  }

  fn save(&mut self, runner: RunnerId, plan: SavePlan) {
    let Some(link) = self.runner(runner).map(|r| r.link.clone()) else {
      return;
    };
    self.spawn(async move {
      let result = async {
        let plan = Some(serde_json::to_value(plan)?);
        let request = RpcRequest::TasksSave { plan };
        anyhow::Ok(link.ask::<SaveResult>(request).await?.errors)
      }
      .await;
      move |app: &mut App| match result.as_deref() {
        Ok([]) => app.toast("Saved to dekit.yaml.", false),
        Ok([first, ..]) => {
          app.toast(format!("Saved, but taking it in failed: {first}"), true)
        }
        Err(err) => app.toast(format!("Not saved: {err:#}"), true),
      }
    });
  }

  /// Where a press, drag, and release on the task list go: a click picks
  /// the row, a drag moves what it started on.
  pub(super) fn sidebar_mouse(&mut self, mouse: &MouseEvent) {
    let (x, y) = (mouse.x as u16, mouse.y as u16);
    match mouse.kind {
      MouseEventKind::Down(MouseButton::Left) => {
        if let Some(&(_, id)) = self
          .state
          .config_hits
          .iter()
          .find(|(hit, _)| hit.contains(x, y))
        {
          return self.show_reload(id);
        }
        let row = self.state.tab().tasks.row_at(x, y);
        self.state.drag = row.and_then(|row| {
          let (path, _) = self.state.tab().tasks.row(row.index)?;
          Some(Drag {
            from: Arc::new(path.clone()),
            active: false,
            drop: None,
          })
        });
      }
      MouseEventKind::Drag(MouseButton::Left) => {
        let Some((from, was_active)) =
          self.state.drag.as_ref().map(|d| (d.from.clone(), d.active))
        else {
          return;
        };
        // Gone from the list meanwhile: nothing is dragged.
        let Some(from_row) = self.state.tab().tasks.row_of(&from) else {
          self.state.drag = None;
          return;
        };
        let area = self.state.tab().tasks.area();
        // At the top or bottom row the list scrolls under the pointer.
        if y <= area.y {
          self.state.tab_mut().tasks.scroll_by(-1);
        } else if y + 1 >= area.bottom() {
          self.state.tab_mut().tasks.scroll_by(1);
        }
        let row = self.row_near(y);
        let active = was_active || row != Some(from_row);
        // Off the list, letting go drops nothing.
        let drop = if active && (area.x..area.right()).contains(&x) {
          self.drop_at(x, row, &from)
        } else {
          None
        };
        if let Some(drag) = &mut self.state.drag {
          drag.active = active;
          drag.drop = drop;
        }
      }
      MouseEventKind::Up(MouseButton::Left) => {
        let Some(drag) = self.state.drag.take() else {
          return;
        };
        if !drag.active {
          // The row it is on now: the list can have changed since the press.
          if let Some(row) = self.state.tab().tasks.row_of(&drag.from) {
            self.state.tab_mut().tasks.click(row);
          }
          return;
        }
        if let Some(drop) = drag.drop {
          self.drop_on(&drag.from, drop);
        }
      }
      MouseEventKind::Down(MouseButton::Right) => {
        let row = self.state.tab().tasks.row_at(x, y);
        if let Some(row) = row {
          self.state.tab_mut().tasks.select_row(row.index);
        }
        self.show_task_menu(Some(Rect::new(x, y, 1, 1)), row.is_none());
      }
      MouseEventKind::ScrollDown => self.state.tab_mut().tasks.scroll_by(3),
      MouseEventKind::ScrollUp => self.state.tab_mut().tasks.scroll_by(-3),
      MouseEventKind::Down(MouseButton::Middle)
      | MouseEventKind::Up(_)
      | MouseEventKind::Drag(_)
      | MouseEventKind::Moved
      | MouseEventKind::ScrollLeft
      | MouseEventKind::ScrollRight => (),
    }
  }

  /// The row at a height, the first or last one past the ends.
  fn row_near(&mut self, y: u16) -> Option<usize> {
    let area = self.state.tab().tasks.area();
    let count = self.state.tab().tasks.row_count();
    if count == 0 || area.height == 0 {
      return None;
    }
    let x = area.x;
    match self
      .state
      .tab()
      .tasks
      .row_at(x, y.clamp(area.y, area.bottom() - 1))
    {
      Some(row) => Some(row.index),
      None => Some(count - 1),
    }
  }

  /// Where dropping at row `row` puts `from`, by where it is listed now:
  /// after the row when dragging down, before it when dragging up. An
  /// open group takes it first; further left goes out of groups. Never
  /// onto another runner, nor a runner's group anywhere.
  fn drop_at(
    &self,
    x: u16,
    row: Option<usize>,
    from: &TaskPath,
  ) -> Option<Drop> {
    let row = row?;
    let from_row = self.state.tab().tasks.row_of(from)?;
    let after_row = match row.cmp(&from_row) {
      std::cmp::Ordering::Greater => Some(row),
      std::cmp::Ordering::Less => row.checked_sub(1),
      std::cmp::Ordering::Equal => return None,
    };
    // The shallowest a drop goes: into its runner's group.
    let floor = usize::from(self.state.tab().all_projects());
    let drop = match after_row {
      None => Drop {
        parent: TaskPath::root(),
        after: None,
        row: None,
      },
      Some(after_row) => {
        let (path, node) = self.state.tab().tasks.row(after_row)?;
        match node {
          Node::Group(group) if !group.collapsed => Drop {
            parent: path.clone(),
            after: None,
            row: Some(after_row),
          },
          Node::Group(_) | Node::Task(_) => {
            let left = self.state.tab().tasks.area().x + PAD;
            let wanted = (x.saturating_sub(left) / INDENT) as usize;
            let depth = wanted.max(floor).min(path.depth().saturating_sub(1));
            Drop {
              parent: path.ancestor(depth),
              after: Some(path.ancestor(depth + 1)),
              row: Some(after_row),
            }
          }
        }
      }
    };
    // Not into itself, and not after itself.
    let inside = |p: &TaskPath| is_at_or_under(p.as_str(), from.as_str());
    if inside(&drop.parent) || drop.after.as_ref().is_some_and(inside) {
      return None;
    }
    // In the runner it is on, under its group.
    let (from_runner, from_rest) = self.runner_at(from.as_str())?;
    from_rest.as_ref()?;
    let (to_runner, _) = self.runner_at(drop.parent.as_str())?;
    if from_runner != to_runner || drop.parent.depth() < floor {
      return None;
    }
    Some(drop)
  }

  fn drop_on(&mut self, from: &TaskPath, drop: Drop) {
    let Some((runner, Some(remote_from))) = self.runner_at(from.as_str())
    else {
      return;
    };
    let remote = |path: &TaskPath| -> Option<TaskPath> {
      let (_, rest) = self.runner_at(path.as_str())?;
      TaskPath::new(rest?).ok()
    };
    let parent = remote(&drop.parent).unwrap_or_else(TaskPath::root);
    let from_path = match TaskPath::new(remote_from) {
      Ok(path) => path,
      Err(_) => return,
    };
    let to = from_path.with_parent(&parent);
    let place = match drop.after.as_ref().and_then(remote) {
      Some(after) => Place::After(after),
      None => Place::First,
    };
    self.issue_on(
      runner,
      Command::Move {
        target: Target::glob(from_path.as_str()),
        to: (to != from_path).then(|| Target::glob(to.as_str())),
        place,
      },
    );
  }
}

/// What a group row is called: a folder, or a group made by the paths
/// under it.
fn group_noun(group: &Group) -> &'static str {
  match group.folder {
    Some(_) => "folder",
    None => "group",
  }
}
