use tui_input::{Input, InputRequest};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::console::theme::BlockStyle;
use crate::term::{
  Grid, Rgb,
  grid::{Pos, Rect},
  key::{Key, KeyCode, KeyMods},
  style::Style,
  unicode::cluster_width,
};

/// A prompt, the input, and a `selected/total` counter at the right;
/// returns the cursor position.
pub fn render_filter_row(
  grid: &mut Grid,
  mut row: Rect,
  prompt: &str,
  input: &Input,
  scroll: &mut usize,
  counter: Option<(usize, usize)>,
  style: &BlockStyle,
) -> Pos {
  grid.draw_text(row.take_left(prompt.width() as u16), prompt, style.key);
  if let Some((selected, total)) = counter {
    let counter = format!("{}/{}", selected + 1, total);
    grid.draw_text(row.take_right(counter.width() as u16), &counter, style.dim);
  }
  render_text_input(input, scroll, row.inner((0, 1, 0, 0)), grid, style.text)
}

/// Draws the input and returns the cursor position.
pub fn render_text_input(
  input: &Input,
  scroll: &mut usize,
  area: Rect,
  grid: &mut Grid,
  attrs: Style,
) -> Pos {
  let (value, cursor) = visible(input, area.width, scroll);
  grid.fill_area(area, ' ', attrs);
  grid.draw_text(area, value, attrs);
  Pos {
    col: area.x + cursor as u16,
    row: area.y,
  }
}

/// Draws a text field: the input, or `placeholder` while it is empty, on
/// a line across `area` in `line`. A `suggestion`, the value the field
/// stands for while what is typed leads up to it, shows dim after what is
/// typed, as `web/` then `api`. Returns the cursor position, which is at
/// the start while nothing is typed.
#[allow(clippy::too_many_arguments)]
pub fn render_text_field(
  input: &Input,
  scroll: &mut usize,
  area: Rect,
  grid: &mut Grid,
  placeholder: &str,
  suggestion: Option<&str>,
  style: &BlockStyle,
  line: Rgb,
) -> Pos {
  let (value, cursor, attrs) = if input.value().is_empty() {
    *scroll = 0;
    (suggestion.unwrap_or(placeholder), 0, style.placeholder)
  } else {
    let (value, cursor) = visible(input, area.width, scroll);
    (value, cursor, style.text)
  };
  // Blanks are in the text's color too: a terminal without underline
  // colors (tmux, unless told the outer terminal has them) draws the
  // line in the text's, and so in one color across.
  let attrs = attrs.set_underlined(true).ul_color(line.into());
  grid.fill_area(area, ' ', attrs);
  let drawn = grid.draw_text(area, value, attrs);
  let typed = input.value();
  if !typed.is_empty()
    && value == typed
    && let Some(rest) = suggestion.and_then(|s| s.strip_prefix(typed))
  {
    let mut after = area;
    after.take_left(drawn.width);
    let ghost = style.placeholder.set_underlined(true).ul_color(line.into());
    grid.draw_text(after, rest, ghost);
  }
  Pos {
    col: area.x + cursor as u16,
    row: area.y,
  }
}

/// What of the value fits `width` columns with the cursor in view, and
/// the cursor's column in it. A cursor after the text takes a column too.
///
/// `scroll` is kept across renders so moving the cursor inside the visible
/// window does not shift the text: it scrolls left only when the cursor
/// passes the left edge, and right only when it passes the right edge.
fn visible<'a>(
  input: &'a Input,
  width: u16,
  scroll: &mut usize,
) -> (&'a str, usize) {
  let value = input.value();
  let max_col = usize::from(width.saturating_sub(1));
  let mut cursor_col = 0;
  let mut char_index = 0;
  let mut total_width = 0;
  for grapheme in value.graphemes(true) {
    char_index += grapheme.chars().count();
    total_width += grapheme_width(grapheme);
    if char_index <= input.cursor() {
      cursor_col = total_width;
    }
  }
  // Drop trailing empty space when the text shortened or the field widened.
  let mut offset = (*scroll).min(total_width.saturating_sub(max_col));
  if cursor_col < offset {
    offset = cursor_col;
  } else if cursor_col > offset + max_col {
    offset = cursor_col - max_col;
  }
  // Advance past the graphemes scrolled out of view and snap `scroll` to
  // the actual visual column where the visible slice begins.
  let mut skipped_cols = 0;
  let mut start = 0;
  for grapheme in value.graphemes(true) {
    if skipped_cols >= offset {
      break;
    }
    skipped_cols += grapheme_width(grapheme);
    start += grapheme.len();
  }
  *scroll = skipped_cols;
  (&value[start..], cursor_col - skipped_cols)
}

