use unicode_width::UnicodeWidthStr;

use crate::console::action::{Action, RunnerTab};
use crate::console::keymap::Keymap;
use crate::console::theme::Theme;
use crate::console::widgets::list::{ListState, paint_row};
use crate::term::{
  Grid,
  grid::Rect,
  key::{Key, KeyCode, KeyMods},
  mouse::MouseEvent,
};

use super::modal::{Modal, ModalResult};

/// Keep input meant for the project that was in focus away from the next.
pub struct PausedModal {
  title: &'static str,
  text: String,
}

impl PausedModal {
  pub fn unavailable(name: &str) -> Self {
    PausedModal {
      title: " Project unavailable ",
      text: name.to_owned(),
    }
  }

  /// `name` is the project in focus now.
  pub fn switched(name: Option<&str>) -> Self {
    PausedModal {
      title: " Input paused ",
      text: format!("Switched to {}.", name.unwrap_or("another tab")),
    }
  }
}

impl Modal for PausedModal {
  /// Another takes its place, to say where the focus is now.
  fn acts_on_focus(&self) -> bool {
    true
  }

  fn click_outside(&mut self) -> ModalResult {
    ModalResult::Keep
  }

  fn handle_key(&mut self, key: &Key) -> ModalResult {
    if key.code == KeyCode::Esc && key.mods.is_empty() {
      ModalResult::Close
    } else {
      ModalResult::Keep
    }
  }

  fn size(&self, frame: Rect) -> (u16, u16) {
    (frame.width.min(48), 4)
  }

  fn render(&mut self, grid: &mut Grid, _keymap: &Keymap, theme: &Theme) {
    let area = self.area(grid.area());
    let style = theme.block.modal();
    let mut inner = style
      .draw(grid, area)
      .title(self.title, style.title)
      .inner()
      .inner((0, 1));
    grid.draw_text(inner.take_top(1), &self.text, style.text);
    grid.draw_text(inner.take_top(1), "Press Esc to continue.", style.key);
  }
}

/// How to leave: each way has a letter, and the list can be walked too.
pub struct QuitModal {
  list: ListState,
  items: &'static [Item],
}

struct Item {
  key: char,
  label: &'static str,
  note: &'static str,
  action: Action,
}

/// Those to stop the runner with, then the others.
const ITEMS: [Item; 4] = [
  Item {
    key: 'x',
    label: "Quit",
    note: "stop this runner without saving",
    action: Action::Quit,
  },
  Item {
    key: 's',
    label: "Save and quit",
    note: "save and stop this runner",
    action: Action::Down,
  },
  Item {
    key: 'd',
    label: "Detach",
    note: "leave everything running",
    action: Action::Detach,
  },
  Item {
    key: 'r',
    label: "Switch project",
    note: "go to another runner",
    action: Action::ShowRunnerSelect {
      tab: RunnerTab::Switch,
    },
  },
];

/// Space inside the border; between the key, the label, and the note.
const PAD: u16 = 2;
const LABEL_W: u16 = 16;

impl Default for QuitModal {
  fn default() -> Self {
    QuitModal::of(&ITEMS)
  }
}

impl QuitModal {
  /// With no project in focus there is none to stop.
  pub fn without_runner() -> Self {
    QuitModal::of(&ITEMS[2..])
  }

  fn of(items: &'static [Item]) -> Self {
    let mut list = ListState::new(0);
    list.reset(items.len());
    QuitModal { list, items }
  }

  fn pick(&self, index: usize) -> ModalResult {
    self.items.get(index).map_or(ModalResult::Close, |item| {
      ModalResult::Run(item.action.clone())
    })
  }
}

impl Modal for QuitModal {
  fn acts_on_focus(&self) -> bool {
    true
  }

  fn handle_key(&mut self, key: &Key) -> ModalResult {
    match (key.code, key.mods) {
      (KeyCode::Enter, KeyMods::NONE) => {
        return match self.list.selected() {
          Some(index) => self.pick(index),
          None => ModalResult::Close,
        };
      }
      (KeyCode::Esc | KeyCode::Char('q'), KeyMods::NONE) => {
        return ModalResult::Close;
      }
      _ if self.list.handle_vi_key(key) => (),
      (KeyCode::Char(c), KeyMods::NONE) => {
        if let Some(index) = self.items.iter().position(|item| item.key == c) {
          return self.pick(index);
        }
      }
      _ => (),
    }
    ModalResult::Keep
  }

