//! The config changes dialog: what the config on disk would change, one
//! row per task, each taken or left; under it what was changed here, which
//! the config does not have; and the changes of the selected row.

use unicode_width::UnicodeWidthStr;

use crate::console::{
  keymap::Keymap,
  theme::{BlockStyle, Theme},
  widgets::{
    border::{draw_hints, draw_on_border, top_hints_row},
    list::{ListState, paint_row},
  },
};
use crate::reload::{Change, ChangeKind, Plan, Reason};
use crate::spec::{hide_env, show_value};
use crate::tasks_diff::{DiffKind, TaskDiff, TasksDiff};
use crate::term::{
  Grid,
  grid::Rect,
  key::{Key, KeyCode, KeyMods},
  mouse::MouseEvent,
};

use super::modal::{Modal, ModalResult};

/// Rows of the pane under the list.
const DETAIL: u16 = 8;

pub struct ReloadModal {
  plan: Plan,
  /// What the tasks have otherwise than the config, whole.
  diff: TasksDiff,
  /// The rows of it, after the plan's: one removed here is offered back
  /// by the plan already.
  here: Vec<TaskDiff>,
  /// Show the values of variables.
  show_env: bool,
  list: ListState,
}

/// How a row reads: `[x] ~ path  what  (note)`.
struct Row {
  /// None for one that is not to take.
  taken: Option<bool>,
  /// What taking it does, as a diff marks it.
  mark: &'static str,
  path: String,
  what: String,
  /// Why it is not taken unless asked.
  note: Option<String>,
}

impl ReloadModal {
  pub fn new(plan: Plan, diff: TasksDiff) -> Self {
    let offered = |task: &&TaskDiff| {
      let mut changes = plan.changes.iter();
      task.kind == DiffKind::Removed
        && changes.any(|change| change.path == task.path)
    };
    let here = diff.tasks.iter().filter(|task| !offered(task));
    let here: Vec<TaskDiff> = here.cloned().collect();
    let mut list = ListState::new(1);
    list.reset(plan.len() + here.len());
    ReloadModal {
      plan,
      diff,
      here,
      show_env: false,
      list,
    }
  }

  /// What was changed here, if the row is of that.
  fn here(&self, index: usize) -> Option<&TaskDiff> {
    self.here.get(index.checked_sub(self.plan.len())?)
  }

  fn row(&self, index: usize) -> Row {
    if let Some(task) = self.here(index) {
      let keys = task.keys.iter().map(|key| key.key.as_str());
      return Row {
        taken: None,
        mark: task.kind.mark(),
        path: task.path.clone(),
        what: match task.kind {
          DiffKind::Changed => {
            format!("{}  (set here)", keys.collect::<Vec<_>>().join(", "))
          }
          DiffKind::Removed => "removed here".to_string(),
          DiffKind::Added => "added here".to_string(),
        },
        note: None,
      };
    }
    let Some(change) = self.plan.changes.get(index) else {
      let order = self.plan.order.as_ref().expect("the last row");
      return Row {
        taken: Some(order.apply),
        mark: "↕",
        path: "order".to_string(),
        what: "the config reordered its tasks".to_string(),
        note: order.conflict.then(|| "reordered here too".to_string()),
      };
    };
    let what = match change.kind {
      ChangeKind::Added => "new in the config".to_string(),
      ChangeKind::Removed => "gone from the config".to_string(),
      ChangeKind::RemovedHere => "removed here; add it back".to_string(),
      ChangeKind::Written => "in the config now".to_string(),
      ChangeKind::Changed => {
        let keys = change.fields.iter().map(|field| field.key.as_str());
        keys.collect::<Vec<_>>().join(", ")
      }
    };
    Row {
      taken: Some(change.apply),
      mark: change.kind.mark(),
      path: change.path.clone(),
      what,
      note: change.reason.as_ref().map(Reason::text),
    }
  }

