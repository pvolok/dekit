use unicode_width::UnicodeWidthStr;

use crate::console::theme::{BlockStyle, BlockTheme};
use crate::term::{
  Grid,
  grid::Rect,
  key::{Key, KeyCode, KeyMods},
  mouse::{MouseButton, MouseEvent, MouseEventKind},
};

/// Cursor and scroll over `len` rows owned by the caller. The view follows
/// the cursor, keeping `margin` rows around it, until `scroll_by`.
#[derive(Clone)]
pub struct ListState {
  len: usize,
  selected: usize,
  top: usize,
  /// `top` as last drawn: a click lands on what is on screen.
  drawn_top: usize,
  area: Rect,
  margin: usize,
  follow: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ListRow {
  pub index: usize,
  pub area: Rect,
  pub selected: bool,
}

impl ListState {
  pub fn new(margin: usize) -> Self {
    ListState {
      len: 0,
      selected: 0,
      top: 0,
      drawn_top: 0,
      area: Rect::default(),
      margin,
      follow: true,
    }
  }

  /// Back to the first row, scrolled to the top.
  pub fn reset(&mut self, len: usize) {
    self.len = len;
    self.selected = 0;
    self.top = 0;
    self.follow = true;
  }

  /// Rows changed; keeps the scroll.
  pub fn set(&mut self, len: usize, selected: usize) {
    self.len = len;
    self.selected = selected.min(len.saturating_sub(1));
  }

  pub fn selected(&self) -> Option<usize> {
    (self.len > 0).then_some(self.selected)
  }

  pub fn select(&mut self, index: usize) {
    self.selected = index.min(self.len.saturating_sub(1));
    self.follow = true;
  }

  /// Wraps around.
  pub fn next(&mut self) {
    if self.len > 0 {
      self.select((self.selected + 1) % self.len);
    }
  }

  /// Wraps around.
  pub fn prev(&mut self) {
    if self.len > 0 {
      self.select((self.selected + self.len - 1) % self.len);
    }
  }

  pub fn move_by(&mut self, delta: isize) {
    self.select(self.selected.saturating_add_signed(delta));
  }

  /// Moves the view, not the cursor.
  pub fn scroll_by(&mut self, delta: isize) {
    self.top = self.top.saturating_add_signed(delta);
    self.follow = false;
  }

  /// Rows in the view.
  pub fn page(&self) -> usize {
    self.area.height as usize
  }

  /// Lays the visible rows out in `area`.
  pub fn rows(&mut self, area: Rect) -> impl Iterator<Item = ListRow> + use<> {
    self.area = area;
    let height = area.height as usize;
    if self.follow && height > 0 {
      let margin = self.margin.min((height - 1) / 2);
      self.top = self.top.min(self.selected.saturating_sub(margin));
      self.top = self
        .top
        .max((self.selected + margin + 1).saturating_sub(height));
    }
    self.top = self.top.min(self.len.saturating_sub(height));
    self.drawn_top = self.top;
    let (top, selected) = (self.top, self.selected);
    let end = (top + height).min(self.len);
    (top..end)
      .zip(area.rows())
      .map(move |(index, area)| ListRow {
        index,
        area,
        selected: index == selected,
      })
  }

  /// Moves the cursor for the usual keys: arrows, `C-n`/`C-p`, and
  /// paging. Returns whether the key was one of them.
  pub fn handle_key(&mut self, key: &Key) -> bool {
    match (key.code, key.mods) {
      (KeyCode::Up, KeyMods::NONE) | (KeyCode::Char('p'), KeyMods::CONTROL) => {
        self.prev()
      }
      (KeyCode::Down, KeyMods::NONE)
      | (KeyCode::Char('n'), KeyMods::CONTROL) => self.next(),
      (KeyCode::PageUp, KeyMods::NONE) => self.move_by(-(self.page() as isize)),
      (KeyCode::PageDown, KeyMods::NONE) => self.move_by(self.page() as isize),
      _ => return false,
    }
    true
  }

  /// `handle_key`, and `j`/`k` too: for a list nothing is typed into.
  pub fn handle_vi_key(&mut self, key: &Key) -> bool {
    match (key.code, key.mods) {
      (KeyCode::Char('j'), KeyMods::NONE) => self.next(),
      (KeyCode::Char('k'), KeyMods::NONE) => self.prev(),
      _ => return self.handle_key(key),
    }
    true
  }

  /// Menu-style mouse handling: the pointer moves the cursor, the wheel
  /// scrolls, and a left click returns the row it landed on.
  pub fn handle_mouse(&mut self, mouse: &MouseEvent) -> Option<usize> {
    let (x, y) = (mouse.x as u16, mouse.y as u16);
    match mouse.kind {
      MouseEventKind::Moved => {
        if let Some(row) = self.row_at(x, y) {
          self.select(row.index);
        }
      }
      MouseEventKind::Down(MouseButton::Left) => {
        if let Some(row) = self.row_at(x, y) {
          self.select(row.index);
          return Some(row.index);
        }
      }
      MouseEventKind::ScrollDown => self.scroll_by(3),
      MouseEventKind::ScrollUp => self.scroll_by(-3),
      MouseEventKind::Down(MouseButton::Right | MouseButton::Middle)
      | MouseEventKind::Up(_)
      | MouseEventKind::Drag(_)
      | MouseEventKind::ScrollLeft
      | MouseEventKind::ScrollRight => (),
    }
    None
  }

  /// `handle_mouse` for a list of `CheckRow`s: the row whose box was
  /// clicked.
  pub fn clicked_box(&mut self, mouse: &MouseEvent) -> Option<usize> {
    let index = self.handle_mouse(mouse)?;
    let row = self.row_area(index)?;
    ((mouse.x as u16) < row.x + CHECK_WIDTH).then_some(index)
  }

