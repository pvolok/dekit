use std::borrow::Cow;

use unicode_width::UnicodeWidthStr;

use crate::config::config::Config;
use crate::console::action::{Action, RunnerTab};
use crate::console::app::{ConfigStatus, Runner};
use crate::console::keymap::{Keymap, KeymapGroup, keys_label};
use crate::console::state::{Scope, State, Toast};
use crate::console::task_tree::{Group, Node};
use crate::console::task_view::TaskView;
use crate::console::theme::{TaskListTheme, Theme};
use crate::console::widgets::wrap::wrap;
use crate::kernel::task::{ExitInfo, TaskKind, TaskState};
use crate::kernel::task_path::is_at_or_under;
use crate::term::{
  Grid, Progress, Rgb, grid::Rect, style::Style, unicode::str_width,
};

/// Blank cells between the border and each row.
pub(crate) const PAD: u16 = 1;
/// Indent per path level.
pub(crate) const INDENT: u16 = 2;

pub fn render_tasks(
  area: Rect,
  grid: &mut Grid,
  state: &mut State,
  runners: &[Runner],
  config: &Config,
  keymap: &Keymap,
  theme: &Theme,
) {
  let tab = state.tabs.current_mut();
  state.config_hits.clear();
  let mark = |runner: &Runner| {
    let (symbol, color) = match runner.status {
      ConfigStatus::Clean => return None,
      ConfigStatus::Changed => ("●", theme.block.key),
      ConfigStatus::Broken => ("×", theme.tasks.failed),
    };
    Some((runner.id, symbol, color))
  };
  let mut draw_mark =
    |grid: &mut Grid, hit: Rect, (id, symbol, color), bg: Rgb| {
      if hit.width == 0 || hit.height == 0 {
        return;
      }
      let hovered = state.hover.is_some_and(|(x, y)| hit.contains(x, y));
      let bg = if hovered { bg.blend(color, 64) } else { bg };
      let style = Style::default().bg(bg.into()).fg(color.into());
      grid.draw_text(hit, symbol, style);
      state.config_hits.push((hit, id));
    };
  let style = theme.block.panel(tab.scope == Scope::Tasks);
  let mut block = style.draw(grid, area);
  if tab.waiting.is_some() {
    block.title(" Connecting… ", style.title);
    let inner = block.inner();
    draw_toast(grid, inner, state.toast.as_ref(), theme);
    return;
  }
  let mut title_mark = None;
  if tab.all_projects() {
    block.title(&format!(" Projects ({}) ", runners.len()), style.title);
  } else {
    let title = &config.tui.sidebar.title;
    if let Some(mark) = runners
      .iter()
      .find(|r| Some(r.id) == tab.project())
      .and_then(mark)
    {
      // Keep the mark visible even with a long custom title.
      let mut line = area.inner((0, 1)).take_top(1);
      let width = str_width(title).saturating_add(2);
      let label = line.take_left(width.min(line.width.saturating_sub(2)));
      let hit = line.take_left(1);
      block.gap(label.width + hit.width).title(" ", style.title);
      title_mark = Some((label, hit, mark));
    } else {
      block.title(&format!(" {title} "), style.title);
    }
  }
  let focused = tab.focused(runners);
  if focused.is_some_and(|runner| runner.quitting) {
    block.title(" QUITTING ", style.alert);
  }
  let inner = block.inner();
  let title_width = inner.width - block.title_width();
  if let Some((label, hit, mark)) = title_mark {
    grid.fill_area(label, ' ', style.title);
    grid.draw_text(label.inner((0, 1)), &config.tui.sidebar.title, style.title);
    draw_mark(grid, hit, mark, theme.block.bg);
  }
  let accent = Style::default()
    .bg(theme.block.bg.into())
    .fg(theme.block.border_focused.into());

  let dragging = state
    .drag
    .as_ref()
    .filter(|drag| drag.active)
    .map(|drag| (drag.from.clone(), drag.drop.clone()));
  if let Some((_, Some(drop))) = &dragging
    && drop.row.is_none()
  {
    // The top of the list: a line on the border above it, after the
    // title.
    let mut line = Rect::new(inner.x, area.y, inner.width, 1);
    line.take_left(title_width + 1);
    grid.fill_area(line, '━', accent);
  }
  let all_projects = tab.all_projects();
  let no_project = focused.is_none();
  let tasks = &mut tab.tasks;
  for list_row in tasks.rows(inner) {
    let Some((path, node)) = tasks.row(list_row.index) else {
      continue;
    };
    let project = all_projects && path.depth() == 1;
    let hovered = state
      .hover
      .is_some_and(|(x, y)| list_row.area.contains(x, y));
    let bg = if list_row.selected {
      theme.block.selected_bg
    } else if hovered && dragging.is_none() {
      theme.block.bg.blend(theme.block.text, 14)
    } else {
      theme.block.bg
    };
    let carried = dragging
      .as_ref()
      .is_some_and(|(from, _)| is_at_or_under(path.as_str(), from.as_str()));
    let paint = |color: Rgb| {
      let color = if carried { color.blend(bg, 140) } else { color };
      Style::default().bg(bg.into()).fg(color.into())
    };
    let (status_text, status_color) = match node {
      Node::Task(task) => task_status(task, &theme.tasks),
      Node::Group(group) => group_status(group, &theme.tasks),
    };

    grid.fill_area(list_row.area, ' ', paint(theme.block.text));
    let depth = path.depth().saturating_sub(1) as u16;
    let left = PAD + INDENT.saturating_mul(depth);
    let mut area = list_row.area.inner((0, 0, 0, left));
    // A project's row, when every project is shown: its name in color,
    // bold while it is open, and a rule to the count: `web ───── 2/3`.
    if project {
      grid.fill_area(area, '─', paint(theme.tasks.mark));
    }
    let status = area.take_right(status_text.width() as u16);
    grid.draw_text(status, &status_text, paint(status_color));
    if let Node::Task(task) = node
      && let Some(progress) = task.progress
    {
      let (label, color) = progress_label(progress, &theme.tasks);
      let mut cell = area.take_right(label.len() as u16 + 1);
      cell.take_left(1);
      grid.draw_text(cell, &label, paint(color));
    }

    let mut text = paint(if project {
      theme.block.header_project
    } else {
      theme.block.text
    });
    if project
      && let Node::Group(group) = node
      && (!group.collapsed || group.is_empty())
    {
      text = text.set_bold(true);
    }
    // Groups end like directories: `web/` open, `web/…` closed over what
    // is in it.
    let (name, suffix) = match node {
      Node::Group(_) if project => (path.name(), ""),
      // A label equal to the path would repeat the groups above.
      Node::Task(task) => match &task.label {
        Some(label) if label != path.as_str() => (label.as_str(), ""),
        Some(_) | None => (path.name(), ""),
      },
      Node::Group(group) if group.collapsed && !group.is_empty() => {
        (path.name(), "/…")
      }
      Node::Group(_) => (path.name(), "/"),
    };
    let project_mark = if project {
      runners.iter().find(|r| r.name == name).and_then(mark)
    } else {
      None
    };
    // A config task with settings changed here.
    let edited = matches!(node, Node::Task(task) if task.changed_here());
    // A task (or a collapsed group holding one) that signalled while unseen.
    let attention = match node {
      Node::Task(task) => task.attention,
      Node::Group(group) => group.collapsed && group.attention > 0,
    };
    if attention {
      text = text.set_bold(true);
    }
    let edited_w = if edited || project_mark.is_some() {
      2
    } else {
      0
    };
    let attention_w = if attention { 2 } else { 0 };
    let trail_w = if project { 1 } else { 0 };
    let mut name_area = area.take_left(
      (name.width() + suffix.width()) as u16 + edited_w + attention_w + trail_w,
    );
    let trail_area = name_area.take_right(trail_w);
    let attention_area = name_area.take_right(attention_w);
    let mut edited_area = name_area.take_right(edited_w);
    let suffix_area = name_area.take_right(suffix.width() as u16);
    if name.width() > name_area.width as usize {
      grid.draw_text(name_area.take_right(1), "…", text);
    }
    grid.draw_text(name_area, name, text);
    grid.draw_text(suffix_area, suffix, paint(theme.tasks.mark));
    if let Some(mark) = project_mark {
      let hit = edited_area.take_right(1);
      grid.fill_area(edited_area, ' ', text);
      draw_mark(grid, hit, mark, bg);
    } else if edited {
      let mut dot = edited_area;
      dot.take_left(1);
      grid.draw_text(dot, "•", paint(theme.block.key));
    }
    if attention {
      let mut mark = attention_area;
      mark.take_left(1);
      grid.draw_text(mark, "!", paint(theme.tasks.attention).set_bold(true));
    }
    if project {
      grid.draw_text(trail_area, " ", paint(theme.tasks.mark));
    }

    if let Some((_, Some(drop))) = &dragging
      && drop.row == Some(list_row.index)
    {
      let left = PAD + INDENT.saturating_mul(drop.parent.depth() as u16);
      let line = list_row.area.inner((0, 0, 0, left));
      let color = theme.block.border_focused;
      grid.map_styles(line, |style| {
        style.set_underlined(true).ul_color(color.into())
      });
    }
  }

  draw_toast(grid, inner, state.toast.as_ref(), theme);

  if tasks.row_count() == 0 && inner.height > 2 {
    let mut hint = inner.inner((1, PAD));
    let dim = style.dim;
    if no_project {
      let none = match all_projects {
        true => "No projects are running.",
        false => "No project is open.",
      };
      grid.draw_text(hint.take_top(1), none, dim);
      let switch = Action::ShowRunnerSelect {
        tab: RunnerTab::Switch,
      };
      let line = match keymap.keys(KeymapGroup::Tasks, &switch) {
        Some(keys) => format!("Press {} to open one.", keys_label(&keys)),
        None => "Right-click to open one.".to_string(),
      };
      grid.draw_text(hint.take_top(1), &line, dim);
      return;
    }
    grid.draw_text(hint.take_top(1), "No tasks yet.", dim);
    match keymap.keys(KeymapGroup::Tasks, &Action::ShowAddTask) {
      Some(keys) => {
        let line = format!("Press {} to add one,", keys_label(&keys));
        grid.draw_text(hint.take_top(1), &line, dim);
        grid.draw_text(hint.take_top(1), "or right-click here.", dim);
      }
      None => {
        grid.draw_text(hint.take_top(1), "Right-click here to add", dim);
        grid.draw_text(hint.take_top(1), "one.", dim);
      }
    }
  }
}