  fn toggle(&mut self, index: usize) {
    if let Some(change) = self.plan.changes.get(index) {
      self.plan.set_apply(index, !change.apply);
    } else if self.here(index).is_none()
      && let Some(order) = &mut self.plan.order
    {
      order.apply = !order.apply;
    }
  }

  fn has_env(&self) -> bool {
    let fields = self.plan.changes.iter().flat_map(|c| &c.fields);
    let here = self.here.iter().flat_map(|task| &task.keys);
    let mut keys = fields.map(|f| &f.key).chain(here.map(|key| &key.key));
    keys.any(|key| key.starts_with("env."))
  }

  /// Each setting changed here: the config's value, then the task's.
  fn draw_here(
    &self,
    task: &TaskDiff,
    grid: &mut Grid,
    mut area: Rect,
    style: BlockStyle,
  ) {
    let task = match self.show_env {
      true => task.clone(),
      false => task.clone().hidden(),
    };
    let key_w = task.keys.iter().map(|key| key.key.width()).max();
    let key_w = key_w.unwrap_or(0).min(24) as u16;
    let fit = match area.height as usize {
      rows if task.keys.len() > rows => rows.saturating_sub(1),
      _ => task.keys.len(),
    };
    for key in &task.keys[..fit] {
      let mut row = area.take_top(1);
      grid.draw_text(row.take_left(key_w), &key.key, style.key);
      row.take_left(2);
      grid.draw_text(row, &task.value_text(key), style.text);
    }
    if fit < task.keys.len() {
      let more = format!(
        "{} more; `dekit tasks-diff` shows all",
        task.keys.len() - fit
      );
      grid.draw_text(area, &more, style.dim);
    }
  }

  /// Each field the config changed, as it was and is there; or what
  /// taking the change does.
  fn draw_detail(
    &self,
    change: &Change,
    grid: &mut Grid,
    area: Rect,
    style: BlockStyle,
  ) {
    let mut rows = area.rows();
    let what = match change.kind {
      ChangeKind::Added => Some("Added idle; `up` starts it if it autostarts."),
      ChangeKind::Removed => Some("Removed; a running one is stopped first."),
      ChangeKind::RemovedHere => Some("Added back, idle."),
      ChangeKind::Written => {
        Some("A config task from now on; what was set here stays.")
      }
      ChangeKind::Changed => None,
    };
    if let Some(what) = what
      && let Some(row) = rows.next()
    {
      grid.draw_text(row, what, style.dim);
    }
    let keys = change.fields.iter().map(|field| field.key.width());
    let key_w = keys.max().unwrap_or(0).min(18) as u16;
    for field in &change.fields {
      let mut field = field.clone();
      if !self.show_env {
        hide_env(&field.key, &mut field.was);
        hide_env(&field.key, &mut field.config);
      }
      let (Some(mut was), Some(mut now)) = (rows.next(), rows.next()) else {
        break;
      };
      grid.draw_text(was.take_left(key_w), &field.key, style.key);
      now.take_left(key_w + 2);
      was.take_left(2);
      grid.draw_text(was.take_left(5), "was", style.dim);
      grid.draw_text(now.take_left(5), "now", style.dim);
      grid.draw_text(was, &show_value(field.was.as_ref()), style.text);
      let text = show_value(field.config.as_ref());
      let shown = grid.draw_text(now, &text, style.text);
      if field.kept {
        now.take_left(shown.width + 2);
        grid.draw_text(now, "(set here: yours stays)", style.dim);
      }
    }
  }
}