fn grapheme_width(grapheme: &str) -> usize {
  usize::from(cluster_width(grapheme).max(1))
}

/// The char index in `value` at visual `column` (clamped to the end).
pub fn cursor_at_column(value: &str, column: usize) -> usize {
  let mut cols = 0;
  let mut char_index = 0;
  for grapheme in value.graphemes(true) {
    cols += grapheme_width(grapheme);
    if cols > column {
      break;
    }
    char_index += grapheme.chars().count();
  }
  char_index
}

/// Types pasted text into an input on one line: its line breaks as
/// spaces, a trailing one left out. Returns whether the value changed.
pub fn paste_line(input: &mut Input, text: &str) -> bool {
  let mut changed = false;
  for c in text.trim_end_matches(['\r', '\n']).chars() {
    let c = match c {
      '\r' => continue,
      '\n' => ' ',
      c => c,
    };
    changed |= input
      .handle(InputRequest::InsertChar(c))
      .is_some_and(|change| change.value);
  }
  if changed {
    snap_cursor(input, true);
  }
  changed
}

/// Handles an input binding and reports whether it changed the text.
pub fn handle_input_key(input: &mut Input, key: &Key) -> Option<bool> {
  use InputRequest::*;
  let request = match to_input_request(key)? {
    request @ (GoToPrevChar | GoToNextChar) => {
      SetCursor(grapheme_step(input, request == GoToPrevChar))
    }
    request => request,
  };
  let change = input.handle(request);
  if change.is_some() && !matches!(request, SetCursor(_)) {
    snap_cursor(input, matches!(request, InsertChar(_) | GoToNextWord));
  }
  Some(change.is_some_and(|change| change.value))
}

/// Moves a cursor inside a grapheme to its start, or its end when
/// advancing past newly inserted text or moving forward by a word.
pub fn snap_cursor(input: &mut Input, forward: bool) {
  let cursor = input.cursor();
  let mut start = 0;
  for grapheme in input.value().graphemes(true) {
    if cursor == start {
      return;
    }
    let end = start + grapheme.chars().count();
    if cursor < end {
      let boundary = if forward { end } else { start };
      // with_cursor preserves the input's cut and yank state.
      *input = std::mem::take(input).with_cursor(boundary);
      return;
    }
    start = end;
  }
}

fn grapheme_step(input: &Input, left: bool) -> usize {
  let cursor = input.cursor();
  if left && cursor == 0 {
    return 0;
  }
  let mut start = 0;
  for grapheme in input.value().graphemes(true) {
    let end = start + grapheme.chars().count();
    if cursor < end || (left && cursor == end) {
      return if left { start } else { end };
    }
    start = end;
  }
  start
}