/// At the bottom of the list, as many rows as it takes.
fn draw_toast(
  grid: &mut Grid,
  inner: Rect,
  toast: Option<&Toast>,
  theme: &Theme,
) {
  let Some(toast) = toast else {
    return;
  };
  let lines = wrap(&toast.text, inner.width.saturating_sub(2));
  let height = (lines.len() as u16).min(inner.height);
  let area = Rect {
    y: inner.bottom().saturating_sub(height),
    height,
    ..inner
  };
  let (fg, bg) = if toast.error {
    (theme.block.alert, theme.block.alert_bg)
  } else {
    (theme.block.text, theme.block.selected_bg)
  };
  let style = Style::default().bg(bg.into()).fg(fg.into());
  grid.fill_area(area, ' ', style);
  for (row, line) in area.inner((0, 1)).rows().zip(&lines) {
    grid.draw_text(row, line, style);
  }
}

/// Formats OSC 9;4 progress as `x%` (`0%` when the value is unknown)
/// with its theme color.
pub(crate) fn progress_label(
  progress: Progress,
  theme: &TaskListTheme,
) -> (String, Rgb) {
  match progress {
    Progress::Normal(v) => (format!("{v}%"), theme.done),
    Progress::Error(Some(v)) => (format!("{v}%"), theme.failed),
    Progress::Error(None) => ("0%".to_string(), theme.failed),
    Progress::Indeterminate => ("0%".to_string(), theme.done),
    Progress::Paused(Some(v)) => (format!("{v}%"), theme.pending),
    Progress::Paused(None) => ("0%".to_string(), theme.pending),
  }
}