  fn handle_mouse(&mut self, mouse: &MouseEvent) -> ModalResult {
    match self.list.handle_mouse(mouse) {
      Some(index) => self.pick(index),
      None => ModalResult::Keep,
    }
  }

  fn size(&self, _frame: Rect) -> (u16, u16) {
    let note_w = self
      .items
      .iter()
      .map(|item| item.note.width())
      .max()
      .unwrap_or(0);
    // Border, padding, key, padding, label, padding, note, padding, border.
    (
      2 + PAD + 1 + PAD + LABEL_W + PAD + note_w as u16 + PAD,
      self.items.len() as u16 + 2,
    )
  }

  fn render(&mut self, grid: &mut Grid, _keymap: &Keymap, theme: &Theme) {
    let area = self.area(grid.area());
    let style = theme.block.modal();
    let inner = style.draw(grid, area).title(" Quit ", style.title).inner();
    for row in self.list.rows(inner) {
      let item = &self.items[row.index];
      let style = paint_row(grid, row.area, row.selected, style, &theme.block);
      let mut rest = row.area.inner((0, PAD));
      grid.draw_text(
        rest.take_left(1),
        item.key.encode_utf8(&mut [0; 4]),
        style.key,
      );
      rest.take_left(PAD);
      grid.draw_text(
        rest.take_left(LABEL_W),
        item.label,
        style.text.set_bold(row.selected),
      );
      rest.take_left(PAD);
      grid.draw_text(rest, item.note, style.dim);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::term::{
    Size,
    mouse::{MouseButton, MouseEventKind},
  };

  fn key(code: KeyCode) -> Key {
    Key::new(code, KeyMods::NONE)
  }

  #[test]
  fn letters_pick_and_the_list_walks() {
    let mut modal = QuitModal::default();
    assert!(matches!(
      modal.handle_key(&key(KeyCode::Char('x'))),
      ModalResult::Run(Action::Quit)
    ));
    assert!(matches!(
      modal.handle_key(&key(KeyCode::Char('s'))),
      ModalResult::Run(Action::Down)
    ));
    assert!(matches!(
      modal.handle_key(&key(KeyCode::Char('d'))),
      ModalResult::Run(Action::Detach)
    ));
    assert!(matches!(
      modal.handle_key(&key(KeyCode::Char('r'))),
      ModalResult::Run(Action::ShowRunnerSelect {
        tab: RunnerTab::Switch
      })
    ));
    assert!(matches!(
      modal.handle_key(&key(KeyCode::Char('z'))),
      ModalResult::Keep
    ));
    assert!(matches!(
      modal.handle_key(&key(KeyCode::Char('q'))),
      ModalResult::Close
    ));

    modal.handle_key(&key(KeyCode::Char('j')));
    modal.handle_key(&Key::new(KeyCode::Char('n'), KeyMods::CONTROL));
    assert!(matches!(
      modal.handle_key(&key(KeyCode::Enter)),
      ModalResult::Run(Action::Detach)
    ));
  }

  #[test]
  fn the_mouse_hovers_and_clicks_rows() {
    let mut modal = QuitModal::default();
    let mut grid = Grid::new(
      Size {
        width: 80,
        height: 24,
      },
      0,
    );
    modal.render(&mut grid, &Keymap::new(), &Theme::dark());
    let inner = modal.area(grid.area()).inner(1);
    let at = |kind, row: u16| MouseEvent {
      kind,
      x: inner.x as i32 + 3,
      y: (inner.y + row) as i32,
      mods: KeyMods::NONE,
    };
    assert!(matches!(
      modal.handle_mouse(&at(MouseEventKind::Moved, 1)),
      ModalResult::Keep
    ));
    assert_eq!(modal.list.selected(), Some(1));
    assert!(matches!(
      modal.handle_mouse(&at(MouseEventKind::Down(MouseButton::Left), 3)),
      ModalResult::Run(Action::ShowRunnerSelect { .. })
    ));
  }
}