  /// Where a row was last drawn, if it is in view.
  pub fn row_area(&self, index: usize) -> Option<Rect> {
    let offset = index.checked_sub(self.drawn_top)?;
    (offset < self.area.height as usize && index < self.len).then(|| Rect {
      y: self.area.y + offset as u16,
      height: 1,
      ..self.area
    })
  }

  /// The area the rows were last drawn in.
  pub fn area(&self) -> Rect {
    self.area
  }

  /// The row drawn at a point by the last `rows`.
  pub fn row_at(&self, x: u16, y: u16) -> Option<ListRow> {
    if !self.area.contains(x, y) {
      return None;
    }
    let index = self.drawn_top + (y - self.area.y) as usize;
    (index < self.len).then_some(ListRow {
      index,
      area: Rect {
        y,
        height: 1,
        ..self.area
      },
      selected: index == self.selected,
    })
  }
}

/// Paints a row of a list in a modal, lit when selected; returns the
/// style to draw on it in.
pub fn paint_row(
  grid: &mut Grid,
  area: Rect,
  selected: bool,
  style: BlockStyle,
  theme: &BlockTheme,
) -> BlockStyle {
  let style = theme.modal_row(style, selected);
  if selected {
    grid.fill_area(area, ' ', style.text);
  }
  style
}

const CHECK_WIDTH: u16 = 4;

/// A change to take or leave, as a row reads: `[x] ~ path  what  (note)`.
pub struct CheckRow {
  /// None for one that is not to take.
  pub taken: Option<bool>,
  /// What taking it does, as a diff marks it.
  pub mark: &'static str,
  pub path: String,
  pub what: String,
  /// Why it can't be taken, or is not unless asked.
  pub note: Option<String>,
}

pub fn draw_check_rows(
  grid: &mut Grid,
  area: Rect,
  list: &mut ListState,
  rows: &[CheckRow],
  style: BlockStyle,
  theme: &BlockTheme,
) {
  let path_w = rows.iter().map(|row| row.path.width()).max().unwrap_or(0);
  let path_w = path_w.clamp(6, 28) as u16;
  for list_row in list.rows(area) {
    let row = &rows[list_row.index];
    let style = paint_row(grid, list_row.area, list_row.selected, style, theme);
    let mut rest = list_row.area;
    let check = match row.taken {
      Some(true) => "[x]",
      Some(false) => "[ ]",
      None => "",
    };
    let path = match row.taken.is_none() && row.note.is_some() {
      true => style.dim,
      false => style.text,
    };
    grid.draw_text(rest.take_left(CHECK_WIDTH), check, style.key);
    grid.draw_text(rest.take_left(2), row.mark, style.key);
    grid.draw_text(rest.take_left(path_w), &row.path, path);
    rest.take_left(2);
    if !row.what.is_empty() {
      let shown = grid.draw_text(rest, &row.what, style.dim);
      rest.take_left(shown.width + 2);
    }
    if let Some(note) = &row.note {
      grid.draw_text(rest, &format!("({note})"), style.error);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn visible(list: &mut ListState, height: u16) -> Vec<usize> {
    list
      .rows(Rect::new(0, 0, 10, height))
      .map(|r| r.index)
      .collect()
  }

  #[test]
  fn follows_the_cursor_with_a_margin() {
    let mut list = ListState::new(1);
    list.reset(10);
    assert_eq!(visible(&mut list, 4), [0, 1, 2, 3]);

    list.select(3);
    assert_eq!(visible(&mut list, 4), [1, 2, 3, 4], "one row below");
    list.select(2);
    assert_eq!(visible(&mut list, 4), [1, 2, 3, 4], "stays while in view");
    list.select(1);
    assert_eq!(visible(&mut list, 4), [0, 1, 2, 3], "one row above");
    list.select(100);
    assert_eq!(list.selected(), Some(9));
    assert_eq!(visible(&mut list, 4), [6, 7, 8, 9]);
  }

  #[test]
  fn scrolling_leaves_the_cursor_until_it_moves() {
    let mut list = ListState::new(0);
    list.reset(10);
    list.scroll_by(5);
    assert_eq!(visible(&mut list, 3), [5, 6, 7]);
    assert_eq!(list.selected(), Some(0));
    list.scroll_by(100);
    assert_eq!(visible(&mut list, 3), [7, 8, 9], "no room past the end");
    list.next();
    assert_eq!(visible(&mut list, 3), [1, 2, 3]);
  }

  #[test]
  fn wraps_and_empties() {
    let mut list = ListState::new(0);
    list.reset(3);
    list.prev();
    assert_eq!(list.selected(), Some(2));
    list.next();
    assert_eq!(list.selected(), Some(0));
    list.set(0, 0);
    assert_eq!(list.selected(), None);
    list.next();
    assert_eq!(visible(&mut list, 3), Vec::<usize>::new());
  }

  #[test]
  fn finds_the_row_at_a_point() {
    let mut list = ListState::new(0);
    list.reset(10);
    list.select(5);
    let area = Rect::new(2, 1, 8, 3);
    let drawn: Vec<ListRow> = list.rows(area).collect();
    assert_eq!(list.row_at(4, 2), Some(drawn[1]));
    assert_eq!(list.row_at(1, 2), None);
    assert_eq!(list.row_at(4, 4), None);

    // Until the next draw, a point is still the row drawn there.
    list.scroll_by(3);
    list.select(9);
    assert_eq!(list.row_at(4, 2).map(|row| row.index), Some(drawn[1].index));
  }
}