impl Modal for ReloadModal {
  fn handle_key(&mut self, key: &Key) -> ModalResult {
    match (key.code, key.mods) {
      (KeyCode::Esc, KeyMods::NONE) => return ModalResult::Close,
      (KeyCode::Enter, KeyMods::NONE) if self.plan.len() == 0 => {
        return ModalResult::Close;
      }
      (KeyCode::Char('y'), KeyMods::NONE) if !self.diff.tasks.is_empty() => {
        return ModalResult::Copy {
          text: self.diff.for_agent(),
          toast: "Copied for an agent, with the values of variables.",
        };
      }
      (KeyCode::Enter, KeyMods::NONE) => {
        return ModalResult::ApplyReload(Box::new(self.plan.clone()));
      }
      (KeyCode::Char('a'), KeyMods::NONE) => self.plan.toggle_all(),
      (KeyCode::Char('e'), KeyMods::NONE) => self.show_env = !self.show_env,
      (KeyCode::Char(' '), KeyMods::NONE) => {
        if let Some(index) = self.list.selected() {
          self.toggle(index);
        }
      }
      _ => {
        self.list.handle_vi_key(key);
      }
    }
    ModalResult::Keep
  }

  fn handle_mouse(&mut self, mouse: &MouseEvent) -> ModalResult {
    if let Some(index) = self.list.handle_mouse(mouse)
      && let Some(row) = self.list.row_area(index)
      // The box at the row's start takes or leaves it.
      && (mouse.x as u16) < row.x + 4
    {
      self.toggle(index);
    }
    ModalResult::Keep
  }

  fn size(&self, frame: Rect) -> (u16, u16) {
    let rows = ((self.plan.len() + self.here.len()) as u16).min(12);
    let height = 2 + rows + 1 + DETAIL;
    (84.min(frame.width), height.min(frame.height))
  }

  fn render(&mut self, grid: &mut Grid, _keymap: &Keymap, theme: &Theme) {
    let area = self.area(grid.area());
    let style = theme.block.modal();
    let mut block = style.draw(grid, area);
    block.title(" Config changes ", style.title);
    let inner = block.inner().inner((0, 1));
    let (config, here) = change_counts(&self.plan, &self.diff);
    let summary = format!("{config} in the config, {here} here");
    let mut top = top_hints_row(area);
    let pieces = [(summary.as_str(), style.dim)];
    draw_on_border(grid, &mut top, &pieces, style.border);

    let mut detail = inner;
    let list_area = detail.take_top(inner.height.saturating_sub(DETAIL + 1));
    let rows: Vec<Row> = (0..self.plan.len() + self.here.len())
      .map(|index| self.row(index))
      .collect();
    let path_w = rows.iter().map(|row| row.path.width()).max().unwrap_or(0);
    let path_w = path_w.clamp(6, 28) as u16;
    for list_row in self.list.rows(list_area) {
      let row = &rows[list_row.index];
      let style =
        paint_row(grid, list_row.area, list_row.selected, style, &theme.block);
      let mut rest = list_row.area;
      let check = match row.taken {
        Some(true) => "[x]",
        Some(false) => "[ ]",
        None => "",
      };
      grid.draw_text(rest.take_left(4), check, style.key);
      grid.draw_text(rest.take_left(2), row.mark, style.key);
      grid.draw_text(rest.take_left(path_w), &row.path, style.text);
      rest.take_left(2);
      let shown = grid.draw_text(rest, &row.what, style.dim);
      rest.take_left(shown.width);
      if let Some(note) = &row.note {
        rest.take_left(2);
        grid.draw_text(rest, &format!("({note})"), style.error);
      }
    }
    let sep = detail.take_top(1);
    grid.separator(area, sep.y, style.border);
    let selected = self.list.selected();
    if let Some(change) = selected.and_then(|i| self.plan.changes.get(i)) {
      self.draw_detail(change, grid, detail, style);
    } else if let Some(task) = selected.and_then(|i| self.here(i)) {
      self.draw_here(task, grid, detail, style);
    }

    let mut hints = Vec::new();
    if self.plan.len() > 0 {
      hints.extend([("<Space>", "take/leave"), ("a", "all")]);
    }
    if self.has_env() {
      let env = if self.show_env {
        "hide env"
      } else {
        "show env"
      };
      hints.push(("e", env));
    }
    if !self.diff.tasks.is_empty() {
      hints.push(("y", "copy for agent"));
    }
    if self.plan.len() > 0 {
      hints.push(("<CR>", "apply"));
    }
    hints.push(("<Esc>", "close"));
    draw_hints(grid, area, &hints, &style);
  }
}