fn task_status(
  task: &TaskView,
  theme: &TaskListTheme,
) -> (Cow<'static, str>, Rgb) {
  match (task.kind, task.status) {
    (TaskKind::Service, TaskState::Ready) => {
      return (Cow::from(" UP "), theme.up);
    }
    (TaskKind::Job, TaskState::Running) => {
      return (Cow::from(" RUNNING "), theme.pending);
    }
    (_, TaskState::Starting | TaskState::Running | TaskState::Ready) => {
      return (Cow::from(" STARTING "), theme.pending);
    }
    (_, TaskState::Stopping) => {
      return (Cow::from(" STOPPING "), theme.pending);
    }
    // Waiting out the restart delay after a run that did not fail.
    (_, TaskState::Backoff(_)) if !task.failed() => {
      return (Cow::from(" RESTARTING "), theme.pending);
    }
    (_, TaskState::Idle) if task.blocked() => {
      return (Cow::from(" BLOCKED "), theme.failed);
    }
    // Started, and its deps will get ready by themselves.
    (_, TaskState::Idle) if task.wanted => {
      return (Cow::from(" WAITING "), theme.pending);
    }
    (
      _,
      TaskState::Idle
      | TaskState::Backoff(_)
      | TaskState::Done(_)
      | TaskState::Exited(_),
    ) => (),
  }
  let Some(info) = task.exit() else {
    return (Cow::from(" DOWN "), theme.down);
  };
  let color = if info.success() {
    theme.done
  } else {
    theme.failed
  };
  // A service is down however it ended; a job that didn't succeed failed.
  let ended = match task.kind {
    TaskKind::Service => "DOWN",
    TaskKind::Job => "FAILED",
  };
  let text = match (task.kind, info) {
    (
      _,
      ExitInfo {
        ready_timeout: true,
        ..
      },
    ) => Cow::from(" NOT READY "),
    (TaskKind::Job, ExitInfo { code: Some(0), .. }) => Cow::from(" DONE "),
    (TaskKind::Service, ExitInfo { code: Some(0), .. }) => Cow::from(" DOWN "),
    (
      _,
      ExitInfo {
        code: Some(code), ..
      },
    ) => Cow::from(format!(" {ended} ({code}) ")),
    (
      _,
      ExitInfo {
        signal: Some(signal),
        ..
      },
    ) => Cow::from(format!(" {ended} (signal {signal}) ")),
    // It could not run at all: its screen says why.
    (_, ExitInfo { .. }) => Cow::from(" FAILED "),
  };
  (text, color)
}