fn to_input_request(key: &Key) -> Option<InputRequest> {
  use InputRequest::*;
  use KeyCode::*;
  match (key.code, key.mods) {
    (Backspace, KeyMods::NONE) | (Char('h'), KeyMods::CONTROL) => {
      Some(DeletePrevChar)
    }
    (Delete, KeyMods::NONE) => Some(DeleteNextChar),
    (Tab, KeyMods::NONE) => None,
    (Left, KeyMods::NONE) | (Char('b'), KeyMods::CONTROL) => Some(GoToPrevChar),
    (Left, KeyMods::CONTROL | KeyMods::ALT | KeyMods::META)
    | (Char('b'), KeyMods::ALT | KeyMods::META) => Some(GoToPrevWord),
    (Right, KeyMods::NONE) | (Char('f'), KeyMods::CONTROL) => {
      Some(GoToNextChar)
    }
    (Right, KeyMods::CONTROL | KeyMods::ALT | KeyMods::META)
    | (Char('f'), KeyMods::ALT | KeyMods::META) => Some(GoToNextWord),
    (Char('u'), KeyMods::CONTROL) => Some(DeleteLine),
    (Char('w'), KeyMods::CONTROL)
    | (Backspace, KeyMods::CONTROL | KeyMods::ALT | KeyMods::META) => {
      Some(DeletePrevWord)
    }
    (Delete, KeyMods::CONTROL | KeyMods::ALT | KeyMods::META)
    | (Char('d'), KeyMods::ALT | KeyMods::META) => Some(DeleteNextWord),
    (Char('k'), KeyMods::CONTROL) => Some(DeleteTillEnd),
    (Char('a'), KeyMods::CONTROL) | (Home, KeyMods::NONE) => Some(GoToStart),
    (Char('e'), KeyMods::CONTROL) | (End, KeyMods::NONE) => Some(GoToEnd),
    (Char(c), KeyMods::NONE) | (Char(c), KeyMods::SHIFT) => Some(InsertChar(c)),
    (_, _) => None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::console::theme::Theme;
  use crate::term::common::Size;

  /// The cursor stays in the field, by columns: a wide character takes
  /// two.
  #[test]
  fn the_cursor_stays_in_the_field() {
    let at_end = |value: &str| {
      let input = Input::new(value.into());
      let mut scroll = 0;
      let (shown, cursor) = visible(&input, 10, &mut scroll);
      (shown.to_string(), cursor)
    };
    assert_eq!(at_end("abcdefghi"), ("abcdefghi".into(), 9));
    assert_eq!(at_end("abcdefghij"), ("bcdefghij".into(), 9));
    assert_eq!(at_end("日本語日本"), ("本語日本".into(), 8));
    let mut input = Input::new("日本語日本".into());
    input.handle(InputRequest::GoToStart);
    let mut scroll = 0;
    assert_eq!(visible(&input, 10, &mut scroll), ("日本語日本", 0));
  }

  /// Moving left from the rightmost edge keeps the text still until the
  /// cursor reaches the leftmost edge, and moving right keeps it still
  /// until the cursor reaches the rightmost edge.
  #[test]
  fn scrolls_only_when_cursor_crosses_an_edge() {
    let mut input = Input::new("0123456789abcdefghij".into());
    let mut scroll = 0;
    // Cursor starts at end (col 20): scrolled to show the tail.
    assert_eq!(visible(&input, 10, &mut scroll), ("bcdefghij", 9));
    assert_eq!(scroll, 11);

    // Moving left across the visible window moves the cursor without
    // scrolling the text.
    for expected_col in (0..9).rev() {
      input.handle(InputRequest::GoToPrevChar);
      assert_eq!(
        visible(&input, 10, &mut scroll),
        ("bcdefghij", expected_col)
      );
      assert_eq!(scroll, 11);
    }

    // One more step left at the leftmost edge scrolls left by one.
    input.handle(InputRequest::GoToPrevChar);
    assert_eq!(visible(&input, 10, &mut scroll), ("abcdefghij", 0));
    assert_eq!(scroll, 10);

    // Moving right across the visible window moves the cursor without
    // scrolling the text.
    for expected_col in 1..=9 {
      input.handle(InputRequest::GoToNextChar);
      assert_eq!(
        visible(&input, 10, &mut scroll),
        ("abcdefghij", expected_col)
      );
      assert_eq!(scroll, 10);
    }

    // One more step right at the rightmost edge scrolls right by one.
    input.handle(InputRequest::GoToNextChar);
    assert_eq!(visible(&input, 10, &mut scroll), ("bcdefghij", 9));
    assert_eq!(scroll, 11);

    // Deleting at the end pulls hidden text back from the left.
    input.handle(InputRequest::DeletePrevChar);
    assert_eq!(visible(&input, 10, &mut scroll), ("abcdefghi", 9));
    assert_eq!(scroll, 10);

    // Widening the field also pulls hidden text back from the left.
    assert_eq!(visible(&input, 15, &mut scroll), ("56789abcdefghi", 14));
    assert_eq!(scroll, 5);
  }

  #[test]
  fn wide_characters_scroll_cleanly_at_both_edges() {
    let mut input = Input::new("日本語日本語".into());
    let mut scroll = 0;
    assert_eq!(visible(&input, 10, &mut scroll), ("語日本語", 8));
    assert_eq!(scroll, 4);

    // Step left across the viewport without scrolling.
    for expected_col in [6, 4, 2, 0] {
      input.handle(InputRequest::GoToPrevChar);
      assert_eq!(visible(&input, 10, &mut scroll), ("語日本語", expected_col));
      assert_eq!(scroll, 4);
    }

    // One more step left scrolls to reveal the preceding wide char.
    input.handle(InputRequest::GoToPrevChar);
    assert_eq!(visible(&input, 10, &mut scroll), ("本語日本語", 0));
    assert_eq!(scroll, 2);
  }

  #[test]
  fn cursor_at_column_handles_ascii_and_wide_chars() {
    assert_eq!(cursor_at_column("abcdef", 0), 0);
    assert_eq!(cursor_at_column("abcdef", 3), 3);
    assert_eq!(cursor_at_column("abcdef", 99), 6);
    assert_eq!(cursor_at_column("日本語", 0), 0);
    assert_eq!(cursor_at_column("日本語", 1), 0);
    assert_eq!(cursor_at_column("日本語", 2), 1);
    assert_eq!(cursor_at_column("日本語", 4), 2);
    assert_eq!(cursor_at_column("日本語", 6), 3);
    assert_eq!(cursor_at_column("❤️x", 1), 0);
    assert_eq!(cursor_at_column("❤️x", 2), 2);
    assert_eq!(cursor_at_column("\u{301}x", 1), 1);
  }

  #[test]
  fn moving_left_reveals_the_whole_grapheme() {
    let value = "❤️abcdefghij";
    let mut input = Input::new(value.into()).with_cursor(2);
    let mut scroll = 2;
    assert_eq!(visible(&input, 10, &mut scroll), ("abcdefghij", 0));

    handle_input_key(&mut input, &Key::new(KeyCode::Left, KeyMods::NONE));
    assert_eq!(input.cursor(), 0);
    assert_eq!(visible(&input, 10, &mut scroll), (value, 0));
    assert_eq!(scroll, 0);

    handle_input_key(&mut input, &Key::new(KeyCode::Right, KeyMods::NONE));
    assert_eq!(input.cursor(), 2);
    assert_eq!(visible(&input, 10, &mut scroll), (value, 2));
  }

  #[test]
  fn deleting_between_graphemes_keeps_the_edit_at_the_displayed_caret() {
    let mut input = Input::new("e-\u{301}abcdefghij".into()).with_cursor(1);
    let mut scroll = 1;
    handle_input_key(&mut input, &Key::new(KeyCode::Delete, KeyMods::NONE));
    assert_eq!(input.cursor(), 0);
    assert_eq!(visible(&input, 10, &mut scroll), ("e\u{301}abcdefghij", 0));
    assert_eq!(scroll, 0);
    handle_input_key(&mut input, &Key::new(KeyCode::Char('x'), KeyMods::NONE));
    assert_eq!(input.value(), "xe\u{301}abcdefghij");
  }

  #[test]
  fn pasting_keeps_the_caret_after_the_joined_grapheme() {
    let mut input = Input::new("🇸".into()).with_cursor(0);
    assert!(paste_line(&mut input, "a🇺"));
    assert_eq!(input.value(), "a🇺🇸");
    assert_eq!(input.cursor(), 3);
  }

  #[test]
  fn a_field_line_is_one_color_without_underline_colors() {
    let theme = Theme::dark();
    let style = theme.block.modal();
    let line = theme.block.field_line;
    let mut grid = Grid::new(
      Size {
        width: 10,
        height: 1,
      },
      0,
    );
    let fgs = |grid: &mut Grid| {
      (0..10)
        .map(|col| {
          let cell = *grid.cell_mut(Pos { col, row: 0 }).unwrap();
          let shown = grid.style_of(cell.style);
          assert!(shown.underlined());
          assert_eq!(shown.ul, line.into());
          shown.fg
        })
        .collect::<Vec<_>>()
    };
    let area = Rect::new(0, 0, 10, 1);
    let mut input = Input::new(String::new());
    let mut scroll = 0;
    render_text_field(
      &input,
      &mut scroll,
      area,
      &mut grid,
      "hint",
      None,
      &style,
      line,
    );
    assert_eq!(fgs(&mut grid), vec![style.placeholder.fg; 10]);
    input = input.with_value("abc".into());
    render_text_field(
      &input,
      &mut scroll,
      area,
      &mut grid,
      "hint",
      None,
      &style,
      line,
    );
    assert_eq!(fgs(&mut grid), vec![style.text.fg; 10]);
  }

  #[test]
  fn a_suggestion_that_goes_on_from_the_value_shows_the_rest() {
    let theme = Theme::dark();
    let style = theme.block.modal();
    let mut grid = Grid::new(
      Size {
        width: 10,
        height: 1,
      },
      0,
    );
    let input = Input::new("web/".into());
    let line = theme.block.field_line;
    let area = Rect::new(0, 0, 10, 1);
    let field = |grid: &mut Grid, suggestion| {
      let mut scroll = 0;
      render_text_field(
        &input,
        &mut scroll,
        area,
        grid,
        "10s",
        suggestion,
        &style,
        line,
      );
    };
    field(&mut grid, Some("web/api"));
    assert_eq!(grid.row_text(0), "web/api");
    let mut at = |col| {
      let cell = *grid.cell_mut(Pos { col, row: 0 }).unwrap();
      grid.style_of(cell.style).fg
    };
    assert_eq!((at(3), at(4)), (style.text.fg, style.placeholder.fg));
    field(&mut grid, Some("db/api"));
    assert_eq!(grid.row_text(0), "web/");
    // A placeholder is not a suggestion.
    field(&mut grid, None);
    assert_eq!(grid.row_text(0), "web/");
  }

  #[test]
  fn word_movement_and_deletion_bindings() {
    let req = |code, mods| to_input_request(&Key::new(code, mods));
    for mods in [KeyMods::CONTROL, KeyMods::ALT, KeyMods::META] {
      assert_eq!(req(KeyCode::Left, mods), Some(InputRequest::GoToPrevWord));
      assert_eq!(req(KeyCode::Right, mods), Some(InputRequest::GoToNextWord));
      assert_eq!(
        req(KeyCode::Backspace, mods),
        Some(InputRequest::DeletePrevWord)
      );
      assert_eq!(
        req(KeyCode::Delete, mods),
        Some(InputRequest::DeleteNextWord)
      );
    }
    for mods in [KeyMods::ALT, KeyMods::META] {
      assert_eq!(
        req(KeyCode::Char('b'), mods),
        Some(InputRequest::GoToPrevWord)
      );
      assert_eq!(
        req(KeyCode::Char('f'), mods),
        Some(InputRequest::GoToNextWord)
      );
      assert_eq!(
        req(KeyCode::Char('d'), mods),
        Some(InputRequest::DeleteNextWord)
      );
    }
    assert_eq!(
      req(KeyCode::Char('w'), KeyMods::CONTROL),
      Some(InputRequest::DeletePrevWord)
    );
    assert_eq!(req(KeyCode::Left, KeyMods::CONTROL | KeyMods::ALT), None);
  }
}