/// How many changes there are to tell of: in the config, and here. A task
/// removed here is of the second, though a reload offers it back.
pub fn change_counts(plan: &Plan, diff: &TasksDiff) -> (usize, usize) {
  let back = plan.changes.iter();
  let back = back.filter(|c| c.kind == ChangeKind::RemovedHere).count();
  (plan.len() - back, diff.tasks.len())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::term::Size;

  fn drawn(modal: &mut ReloadModal) -> String {
    let size = Size {
      width: 90,
      height: 24,
    };
    let mut grid = Grid::new(size, 0);
    modal.render(&mut grid, &Keymap::default(), &Theme::dark());
    (0..24)
      .map(|row| grid.row_text(row) + "\n")
      .collect::<String>()
  }

  #[test]
  fn values_of_variables_show_once_asked_for() {
    let plan = serde_json::json!({"changes": [{
      "kind": "changed", "path": "api", "apply": true, "fields": [
        {"key": "env.TOKEN", "was": "old-token", "config": "new-token"},
        {"key": "cwd", "was": null, "config": "/srv", "kept": true},
      ],
    }]});
    let mut modal = ReloadModal::new(
      serde_json::from_value(plan).unwrap(),
      TasksDiff::default(),
    );
    let text = drawn(&mut modal);
    assert!(
      text.contains("env.TOKEN") && text.contains("••••"),
      "{text}"
    );
    assert!(!text.contains("-token"), "{text}");
    assert!(text.contains("/srv  (set here: yours stays)"), "{text}");
    modal.handle_key(&Key::new(KeyCode::Char('e'), KeyMods::NONE));
    let text = drawn(&mut modal);
    assert!(text.contains("old-token") && text.contains("new-token"));
  }

  /// What was changed here is listed beside what the config changed, and
  /// is not to take; a task removed here comes once, to take back.
  #[test]
  fn lists_what_was_changed_here() {
    let plan = serde_json::json!({"changes": [
      {"kind": "changed", "path": "db", "apply": true, "fields": [
        {"key": "cmd", "was": ["pg"], "config": ["pg", "-v"]},
      ]},
      {"kind": "removed-here", "path": "old", "apply": false},
    ]});
    let diff = serde_json::json!({"tasks": [
      {"kind": "changed", "path": "api", "file": "dekit.yaml", "keys": [
        {"key": "cmd", "config": ["api"], "here": ["api", "-v"]},
        {"key": "env.TOKEN", "config": "theirs", "here": "mine"},
      ]},
      {"kind": "removed", "path": "old", "file": "dekit.yaml"},
      {"kind": "added", "path": "lint", "keys": [
        {"key": "cmd", "here": ["lint"]},
      ]},
    ]});
    let plan: Plan = serde_json::from_value(plan).unwrap();
    let diff: TasksDiff = serde_json::from_value(diff).unwrap();
    assert_eq!(change_counts(&plan, &diff), (1, 3));
    let mut modal = ReloadModal::new(plan, diff);
    let text = drawn(&mut modal);
    assert!(
      text.contains("~ api     cmd, env.TOKEN  (set here)"),
      "{text}"
    );
    assert!(text.contains("+ lint    added here"), "{text}");
    assert_eq!(text.matches(" old ").count(), 1, "{text}");

    let key = |code| Key::new(KeyCode::Char(code), KeyMods::NONE);
    modal.handle_key(&key('j'));
    modal.handle_key(&key('j'));
    let text = drawn(&mut modal);
    assert!(text.contains("cmd        [api] → [api, -v]"), "{text}");
    assert!(text.contains("env.TOKEN  changed (hidden)"), "{text}");
    modal.handle_key(&key(' '));
    modal.handle_key(&key('e'));
    let text = drawn(&mut modal);
    assert!(text.contains("env.TOKEN  theirs → mine"), "{text}");
    assert!(
      text.contains("[x] ~ db") && text.contains("[ ] + old"),
      "{text}"
    );
  }
}