/// How many tasks under a group are ready, in the color of its most
/// pressing task: failed, then on its way, then all ready.
fn group_status(
  group: &Group,
  theme: &TaskListTheme,
) -> (Cow<'static, str>, Rgb) {
  let color = if group.failed > 0 {
    theme.failed
  } else if group.pending > 0 {
    theme.pending
  } else if !group.is_empty() && group.ready == group.len() {
    theme.up
  } else {
    theme.down
  };
  (
    Cow::from(format!(" {}/{} ", group.ready, group.len())),
    color,
  )
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use super::*;
  use crate::console::app::RunnerId;
  use crate::kernel::{task::TaskId, task_path::TaskPath};

  fn status(
    kind: TaskKind,
    status: TaskState,
    (wanted, live): (bool, bool),
  ) -> (String, Rgb) {
    let task = TaskView {
      path: Arc::new(TaskPath::new("api").unwrap()),
      data: Arc::new(crate::console::task_view::TaskData {
        id: TaskId(1),
        runner: RunnerId(1),
        remote: TaskId(1),
        label: None,
        kind,
        status,
        wanted,
        live,
        spec: None,
        changes: None,
        base: None,
        origin: None,
        moved: false,
        attention: false,
        progress: None,
      }),
    };
    let (text, color) = task_status(&task, &Theme::dark().tasks);
    (text.trim().to_string(), color)
  }

  fn label(kind: TaskKind, state: TaskState) -> String {
    status(kind, state, (false, false)).0
  }

  /// A service is UP once its ready check passes, not when it spawns;
  /// a job is RUNNING until it is DONE.
  #[test]
  fn labels_a_task_by_how_far_its_run_got() {
    use TaskKind::{Job, Service};
    assert_eq!(label(Service, TaskState::Starting), "STARTING");
    assert_eq!(label(Service, TaskState::Running), "STARTING");
    assert_eq!(label(Service, TaskState::Ready), "UP");
    assert_eq!(label(Job, TaskState::Starting), "STARTING");
    assert_eq!(label(Job, TaskState::Running), "RUNNING");
    assert_eq!(label(Job, TaskState::Done(ExitInfo::code(0))), "DONE");
    assert_eq!(label(Service, TaskState::Stopping), "STOPPING");
    assert_eq!(label(Service, TaskState::Idle), "DOWN");
    let exited = |code| TaskState::Exited(ExitInfo::code(code));
    assert_eq!(label(Service, exited(1)), "DOWN (1)");
    assert_eq!(label(Service, exited(0)), "DOWN");
    assert_eq!(label(Job, exited(1)), "FAILED (1)");
  }

  /// Killed by a signal, or not run at all, is a failure, as the runner
  /// takes it when it decides on a restart.
  #[test]
  fn shows_a_run_that_did_not_exit_as_failed() {
    use TaskKind::{Job, Service};
    let failed = Theme::dark().tasks.failed;
    let off = (false, false);
    let killed = TaskState::Exited(ExitInfo::signal(11));
    let down = ("DOWN (signal 11)".to_string(), failed);
    assert_eq!(status(Service, killed, off), down);
    let failed_job = ("FAILED (signal 11)".to_string(), failed);
    assert_eq!(status(Job, killed, off), failed_job);
    let not_run = TaskState::Exited(ExitInfo::error());
    assert_eq!(
      status(Service, not_run, off),
      ("FAILED".to_string(), failed)
    );
    let backoff = TaskState::Backoff(ExitInfo::signal(9));
    assert_eq!(status(Service, backoff, (true, true)).0, "DOWN (signal 9)");
  }

  /// A task coming back by itself after a clean exit is on its way; one
  /// that failed shows how.
  #[test]
  fn labels_a_backoff_by_how_the_run_ended() {
    use TaskKind::{Job, Service};
    let theme = Theme::dark().tasks;
    let backoff = |code| TaskState::Backoff(ExitInfo::code(code));
    let restarting = ("RESTARTING".to_string(), theme.pending);
    assert_eq!(status(Service, backoff(0), (true, true)), restarting);
    let failed = status(Service, backoff(1), (true, true));
    assert_eq!(failed, ("DOWN (1)".to_string(), theme.failed));
    assert_eq!(status(Job, backoff(2), (true, true)).0, "FAILED (2)");
  }

  /// A running job is on its way, as a starting task is.
  #[test]
  fn colors_a_running_job_as_pending() {
    let theme = Theme::dark().tasks;
    let running = status(TaskKind::Job, TaskState::Running, (false, false));
    assert_eq!(running.1, theme.pending);
  }

  /// Idle and wanted: started, and waiting for its deps to get ready,
  /// or blocked by one that won't get ready by itself.
  #[test]
  fn an_idle_wanted_task_is_waiting_or_blocked() {
    use TaskKind::{Job, Service};
    let theme = Theme::dark().tasks;
    let waiting = ("WAITING".to_string(), theme.pending);
    let blocked = ("BLOCKED".to_string(), theme.failed);
    assert_eq!(status(Service, TaskState::Idle, (true, true)), waiting);
    assert_eq!(status(Job, TaskState::Idle, (true, true)), waiting);
    assert_eq!(status(Service, TaskState::Idle, (true, false)), blocked);
    let exited = TaskState::Exited(ExitInfo::code(1));
    assert_eq!(status(Service, exited, (true, false)).0, "DOWN (1)");
  }

  #[test]
  fn attention_shows_on_task_and_collapsed_group() {
    use crate::console::{
      keymap::Keymap,
      state::{Scope, State},
      task_tree::TaskTree,
    };
    use crate::term::common::Size;

    let mut tree = TaskTree::new();
    tree.add(
      TaskView {
        path: Arc::new(TaskPath::new("web/api").unwrap()),
        data: Arc::new(crate::console::task_view::TaskData {
          id: TaskId(1),
          runner: RunnerId(1),
          remote: TaskId(1),
          label: None,
          kind: TaskKind::Service,
          status: TaskState::Ready,
          wanted: true,
          live: true,
          spec: None,
          changes: None,
          base: None,
          origin: None,
          moved: false,
          attention: false,
          progress: None,
        }),
      },
      None,
    );
    tree.update(TaskId(1), |task| task.attention = true);

    let config = Config::make_default();
    let keymap = Keymap::default();
    let theme = Theme::dark();
    let mut state = State {
      tabs: {
        let mut tabs = crate::console::tabs::Tabs::new(
          crate::console::tabs::Listing::One(RunnerId(1)),
        );
        tabs.current_mut().tasks = tree;
        tabs.current_mut().scope = Scope::Tasks;
        tabs
      },
      hide_keymap_window: true,
      pending: Default::default(),
      header: Default::default(),
      hover: None,
      toast: None,
      config_hits: Vec::new(),
      drag: None,
      copy: false,
      copied: None,
    };

    let render = |state: &mut State| {
      let mut grid = Grid::new(
        Size {
          width: 30,
          height: 6,
        },
        0,
      );
      render_tasks(
        grid.area(),
        &mut grid,
        state,
        &[],
        &config,
        &keymap,
        &theme,
      );
      let frame = crate::term::Frame::of_grid(&grid);
      (0..frame.size.height)
        .map(|row| frame.row_text(row, 0, frame.size.width))
        .collect::<Vec<_>>()
        .join("\n")
    };

    // Expanded: child shows `!`, expanded parent group does not.
    let expanded = render(&mut state);
    assert!(expanded.contains("api !"), "{expanded}");
    assert!(!expanded.contains("web/ !"), "{expanded}");

    // Collapsed: parent group rolls up `!`.
    state
      .tab_mut()
      .tasks
      .fold(crate::console::action::FoldOp::Close, Some("web"));
    let collapsed = render(&mut state);
    assert!(collapsed.contains("web/… !"), "{collapsed}");

    // Clearing attention removes the indicator from the group too.
    state
      .tab_mut()
      .tasks
      .update(TaskId(1), |task| task.attention = false);
    let cleared = render(&mut state);
    assert!(!cleared.contains('!'), "{cleared}");
  }

  #[test]
  fn progress_shows_left_of_status_without_blinking() {
    use crate::console::{
      keymap::Keymap,
      state::{Scope, State},
      task_tree::TaskTree,
    };
    use crate::term::common::Size;
    use crate::term::grid::Pos;

    let mut tree = TaskTree::new();
    tree.add(
      TaskView {
        path: Arc::new(TaskPath::new("api").unwrap()),
        data: Arc::new(crate::console::task_view::TaskData {
          id: TaskId(1),
          runner: RunnerId(1),
          remote: TaskId(1),
          label: None,
          kind: TaskKind::Service,
          status: TaskState::Ready,
          wanted: true,
          live: true,
          spec: None,
          changes: None,
          base: None,
          origin: None,
          moved: false,
          attention: false,
          progress: Some(Progress::Normal(42)),
        }),
      },
      None,
    );

    let config = Config::make_default();
    let keymap = Keymap::default();
    let theme = Theme::dark();
    let mut state = State {
      tabs: {
        let mut tabs = crate::console::tabs::Tabs::new(
          crate::console::tabs::Listing::One(RunnerId(1)),
        );
        tabs.current_mut().tasks = tree;
        tabs.current_mut().scope = Scope::Tasks;
        tabs
      },
      hide_keymap_window: true,
      pending: Default::default(),
      header: Default::default(),
      hover: None,
      toast: None,
      config_hits: Vec::new(),
      drag: None,
      copy: false,
      copied: None,
    };

    let mut grid = Grid::new(
      Size {
        width: 30,
        height: 5,
      },
      0,
    );
    render_tasks(
      grid.area(),
      &mut grid,
      &mut state,
      &[],
      &config,
      &keymap,
      &theme,
    );
    let row = grid.row_text(1);
    assert!(row.contains("42% UP"), "{row}");
    let col = row[..row.find("42%").unwrap()].chars().count() as u16;
    assert!(!grid.style_at(Pos { row: 1, col }).unwrap().blink());

    // Indeterminate renders `0%` left of `UP` without blinking.
    state.tab_mut().tasks.update(TaskId(1), |task| {
      task.progress = Some(Progress::Indeterminate)
    });
    let mut grid = Grid::new(
      Size {
        width: 30,
        height: 5,
      },
      0,
    );
    render_tasks(
      grid.area(),
      &mut grid,
      &mut state,
      &[],
      &config,
      &keymap,
      &theme,
    );
    let row = grid.row_text(1);
    assert!(row.contains("0% UP"), "{row}");
    let col = row[..row.find("0%").unwrap()].chars().count() as u16;
    assert!(!grid.style_at(Pos { row: 1, col }).unwrap().blink());
  }
}
