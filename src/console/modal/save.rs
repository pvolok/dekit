//! The dialog to save to dekit.yaml: one row per task added, removed, or
//! moved here, and one for the order, each taken or left; and what can't
//! be saved, with why.

use crate::console::{
  keymap::Keymap,
  theme::Theme,
  widgets::{
    border::draw_hints,
    list::{CheckRow, ListState, draw_check_rows},
  },
};
use crate::tasks_save::{SaveItem, SaveKind, SavePlan};
use crate::term::{
  Grid,
  grid::Rect,
  key::{Key, KeyCode, KeyMods},
  mouse::MouseEvent,
};

use super::modal::{Modal, ModalResult};

pub struct SaveModal {
  plan: SavePlan,
  /// Whose file it is, while several projects are shown; else empty.
  project: String,
  list: ListState,
}

impl SaveModal {
  pub fn new(plan: SavePlan, project: String) -> Self {
    let mut list = ListState::new(1);
    list.reset(plan.items.len());
    SaveModal {
      plan,
      project,
      list,
    }
  }

  fn toggle(&mut self, index: usize) {
    if let Some(item) = self.plan.items.get_mut(index) {
      item.apply = !item.apply && item.why.is_none();
    }
  }

  fn toggle_all(&mut self) {
    let mut items = self.plan.items.iter();
    let all = items.all(|item| item.apply || item.why.is_some());
    for item in &mut self.plan.items {
      item.apply = !all && item.why.is_none();
    }
  }
}

fn row(item: &SaveItem) -> CheckRow {
  let (mark, what) = match item.kind {
    SaveKind::Added if item.env.is_empty() => ("+", "new".to_string()),
    SaveKind::Added => {
      let env = item.env.join(", ");
      ("+", format!("new, with the value of {env}"))
    }
    SaveKind::Removed => ("-", "removed".to_string()),
    SaveKind::Moved => {
      let to = item.to.as_deref().unwrap_or_default();
      ("~", format!("→ {to}"))
    }
    SaveKind::Changed => ("~", item.keys.join(", ")),
    SaveKind::Order => ("↕", "as listed here".to_string()),
  };
  CheckRow {
    taken: item.why.is_none().then_some(item.apply),
    mark,
    path: match item.kind {
      SaveKind::Order => "order".to_string(),
      _ => item.path.clone(),
    },
    what,
    note: item.why.clone(),
  }
}

impl Modal for SaveModal {
  fn handle_key(&mut self, key: &Key) -> ModalResult {
    match (key.code, key.mods) {
      (KeyCode::Esc, KeyMods::NONE) => return ModalResult::Close,
      (KeyCode::Enter, KeyMods::NONE) => {
        return match self.plan.items.iter().any(|item| item.apply) {
          true => ModalResult::Save(std::mem::take(&mut self.plan)),
          false => ModalResult::Close,
        };
      }
      (KeyCode::Char('a'), KeyMods::NONE) => self.toggle_all(),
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
    if let Some(index) = self.list.clicked_box(mouse) {
      self.toggle(index);
    }
    ModalResult::Keep
  }

  fn size(&self, frame: Rect) -> (u16, u16) {
    let rows = (self.plan.items.len() as u16).min(16);
    (84.min(frame.width), (rows + 2).min(frame.height))
  }

  fn render(&mut self, grid: &mut Grid, _keymap: &Keymap, theme: &Theme) {
    let area = self.area(grid.area());
    let style = theme.block.modal();
    let mut block = style.draw(grid, area);
    let title = match self.project.as_str() {
      "" => " Save to dekit.yaml ".to_string(),
      project => format!(" Save to dekit.yaml of {project} "),
    };
    block.title(&title, style.title);
    let inner = block.inner().inner((0, 1));

    let rows: Vec<CheckRow> = self.plan.items.iter().map(row).collect();
    draw_check_rows(grid, inner, &mut self.list, &rows, style, &theme.block);

    let mut hints = Vec::new();
    if self.plan.items.iter().any(|item| item.why.is_none()) {
      hints.extend([("<Space>", "take/leave"), ("a", "all"), ("<CR>", "save")]);
    }
    hints.push(("<Esc>", "close"));
    draw_hints(grid, area, &hints, &style);
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn what_can_not_be_saved_is_told_and_not_taken() {
    let plan = serde_json::json!({"items": [
      {"kind": "added", "path": "lint", "env": ["TOKEN"], "apply": true},
      {"kind": "moved", "path": "db", "to": "data/db", "apply": true},
      {"kind": "changed", "path": "api", "keys": ["cmd"], "apply": false,
       "why": "not plain"},
    ]});
    let mut modal =
      SaveModal::new(serde_json::from_value(plan).unwrap(), "web".into());
    let size = crate::term::Size {
      width: 90,
      height: 12,
    };
    let mut grid = Grid::new(size, 0);
    modal.render(&mut grid, &Keymap::default(), &Theme::dark());
    let text: String = (0..12).map(|row| grid.row_text(row) + "\n").collect();
    assert!(
      text.contains("+ lint    new, with the value of TOKEN"),
      "{text}"
    );
    assert!(text.contains("Save to dekit.yaml of web"), "{text}");
    assert!(text.contains("[x] ~ db      → data/db"), "{text}");
    assert!(text.contains("~ api     cmd  (not plain)"), "{text}");

    let mut press = |code| modal.handle_key(&Key::new(code, KeyMods::NONE));
    press(KeyCode::Char(' '));
    press(KeyCode::Char('j'));
    press(KeyCode::Char('j'));
    press(KeyCode::Char(' '));
    let ModalResult::Save(plan) = press(KeyCode::Enter) else {
      panic!("not saved")
    };
    let apply: Vec<bool> = plan.items.iter().map(|item| item.apply).collect();
    assert_eq!(apply, [false, true, false]);
  }
}
